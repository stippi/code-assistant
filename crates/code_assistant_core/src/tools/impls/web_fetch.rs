use crate::tools::core::{
    Render, ResourcesTracker, Tool, ToolContext, ToolResult, ToolSpec, capabilities,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;
use web::{BrowserTimeouts, WebPage};

// Input type for the web_fetch tool
#[derive(Deserialize, Serialize)]
pub struct WebFetchInput {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selectors: Option<Vec<String>>,
}

// Output type
#[derive(Serialize, Deserialize)]
pub struct WebFetchOutput {
    pub page: WebPage,
    pub error: Option<String>,
}

// Render implementation for output formatting
impl Render for WebFetchOutput {
    fn status(&self) -> String {
        if let Some(e) = &self.error {
            format!("Failed to fetch page: {e}")
        } else {
            "Page fetched successfully".to_string()
        }
    }

    fn render(&self, _tracker: &mut ResourcesTracker) -> String {
        if let Some(e) = &self.error {
            return format!("Failed to fetch page: {e}");
        }

        format!(
            "Page fetched successfully:\n>>>>> CONTENT:\n{}\n<<<<< END CONTENT",
            self.page.content
        )
    }
}

// ToolResult implementation
impl ToolResult for WebFetchOutput {
    fn is_success(&self) -> bool {
        self.error.is_none()
    }
}

// The tool implementation
pub struct WebFetchTool;

#[async_trait::async_trait]
impl Tool for WebFetchTool {
    type Input = WebFetchInput;
    type Output = WebFetchOutput;

    fn spec(&self) -> ToolSpec {
        let description = concat!(
            "Fetch and extract content from a web page.\n",
            "This tool downloads the specified web page and converts its content to a readable format.\n",
            "Optionally, you can provide CSS selectors to extract specific sections of the page.\n",
            "The tool handles various formats and cleans up the output to provide readable content that ",
            "can be used for further analysis."
        );
        ToolSpec {
            name: "web_fetch".into(),
            description: description.into(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "url": {
                        "examples": ["https://example.com/docs"],
                        "type": "string",
                        "description": "URL of the web page to fetch"
                    },
                    "selectors": {
                        "type": "array",
                        "description": "Optional CSS selectors to extract specific content",
                        "items": {
                            "type": "string"
                        }
                    }
                },
                "required": ["url"]
            }),
            annotations: Some(json!({
                "readOnlyHint": true,
                "idempotentHint": true,
                "openWorldHint": true
            })),
            // Note: can be disabled in read-only sub-agents if needed later.
            capabilities: ToolSpec::capabilities(&[
                capabilities::READ_ONLY,
                capabilities::SCOPE_MCP,
                capabilities::SCOPE_AGENT,
                capabilities::SCOPE_AGENT_DIFF,
                capabilities::SCOPE_SUBAGENT_DEFAULT,
                capabilities::SCOPE_SUBAGENT_DEFAULT_DIFF,
            ]),
            multiline_params: &[],
            hidden: false,
            title_template: Some("Fetching {url}"),
        }
    }

    async fn execute<'a>(
        &self,
        context: &mut ToolContext<'a>,
        input: &mut Self::Input,
    ) -> Result<Self::Output> {
        // A throwaway headless browser per call, not one of the agent's
        // browsers: no shared cookies, nothing in the browser panel, and no
        // dependency on the browser tool group being on. The user's Stop
        // abandons the fetch; dropping it kills that browser.
        let fetch = web::fetch_page(&input.url, BrowserTimeouts::default());
        let result = tokio::select! {
            biased;
            _ = context.cancelled() => None,
            result = fetch => Some(result),
        };
        let error = match result {
            Some(Ok(page)) => return Ok(WebFetchOutput { page, error: None }),
            Some(Err(e)) => format!("{e:#}"),
            None => "the fetch was stopped by the user".to_string(),
        };
        Ok(WebFetchOutput {
            page: WebPage::default(),
            error: Some(error),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rendering() {
        // Create sample output
        let output = WebFetchOutput {
            page: WebPage {
                url: "https://example.com".to_string(),
                content: "This is the page content.".to_string(),
            },
            error: None,
        };

        // Test rendering
        let mut tracker = ResourcesTracker::new();
        let rendered = output.render(&mut tracker);

        assert!(rendered.contains("Page fetched successfully"));
        assert!(rendered.contains("This is the page content."));
    }

    #[test]
    fn test_error_rendering() {
        // Create error output
        let output = WebFetchOutput {
            page: WebPage::default(),
            error: Some("Connection failed".to_string()),
        };

        // Test rendering
        let mut tracker = ResourcesTracker::new();
        let rendered = output.render(&mut tracker);

        assert!(rendered.contains("Failed to fetch page: Connection failed"));
    }

    /// A stopped run does not wait for the page. (The token is cancelled
    /// up front so the test needs no browser; the fetch races it either
    /// way.)
    #[tokio::test]
    async fn a_stopped_run_abandons_the_fetch() {
        let mut fixture = crate::mocks::ToolTestFixture::new();
        let mut context = fixture.context();
        let cancellation = tools_core::RunCancellation::default();
        cancellation.cancel();
        context.cancellation = Some(cancellation);
        let mut input = WebFetchInput {
            url: "http://127.0.0.1:9/".into(),
            selectors: None,
        };

        let output = WebFetchTool
            .execute(&mut context, &mut input)
            .await
            .unwrap();

        assert!(!output.is_success());
        let rendered = output.render(&mut ResourcesTracker::new());
        assert!(rendered.contains("stopped by the user"), "{rendered}");
    }

    /// Outputs stored by earlier versions carry a `metadata` object; they
    /// still load.
    #[test]
    fn stored_output_with_metadata_still_loads() {
        let output: WebFetchOutput = serde_json::from_value(json!({
            "page": {
                "url": "https://example.com",
                "content": "Stored content",
                "metadata": {"date": null, "domain_score": 50, "page_type": "Other"}
            },
            "error": null
        }))
        .unwrap();

        assert_eq!(output.page.content, "Stored content");
    }
}
