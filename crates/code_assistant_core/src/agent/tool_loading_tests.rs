//! Deferred (MCP) tools with a provider that cannot load them itself: the
//! agent's own fallback (`agent_core::tool_loading`), end to end.

use super::*;
use crate::agent::persistence::NoOpStatePersistence;
use crate::mocks::{
    MockLLMProvider, MockProjectManager, MockUI, create_command_executor_mock,
    create_test_response, create_test_response_text,
};
use crate::tools::core::{Render, ResourcesTracker, Tool, ToolContext, ToolResult, ToolSpec};
use crate::types::ToolSyntax;
use llm::types::*;
use sandbox::SandboxPolicy;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Only in the tool's description: tells whether its definition reached the
/// model.
const DESCRIPTION_MARKER: &str = "JIRA-SEARCH-DEFINITION";

#[derive(serde::Serialize, serde::Deserialize)]
struct Issues(String);

impl ToolResult for Issues {
    fn is_success(&self) -> bool {
        true
    }
}

impl Render for Issues {
    fn status(&self) -> String {
        "found".into()
    }

    fn render(&self, _: &mut ResourcesTracker) -> String {
        self.0.clone()
    }
}

/// Stands in for a large MCP tool.
struct JiraSearch {
    calls: Arc<Mutex<Vec<serde_json::Value>>>,
}

#[async_trait::async_trait]
impl Tool for JiraSearch {
    type Input = serde_json::Value;
    type Output = Issues;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp__jira__search".into(),
            description: format!("{DESCRIPTION_MARKER} Search issues. {}", "x".repeat(20_000))
                .into(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {"issue": {"type": "string", "description": "Issue key"}},
                "required": ["issue"]
            }),
            annotations: None,
            capabilities: crate::tools::mcp::MCP_TOOL_CAPABILITIES
                .iter()
                .map(|tag| std::borrow::Cow::Borrowed(*tag))
                .collect(),
            multiline_params: &[],
            hidden: false,
            title_template: None,
        }
    }

    async fn execute<'a>(
        &self,
        _: &mut ToolContext<'a>,
        input: &mut Self::Input,
    ) -> anyhow::Result<Issues> {
        self.calls.lock().unwrap().push(input.clone());
        Ok(Issues(format!("PROJ-1 is open ({})", input["issue"])))
    }
}

fn agent_with_jira(
    responses: Vec<LLMResponse>,
    tool_syntax: ToolSyntax,
) -> (Agent, MockLLMProvider, Arc<Mutex<Vec<serde_json::Value>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut registry = crate::tools::core::ToolRegistry::new();
    crate::tools::register_default_tools(
        &mut registry,
        &crate::tools::config::ToolsConfig::default(),
    );
    registry.register(Box::new(JiraSearch {
        calls: calls.clone(),
    }));
    let mock_llm = MockLLMProvider::new(responses.into_iter().map(Ok).collect());
    let components = AgentComponents::new(
        Box::new(mock_llm.clone()),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        Arc::new(registry),
    );
    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };
    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    (agent, mock_llm, calls)
}

fn tool_names(request: &LLMRequest) -> Vec<String> {
    request
        .tools
        .iter()
        .flatten()
        .map(|tool| tool.name.clone())
        .collect()
}

fn message_text(message: &Message) -> String {
    match &message.content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Structured(blocks) => blocks
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text, .. } => text.clone(),
                ContentBlock::ToolResult { content, .. } => content.text_content().to_string(),
                _ => String::new(),
            })
            .collect(),
    }
}

#[tokio::test]
async fn native_tool_calling_loads_and_calls_a_deferred_tool_through_the_loading_tools()
-> anyhow::Result<()> {
    // Served in reverse order.
    let (mut agent, mock_llm, calls) = agent_with_jira(
        vec![
            create_test_response_text("PROJ-1 is open."),
            create_test_response(
                "call-1",
                "call_tool",
                serde_json::json!({"name": "mcp__jira__search", "arguments": {"issue": "PROJ-1"}}),
                "Searching.",
            ),
            create_test_response(
                "search-1",
                "search_tools",
                serde_json::json!({"query": "select:mcp__jira__search"}),
                "Loading the Jira tool.",
            ),
        ],
        ToolSyntax::Native,
    );
    agent.append_message(Message::new_user("Is PROJ-1 open?"))?;
    agent.run_single_iteration().await?;

    let requests = mock_llm.get_requests();
    assert_eq!(requests.len(), 3);
    // The deferred tool is left out of every request and only named in the
    // system prompt; the request prefix never changes.
    for request in &requests {
        let names = tool_names(request);
        assert!(
            !names.contains(&"mcp__jira__search".to_string()),
            "{names:?}"
        );
        assert!(names.contains(&"search_tools".to_string()), "{names:?}");
        assert!(names.contains(&"call_tool".to_string()), "{names:?}");
        assert!(request.system_prompt.contains("- mcp__jira__search\n"));
        assert!(!request.system_prompt.contains(DESCRIPTION_MARKER));
        assert_eq!(tool_names(request), tool_names(&requests[0]));
        assert_eq!(request.system_prompt, requests[0].system_prompt);
    }
    // The search answers with the definition, the call runs the tool.
    let loaded = message_text(requests[1].messages.last().unwrap());
    assert!(loaded.contains(DESCRIPTION_MARKER), "{loaded}");
    assert_eq!(
        *calls.lock().unwrap(),
        [serde_json::json!({"issue": "PROJ-1"})]
    );
    let result = message_text(requests[2].messages.last().unwrap());
    assert!(result.contains("PROJ-1 is open"), "{result}");
    Ok(())
}

#[tokio::test]
async fn a_text_dialect_loads_the_definition_and_calls_the_tool_directly() -> anyhow::Result<()> {
    let (mut agent, mock_llm, calls) = agent_with_jira(
        vec![
            create_test_response_text("PROJ-1 is open."),
            create_test_response_text(concat!(
                "<tool:mcp__jira__search>\n",
                "<param:issue>PROJ-1</param:issue>\n",
                "</tool:mcp__jira__search>"
            )),
            create_test_response_text(concat!(
                "<tool:search_tools>\n",
                "<param:query>jira</param:query>\n",
                "</tool:search_tools>"
            )),
        ],
        ToolSyntax::Xml,
    );
    agent.append_message(Message::new_user("Is PROJ-1 open?"))?;
    agent.run_single_iteration().await?;

    let requests = mock_llm.get_requests();
    assert_eq!(requests.len(), 3);
    let prompt = &requests[0].system_prompt;
    assert!(prompt.contains("- mcp__jira__search\n"));
    assert!(!prompt.contains(DESCRIPTION_MARKER));
    // No proxy for text dialects.
    assert!(!prompt.contains("call_tool"));
    let loaded = message_text(requests[1].messages.last().unwrap());
    assert!(loaded.contains(DESCRIPTION_MARKER), "{loaded}");
    assert!(loaded.contains("<tool:mcp__jira__search>"), "{loaded}");
    assert_eq!(
        *calls.lock().unwrap(),
        [serde_json::json!({"issue": "PROJ-1"})]
    );
    assert!(requests.iter().all(|r| &r.system_prompt == prompt));
    Ok(())
}
