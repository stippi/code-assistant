//! Deferred tools for providers that cannot load them themselves (see
//! `crate::tool_loading`).

use super::dispatch_tests::fixture;
use super::*;
use crate::tool_loading::{CALL_TOOL, SEARCH_TOOLS, ToolLoading};
use tools_core::spec::capabilities::DEFERRABLE;
use tools_core::{Render, Tool, ToolResult, ToolSpec};

#[derive(serde::Serialize, serde::Deserialize)]
struct Found(String);

impl ToolResult for Found {
    fn is_success(&self) -> bool {
        true
    }
}

impl Render for Found {
    fn status(&self) -> String {
        "found".into()
    }

    fn render(&self, _: &mut ResourcesTracker) -> String {
        self.0.clone()
    }
}

/// A deferrable tool standing in for an MCP tool.
struct JiraSearch {
    calls: Arc<Mutex<Vec<serde_json::Value>>>,
    description_len: usize,
}

#[async_trait::async_trait]
impl Tool for JiraSearch {
    type Input = serde_json::Value;
    type Output = Found;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp__jira__search".into(),
            description: format!("Search Jira issues. {}", "x".repeat(self.description_len)).into(),
            parameters_schema: json!({
                "type": "object",
                "properties": {"issue": {"type": "string"}},
                "required": ["issue"]
            }),
            annotations: None,
            capabilities: ToolSpec::capabilities(&["test", DEFERRABLE]),
            multiline_params: &[],
            hidden: false,
            title_template: None,
        }
    }

    async fn execute<'a>(&self, _: &mut ToolContext<'a>, input: &mut Self::Input) -> Result<Found> {
        self.calls.lock().unwrap().push(input.clone());
        Ok(Found(format!("found {}", input["issue"])))
    }
}

/// Supports tool search like Anthropic's client.
struct NativeSearch;

#[async_trait::async_trait]
impl LLMProvider for NativeSearch {
    async fn send_message(
        &mut self,
        _: LLMRequest,
        _: Option<&StreamingCallback>,
    ) -> Result<llm::LLMResponse> {
        anyhow::bail!("unexpected LLM call")
    }

    fn supports_tool_search(&self) -> bool {
        true
    }
}

struct Setup {
    f: super::dispatch_tests::Fixture,
    jira_calls: Arc<Mutex<Vec<serde_json::Value>>>,
}

/// The probe tool, a deferrable tool of `description_len` and the loading
/// tools, settled for a provider with or without tool search.
fn setup(requests: &[ToolRequest], description_len: usize, native: bool) -> Setup {
    let mut f = fixture(requests);
    let jira_calls = Arc::new(Mutex::new(Vec::new()));
    let mut registry = super::dispatch_tests::probe_registry(&f, &["test"]);
    registry.register(Box::new(JiraSearch {
        calls: jira_calls.clone(),
        description_len,
    }));
    crate::tool_loading::register(&mut registry, &["test"]);
    f.agent.registry = Arc::new(registry);
    if native {
        f.agent.llm_provider = Box::new(NativeSearch);
    }
    f.agent.settle_tool_offer();
    Setup { f, jira_calls }
}

fn offered(agent: &AgentRuntime) -> Vec<(String, bool)> {
    agent
        .offered_tool_definitions()
        .into_iter()
        .map(|definition| (definition.name, definition.defer_loading))
        .collect()
}

fn call(id: &str, name: &str, input: serde_json::Value) -> ToolRequest {
    ToolRequest {
        id: id.into(),
        name: name.into(),
        input,
        start_offset: None,
        end_offset: None,
    }
}

fn rendered(agent: &AgentRuntime, id: &str) -> String {
    agent
        .journal
        .find(id)
        .unwrap()
        .result
        .as_render()
        .render(&mut ResourcesTracker::new())
}

#[test]
fn without_provider_support_deferred_tools_are_replaced_by_the_loading_tools() {
    let mut s = setup(&[], 20_000, false);
    assert_eq!(s.f.agent.tool_loading, ToolLoading::Fallback);
    assert_eq!(
        offered(&s.f.agent),
        [
            ("probe".to_string(), false),
            (SEARCH_TOOLS.to_string(), false),
            (CALL_TOOL.to_string(), false)
        ]
    );
    let prompt = s.f.agent.get_system_prompt();
    assert!(prompt.contains("# Deferred tools"), "{prompt}");
    assert!(prompt.contains("- mcp__jira__search\n"), "{prompt}");
}

#[test]
fn a_provider_with_tool_search_gets_every_tool_flagged() {
    let mut s = setup(&[], 20_000, true);
    assert_eq!(s.f.agent.tool_loading, ToolLoading::Native);
    assert_eq!(
        offered(&s.f.agent),
        [
            ("probe".to_string(), false),
            ("mcp__jira__search".to_string(), true)
        ]
    );
    assert!(!s.f.agent.get_system_prompt().contains("# Deferred tools"));
}

#[test]
fn small_deferrable_tools_are_sent_eagerly() {
    let s = setup(&[], 10, false);
    assert_eq!(s.f.agent.tool_loading, ToolLoading::Eager);
    let names: Vec<String> = offered(&s.f.agent).into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, ["probe", "mcp__jira__search"]);
}

#[tokio::test]
async fn a_search_is_answered_by_the_loop_and_restored_with_the_session() {
    let requests = vec![call(
        "s1",
        SEARCH_TOOLS,
        json!({"query": "select:mcp__jira__search"}),
    )];
    let mut s = setup(&requests, 20_000, false);
    s.f.agent
        .manage_tool_execution(&requests, None)
        .await
        .unwrap();

    let text = rendered(&s.f.agent, "s1");
    assert!(text.contains("## mcp__jira__search"), "{text}");
    assert!(text.contains(CALL_TOOL), "{text}");

    // The answer is stored, not recomputed, and restores through the registry.
    let saved = s.f.saved.saved();
    let restored = saved.executions[0]
        .serialize()
        .unwrap()
        .deserialize(&s.f.agent.registry)
        .unwrap();
    assert_eq!(
        restored
            .result
            .as_render()
            .render(&mut ResourcesTracker::new()),
        text
    );
}

#[tokio::test]
async fn call_tool_runs_the_named_tool_under_the_same_id() {
    let requests = vec![call(
        "c1",
        CALL_TOOL,
        json!({"name": "mcp__jira__search", "arguments": {"issue": "PROJ-1"}}),
    )];
    let mut s = setup(&requests, 20_000, false);
    s.f.agent
        .manage_tool_execution(&requests, None)
        .await
        .unwrap();

    assert_eq!(*s.jira_calls.lock().unwrap(), [json!({"issue": "PROJ-1"})]);
    let execution = s.f.agent.journal.find("c1").unwrap();
    assert_eq!(execution.tool_request.name, "mcp__jira__search");
    assert_eq!(rendered(&s.f.agent, "c1"), "found \"PROJ-1\"");
    // The model's call stays in the history as it was made.
    let history = s.f.agent.message_history();
    let MessageContent::Structured(blocks) = &history[0].content else {
        panic!("structured assistant message");
    };
    assert!(matches!(&blocks[0], ContentBlock::ToolUse { name, .. } if name == CALL_TOOL));
}

#[tokio::test]
async fn call_tool_without_required_arguments_answers_with_the_schema() {
    let requests = vec![call(
        "c1",
        CALL_TOOL,
        json!({"name": "mcp__jira__search", "arguments": {}}),
    )];
    let mut s = setup(&requests, 20_000, false);
    s.f.agent
        .manage_tool_execution(&requests, None)
        .await
        .unwrap();

    assert!(s.jira_calls.lock().unwrap().is_empty());
    let text = rendered(&s.f.agent, "c1");
    assert!(text.contains("Missing required parameter(s)"), "{text}");
    assert!(text.contains("\"required\":[\"issue\"]"), "{text}");
}

#[tokio::test]
async fn call_tool_of_an_unknown_tool_points_to_the_search() {
    let requests = vec![call(
        "c1",
        CALL_TOOL,
        json!({"name": "mcp__nope__x", "arguments": {}}),
    )];
    let mut s = setup(&requests, 20_000, false);
    s.f.agent
        .manage_tool_execution(&requests, None)
        .await
        .unwrap();
    assert!(rendered(&s.f.agent, "c1").contains(SEARCH_TOOLS));
}
