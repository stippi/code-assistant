//! Web search through DuckDuckGo's HTML result page: one plain HTTP request,
//! parsed with `scraper`. No browser is involved.

use crate::client::PageMetadata;
use anyhow::Result;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Client;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

/// DuckDuckGo's result page without JavaScript.
const DUCKDUCKGO_HTML: &str = "https://html.duckduckgo.com/html/";

/// How long one search request may take, connecting and reading included.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Results per DuckDuckGo result page, for the page offset.
const RESULTS_PER_PAGE: u32 = 20;

/// Searches the web with DuckDuckGo.
pub struct SearchClient {
    http_client: Client,
    endpoint: String,
}

impl SearchClient {
    pub fn new() -> Result<Self> {
        Self::with_endpoint(DUCKDUCKGO_HTML)
    }

    /// A client that sends its searches to `endpoint` instead of DuckDuckGo.
    pub(crate) fn with_endpoint(endpoint: impl Into<String>) -> Result<Self> {
        let http_client = Client::builder().timeout(SEARCH_TIMEOUT).build()?;
        Ok(Self {
            http_client,
            endpoint: endpoint.into(),
        })
    }

    /// The results on result page `page` (1-based) for `query`.
    pub async fn search(&self, query: &str, page: u32) -> Result<Vec<WebSearchResult>> {
        let search_url = format!(
            "{}?q={}&s={}",
            self.endpoint,
            utf8_percent_encode(query, NON_ALPHANUMERIC),
            page.saturating_sub(1) * RESULTS_PER_PAGE
        );

        let resp = self.http_client.get(&search_url).send().await?;
        let status = resp.status().as_u16();
        let html = resp.text().await?;
        parse_search_results(status, &html)
    }
}

/// DuckDuckGo answered with its bot check instead of results: it does that
/// to repeated requests for a while (with HTTP 202). Not a missing result,
/// and not something to retry right away.
#[derive(Debug)]
pub struct SearchBlocked;

impl std::fmt::Display for SearchBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "DuckDuckGo blocked the search with a bot check (too many requests); \
             try again later",
        )
    }
}

impl std::error::Error for SearchBlocked {}

/// The results on a DuckDuckGo HTML result page that came with HTTP
/// `status`. Fails with [`SearchBlocked`] on the bot check, and on any
/// other unsuccessful status, rather than reading those as no results.
fn parse_search_results(status: u16, html: &str) -> Result<Vec<WebSearchResult>> {
    let document = Html::parse_document(html);
    let challenge = Selector::parse("#challenge-form, .anomaly-modal__modal").unwrap();
    if status == 202 || document.select(&challenge).next().is_some() {
        return Err(SearchBlocked.into());
    }
    if !(200..300).contains(&status) {
        anyhow::bail!("DuckDuckGo search failed with HTTP {status}");
    }

    let result_selector = Selector::parse(".result").unwrap();
    let link_selector = Selector::parse(".result__a").unwrap();
    let snippet_selector = Selector::parse(".result__snippet").unwrap();
    let base = Url::parse("https://duckduckgo.com/").unwrap();

    let mut results = Vec::new();
    for result in document.select(&result_selector) {
        let Some(link) = result.select(&link_selector).next() else {
            continue;
        };
        // Results link to a redirect (`//duckduckgo.com/l/?uddg=<target>`);
        // a link that is not one is the target itself.
        let href = link.value().attr("href").unwrap_or_default();
        let Ok(href) = base.join(href) else {
            continue;
        };
        let url = href
            .query_pairs()
            .find(|(key, _)| key == "uddg")
            .map(|(_, value)| value.into_owned())
            .unwrap_or_else(|| href.to_string());

        let title = link.text().collect::<String>();
        let snippet = result
            .select(&snippet_selector)
            .next()
            .map(|s| s.text().collect::<String>())
            .unwrap_or_default();

        results.push(WebSearchResult {
            url,
            title,
            snippet,
            metadata: PageMetadata::default(),
        });
    }
    Ok(results)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebSearchResult {
    pub url: String,
    pub title: String,
    pub snippet: String,
    pub metadata: PageMetadata,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The result page's markup, as DuckDuckGo serves it: titles, snippets,
    /// and target URLs taken out of the `uddg` redirect parameter.
    #[test]
    fn parses_the_result_page() {
        let html = include_str!("fixtures/ddg_results.html");
        let results = parse_search_results(200, html).unwrap();
        let found: Vec<(&str, &str, &str)> = results
            .iter()
            .map(|r| (r.url.as_str(), r.title.as_str(), r.snippet.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (
                    "https://example-lang.org/",
                    "Example Programming Language",
                    "A fast and friendly programming language.",
                ),
                (
                    "https://en.example.org/wiki/Example_(programming_language)?x=1&y=2",
                    "Example (programming language) - Wiki",
                    "An encyclopedia article.",
                ),
                (
                    "https://direct.example.net/page",
                    "Direct link without redirect",
                    "",
                ),
            ]
        );
    }

    /// The bot check DuckDuckGo shows to repeated requests is an error of its
    /// own, not an empty result list.
    #[test]
    fn the_bot_check_is_search_blocked() {
        let html = include_str!("fixtures/ddg_blocked.html");
        for status in [202, 200] {
            let error = parse_search_results(status, html).unwrap_err();
            assert!(error.is::<SearchBlocked>(), "status {status}: {error:#}");
        }
    }

    /// Another failed response is an error too, but not a block.
    #[test]
    fn an_error_status_fails_the_search() {
        let error = parse_search_results(503, "").unwrap_err();
        assert!(!error.is::<SearchBlocked>(), "{error:#}");
        assert!(error.to_string().contains("503"), "{error:#}");
    }

    /// Serve the canned result page locally, answering with `status`, and
    /// record the query string of every request.
    async fn spawn_result_page(
        status: u16,
        html: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use axum::http::{StatusCode, Uri};
        use axum::response::{Html, IntoResponse};
        use axum::{Router, routing::get};

        let queries = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = queries.clone();
        let app = Router::new().route(
            "/html/",
            get(move |uri: Uri| {
                let seen = seen.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .push(uri.query().unwrap_or_default().to_string());
                    (StatusCode::from_u16(status).unwrap(), Html(html)).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/html/"), queries)
    }

    /// A search is one HTTP request: the client needs no browser, sends the
    /// query and page offset, and reads the results from the answer.
    #[tokio::test]
    async fn searches_over_http_without_a_browser() {
        let (endpoint, queries) =
            spawn_result_page(200, include_str!("fixtures/ddg_results.html")).await;
        let client = SearchClient::with_endpoint(endpoint).unwrap();

        let results = client.search("rust lang", 2).await.unwrap();

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].url, "https://example-lang.org/");
        assert_eq!(*queries.lock().unwrap(), ["q=rust%20lang&s=20"]);
    }

    /// The bot check reaches the caller as [`SearchBlocked`].
    #[tokio::test]
    async fn a_blocked_search_over_http_is_search_blocked() {
        let (endpoint, _) = spawn_result_page(202, include_str!("fixtures/ddg_blocked.html")).await;
        let client = SearchClient::with_endpoint(endpoint).unwrap();

        let error = client.search("rust lang", 1).await.unwrap_err();

        assert!(error.is::<SearchBlocked>(), "{error:#}");
    }
}
