use crate::browser::{BrowserLaunchConfig, LaunchedBrowser};
use anyhow::Result;
use htmd::{Element, HtmlToMarkdown};
use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;

pub struct WebClient {
    browser: LaunchedBrowser,
}

impl WebClient {
    pub async fn new() -> Result<Self> {
        // Ephemeral, headless profile: the old behavior, now expressed through
        // the shared launch path (see `browser::LaunchedBrowser`).
        let browser = LaunchedBrowser::launch(BrowserLaunchConfig::default()).await?;

        Ok(Self { browser })
    }

    pub async fn fetch(&self, url: &str) -> Result<WebPage> {
        let url = Url::parse(url)?;
        let page = self.browser.browser.new_page(url.as_str()).await?;

        // Wait for page to load
        let page = page.wait_for_navigation().await?;

        // Get content either from main content or body
        let html = if let Ok(main) = page.find_element("main, article, #content, .content").await {
            main.inner_html().await?.unwrap_or_default()
        } else {
            let body = page.find_element("body").await?;
            body.inner_html().await?.unwrap_or_default()
        };

        // Convert HTML to Markdown with improved handlers
        let converter = HtmlToMarkdown::builder()
            .skip_tags(vec!["script", "style", "noscript"])
            .add_handler(vec!["svg"], |_: Element| Some("".to_string()))
            // .add_handler(vec!["img"], |elem: Element| {
            //     elem.attrs.
            //     let alt = elem.attr("alt").unwrap_or("Image");
            //     if !alt.is_empty() {
            //         Some(format!("[{}]", alt))
            //     } else {
            //         Some("".to_string())
            //     }
            // })
            .build();
        let content = converter.convert(&html).unwrap();

        // Clean up the markdown
        let image_pattern = Regex::new(r"!\[.*?\]\([^)]*\)\n?").unwrap();
        let empty_heading_pattern = Regex::new(r"\n*#+ *\n+").unwrap();
        let relative_link_pattern = Regex::new(r"\[([^\]]+)\]\(/[^)]+\)").unwrap();
        let multiple_newlines = Regex::new(r"\n{3,}").unwrap();
        let empty_brackets = Regex::new(r"\[\]").unwrap();

        // Apply cleanup
        let mut content = image_pattern.replace_all(&content, "").to_string();
        content = empty_heading_pattern.replace_all(&content, "").to_string();
        content = multiple_newlines.replace_all(&content, "\n\n").to_string();
        content = empty_brackets.replace_all(&content, "").to_string();

        // Handle relative links (preserve links as in original code)
        let base_url = url.origin().ascii_serialization();
        content = relative_link_pattern
            .replace_all(&content, |caps: &regex::Captures| {
                let link_text = &caps[1];
                let link_url = &caps[0][caps[1].len() + 3..].trim_end_matches(')');
                format!("[{link_text}]({base_url}{link_url})")
            })
            .into_owned();

        Ok(WebPage {
            url: url.to_string(),
            content,
            metadata: PageMetadata::default(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WebPage {
    pub url: String,
    pub content: String,
    pub metadata: PageMetadata,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageMetadata {
    pub date: Option<String>,
    pub domain_score: u8, // 0-100
    pub page_type: PageType,
}

impl Default for PageMetadata {
    fn default() -> Self {
        Self {
            date: None,
            domain_score: 50, // Neutral score for now
            page_type: PageType::Other,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PageType {
    Documentation,
    Blog,
    Forum,
    Academic,
    Other,
}
