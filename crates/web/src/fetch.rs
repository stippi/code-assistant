//! Fetch one web page as Markdown: render it in a throwaway headless
//! browser, take the HTML of its main content and convert that.
//!
//! The browser is a [`BrowserSession`] of its own, not one of the agent's:
//! every step is bounded by its [`BrowserTimeouts`], JavaScript dialogs are
//! answered, and the browser is closed again whether the fetch worked or not.

use crate::browser::BrowserLaunchConfig;
use crate::browser_session::BrowserSession;
use crate::client::PageMetadata;
use crate::tab::BrowserTimeouts;
use anyhow::Result;
use htmd::{Element, HtmlToMarkdown};
use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;

/// Where a page keeps its main content; the body when none of them matches.
const CONTENT_SELECTOR: &str = "main, article, #content, .content";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WebPage {
    pub url: String,
    pub content: String,
    pub metadata: PageMetadata,
}

/// Load `url` in a fresh ephemeral, headless browser and return its main
/// content as Markdown. A page that does not finish loading, or stops
/// answering, fails with a [`BrowserTimeout`](crate::BrowserTimeout) naming
/// the step, within `timeouts`.
pub async fn fetch_page(url: &str, timeouts: BrowserTimeouts) -> Result<WebPage> {
    let url = Url::parse(url)?;
    let session = BrowserSession::open(BrowserLaunchConfig::default(), "web_fetch")
        .await?
        .with_timeouts(timeouts);
    let html = content_html(&session, &url).await;
    session.close().await;
    Ok(WebPage {
        url: url.to_string(),
        content: html_to_markdown(&html?, &url),
        metadata: PageMetadata::default(),
    })
}

/// The inner HTML of the page's main content, else of its body.
async fn content_html(session: &BrowserSession, url: &Url) -> Result<String> {
    let tab = session.active_tab()?;
    tab.navigate(url.as_str()).await?;
    if let Some(html) = tab.inner_html(CONTENT_SELECTOR).await? {
        return Ok(html);
    }
    tab.inner_html("body")
        .await?
        .ok_or_else(|| anyhow::anyhow!("the page has no body"))
}

/// Markdown for the HTML of a page loaded from `url`, without scripts,
/// styles, SVGs and images, with links relative to the site made absolute.
fn html_to_markdown(html: &str, url: &Url) -> String {
    let converter = HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style", "noscript"])
        .add_handler(vec!["svg"], |_: Element| Some("".to_string()))
        .build();
    let content = converter.convert(html).unwrap();

    let image_pattern = Regex::new(r"!\[.*?\]\([^)]*\)\n?").unwrap();
    let empty_heading_pattern = Regex::new(r"\n*#+ *\n+").unwrap();
    let relative_link_pattern = Regex::new(r"\[([^\]]+)\]\(/[^)]+\)").unwrap();
    let multiple_newlines = Regex::new(r"\n{3,}").unwrap();
    let empty_brackets = Regex::new(r"\[\]").unwrap();

    let mut content = image_pattern.replace_all(&content, "").to_string();
    content = empty_heading_pattern.replace_all(&content, "").to_string();
    content = multiple_newlines.replace_all(&content, "\n\n").to_string();
    content = empty_brackets.replace_all(&content, "").to_string();

    let base_url = url.origin().ascii_serialization();
    relative_link_pattern
        .replace_all(&content, |caps: &regex::Captures| {
            let link_text = &caps[1];
            let link_url = &caps[0][caps[1].len() + 3..].trim_end_matches(')');
            format!("[{link_text}]({base_url}{link_url})")
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Headings and paragraphs become Markdown; scripts, styles, SVGs and
    /// images are dropped; links to the same site get its origin.
    #[test]
    fn converts_the_content_to_markdown() {
        let url = Url::parse("https://example.com/docs/page").unwrap();
        let html = "<h1>Title</h1>\
                    <script>var x = 1;</script><style>p { color: red }</style>\
                    <p>Read <a href=\"/guide\">the guide</a> or \
                    <a href=\"https://other.org/x\">elsewhere</a>.</p>\
                    <img src=\"/logo.png\" alt=\"Logo\"><svg><text>icon</text></svg>\
                    <p>End</p>";

        assert_eq!(
            html_to_markdown(html, &url),
            "# Title\n\n\
             Read [the guide](https://example.com/guide) or [elsewhere](https://other.org/x).\n\n\
             End"
        );
    }
}
