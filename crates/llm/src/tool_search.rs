//! Tool search: tools marked [`ToolDefinition::defer_loading`] stay out of the
//! model's context until the model looks for them.
//!
//! Only the Anthropic Messages API supports this today (stable on Claude
//! Opus/Sonnet/Haiku 4.5 and later, no beta header). Every tool, deferred ones
//! included, is still sent with each request, but the API keeps deferred
//! tools out of the context *and out of the cached prompt prefix*. The model
//! loads them with the API's own regex search tool, which runs on Anthropic's
//! side within the same response — no extra round trip, so no extra read of
//! the cached conversation. A loaded definition is expanded at the position
//! of the search result, i.e. appended, and cached like the rest of the
//! history.
//!
//! The model is told the names of the deferred tools in a system block after
//! the system prompt, so it knows what it can load.
//!
//! See `docs/lazy-tool-loading-plan.md`.

use crate::types::{ApiError, ToolDefinition};
use serde_json::{Value, json};

/// The API's regex tool search (runs on Anthropic's side).
pub(crate) const SEARCH_TOOL_TYPE: &str = "tool_search_tool_regex_20251119";
pub(crate) const SEARCH_TOOL_NAME: &str = "tool_search_tool_regex";

/// Deferred tools are only worth it when their definitions are large: below
/// this many bytes of JSON (roughly 4K tokens) sending them is cheaper than
/// the search tool, the name list and the risk of a missed tool.
pub(crate) const MIN_DEFERRED_BYTES: usize = 16 * 1024;

/// Heading of the system block naming the deferred tools.
const DEFERRED_TOOLS_HEADING: &str = "# Deferred tools";

/// Whether the Anthropic model `model` supports tool search: Claude
/// Opus/Sonnet/Haiku 4.5 and later, and the Fable and Mythos models.
/// Understands the spellings of the first-party API (`claude-opus-4-5`),
/// Bedrock (`anthropic.claude-sonnet-4-5-20250929-v1:0`), Vertex
/// (`claude-opus-4-5@20251101`) and AI Core (`anthropic--claude-4.5-sonnet`).
/// Unknown names count as unsupported.
pub fn anthropic_model_supports_tool_search(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    let Some(start) = model.find("claude") else {
        return false;
    };
    let tokens: Vec<&str> = model[start + "claude".len()..]
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    if tokens
        .iter()
        .any(|token| matches!(*token, "fable" | "mythos"))
    {
        return true;
    }
    if !tokens
        .iter()
        .any(|token| matches!(*token, "opus" | "sonnet" | "haiku"))
    {
        return false;
    }
    // Version numbers have one or two digits; dates have eight.
    let version: Vec<u32> = tokens
        .iter()
        .filter(|token| token.len() <= 2 && token.chars().all(|c| c.is_ascii_digit()))
        .filter_map(|token| token.parse().ok())
        .take(2)
        .collect();
    match version.as_slice() {
        [major, ..] if *major >= 5 => true,
        [4, minor, ..] => *minor >= 5,
        _ => false,
    }
}

/// Whether to defer the deferrable tools of a request: only when their
/// definitions are large enough to pay for the search (see
/// [`MIN_DEFERRED_BYTES`]). Depends on the tool set alone, so the decision
/// stays the same for every request of a conversation with the same tools.
pub fn worth_deferring(tools: &[ToolDefinition]) -> bool {
    let deferred_bytes: usize = tools
        .iter()
        .filter(|tool| tool.defer_loading)
        .map(|tool| tool.name.len() + tool.description.len() + tool.parameters.to_string().len())
        .sum();
    deferred_bytes >= MIN_DEFERRED_BYTES
}

/// The `tools` array of an Anthropic request. Tools keep their order. With
/// `defer`, deferrable tools carry `defer_loading` and the search tool is
/// appended. The cache breakpoint goes on the last tool that is part of the
/// prompt prefix: deferred tools are not, and may not carry one (the API
/// rejects that).
pub(crate) fn anthropic_tools(tools: Vec<ToolDefinition>, defer: bool) -> Vec<Value> {
    let mut tools_json: Vec<Value> = tools
        .into_iter()
        .map(|tool| {
            let mut json = json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters,
            });
            if defer && tool.defer_loading {
                json["defer_loading"] = Value::Bool(true);
            }
            json
        })
        .collect();
    if defer {
        tools_json.push(json!({
            "type": SEARCH_TOOL_TYPE,
            "name": SEARCH_TOOL_NAME,
        }));
    }
    mark_last_loaded_tool_for_cache(&mut tools_json);
    tools_json
}

fn mark_last_loaded_tool_for_cache(tools: &mut [Value]) {
    let search_tool = |tool: &Value| tool["type"] == SEARCH_TOOL_TYPE;
    let deferred = |tool: &Value| tool["defer_loading"] == true;
    // Prefer a regular tool; the search tool takes the marker only when all
    // regular tools are deferred.
    let target = tools
        .iter()
        .rposition(|tool| !deferred(tool) && !search_tool(tool))
        .or_else(|| tools.iter().rposition(|tool| !deferred(tool)));
    if let Some(object) = target.and_then(|index| tools[index].as_object_mut()) {
        object.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
    }
}

/// The system block telling the model which tools it can load, or `None`
/// without deferred tools.
pub(crate) fn deferred_tools_note(tools: &[ToolDefinition]) -> Option<String> {
    let names: Vec<&str> = tools
        .iter()
        .filter(|tool| tool.defer_loading)
        .map(|tool| tool.name.as_str())
        .collect();
    if names.is_empty() {
        return None;
    }
    let mut note = format!(
        "{DEFERRED_TOOLS_HEADING}\n\n\
         These tools are available, but their definitions are not loaded yet. \
         Before calling one, load it with `{SEARCH_TOOL_NAME}`: a pattern like \
         `mcp__jira__search` loads one tool, `mcp__jira__(search|get_issue)` several \
         at once. Once loaded, a tool stays available for the rest of the conversation.\n\n"
    );
    for name in names {
        note.push_str("- ");
        note.push_str(name);
        note.push('\n');
    }
    Some(note)
}

/// Turn a request body built with tool search into one without: for
/// endpoints (gateways, some deployments) that reject it.
pub(crate) fn strip_tool_search(body: &mut Value) {
    drop_tool_search_blocks(body);
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| tool["type"] != SEARCH_TOOL_TYPE);
        for tool in tools.iter_mut() {
            if let Some(object) = tool.as_object_mut() {
                object.remove("defer_loading");
                object.remove("cache_control");
            }
        }
        mark_last_loaded_tool_for_cache(tools);
    }
    if let Some(system) = body.get_mut("system").and_then(Value::as_array_mut) {
        let is_note = |block: &Value| {
            block["text"]
                .as_str()
                .is_some_and(|text| text.starts_with(DEFERRED_TOOLS_HEADING))
        };
        if system.len() > 1 && system.last().is_some_and(is_note) {
            let note = system.pop();
            let cache_control =
                note.and_then(|mut note| note.get_mut("cache_control").map(Value::take));
            if let (Some(cache_control), Some(last)) = (cache_control, system.last_mut()) {
                last["cache_control"] = cache_control;
            }
        }
    }
}

/// Remove the blocks of earlier tool searches from the messages of a request
/// sent without tool search: the API refuses them without its search tool.
/// The tools they loaded are sent in full, so nothing else changes.
pub(crate) fn drop_tool_search_blocks(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let is_search_block = |block: &Value| {
        let block_type = block["type"].as_str().unwrap_or_default();
        (block_type == "server_tool_use" && block["name"] == SEARCH_TOOL_NAME)
            || block_type == "tool_search_tool_result"
    };
    for message in messages.iter_mut() {
        if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
            content.retain(|block| !is_search_block(block));
        }
    }
    // A message that held nothing else is left out: the API rejects empty ones.
    messages.retain(|message| {
        message["content"]
            .as_array()
            .is_none_or(|content| !content.is_empty())
    });
}

/// Endpoints (base URL and model) that refused tool search in this process.
/// LLM clients are created for every agent run; without this, each run would
/// pay for a refused request before falling back.
static REJECTING_ENDPOINTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(Default::default);

/// Whether `endpoint` refused tool search before.
pub(crate) fn endpoint_rejects_tool_search(endpoint: &str) -> bool {
    REJECTING_ENDPOINTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(endpoint)
}

/// Remember that `endpoint` refused tool search.
pub(crate) fn remember_tool_search_rejection(endpoint: String) {
    REJECTING_ENDPOINTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(endpoint);
}

/// Whether `error` is the API (or a gateway in front of it) refusing tool
/// search, as opposed to any other failure.
pub(crate) fn rejects_tool_search(error: &anyhow::Error) -> bool {
    // A 400 arrives as `ApiError::InvalidRequest`, possibly wrapped in an
    // `ApiErrorContext` that renders it unchanged.
    let invalid_request = ApiError::InvalidRequest(String::new()).to_string();
    error.chain().any(|cause| {
        let message = cause.to_string();
        message.starts_with(&invalid_request) && {
            let message = message.to_ascii_lowercase();
            ["defer_loading", "tool_search", "tool_reference"]
                .iter()
                .any(|needle| message.contains(needle))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, defer_loading: bool, description_len: usize) -> ToolDefinition {
        ToolDefinition {
            name: name.to_string(),
            description: "x".repeat(description_len),
            parameters: json!({"type": "object", "properties": {}}),
            defer_loading,
        }
    }

    #[test]
    fn model_support() {
        for model in [
            "claude-opus-4-5",
            "claude-opus-4-5-20251101",
            "claude-sonnet-4-5-20250929",
            "claude-haiku-4-5",
            "claude-opus-4-8",
            "claude-sonnet-5-5",
            "claude-opus-5",
            "claude-fable-5-2",
            "claude-mythos-5-1",
            "anthropic.claude-sonnet-4-5-20250929-v1:0",
            "us.anthropic.claude-opus-4-6-v1",
            "claude-opus-4-5@20251101",
            "anthropic--claude-4.5-sonnet",
            "anthropic--claude-4.8-opus",
            "anthropic--claude-5-sonnet",
        ] {
            assert!(anthropic_model_supports_tool_search(model), "{model}");
        }
        for model in [
            "claude-opus-4-1",
            "claude-opus-4",
            "claude-sonnet-4-20250514",
            "anthropic.claude-sonnet-4-20250514-v1:0",
            "claude-3-5-sonnet-20241022",
            "claude-3-opus-20240229",
            "claude-3.5-sonnet",
            "claude-private-preview",
            "ignored",
            "gpt-5.4",
            "MiniMax-M2",
        ] {
            assert!(!anthropic_model_supports_tool_search(model), "{model}");
        }
    }

    #[test]
    fn small_deferrable_sets_are_sent_eagerly() {
        let tools = vec![
            tool("read_files", false, 50_000),
            tool("mcp__a__b", true, 100),
        ];
        assert!(!worth_deferring(&tools));
        let tools = vec![
            tool("read_files", false, 100),
            tool("mcp__a__b", true, 20_000),
        ];
        assert!(worth_deferring(&tools));
    }

    #[test]
    fn deferred_tools_carry_the_flag_and_the_search_tool_is_appended() {
        let tools = anthropic_tools(
            vec![
                tool("read_files", false, 10),
                tool("mcp__jira__search", true, 10),
                tool("write_file", false, 10),
                tool("mcp__jira__get", true, 10),
            ],
            true,
        );
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "read_files",
                "mcp__jira__search",
                "write_file",
                "mcp__jira__get",
                SEARCH_TOOL_NAME
            ]
        );
        assert!(tools[0].get("defer_loading").is_none());
        assert_eq!(tools[1]["defer_loading"], true);
        assert_eq!(tools[3]["defer_loading"], true);
        assert_eq!(tools[4]["type"], SEARCH_TOOL_TYPE);
        // The breakpoint sits on the last regular tool in the prefix, never on
        // a deferred one.
        let marked: Vec<usize> = tools
            .iter()
            .enumerate()
            .filter(|(_, t)| t.get("cache_control").is_some())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(marked, [2]);
    }

    #[test]
    fn without_deferral_the_request_is_unchanged() {
        let tools = anthropic_tools(
            vec![
                tool("read_files", false, 10),
                tool("mcp__jira__search", true, 10),
            ],
            false,
        );
        assert_eq!(tools.len(), 2);
        assert!(tools.iter().all(|t| t.get("defer_loading").is_none()));
        assert!(tools[1].get("cache_control").is_some());
        assert!(tools[0].get("cache_control").is_none());
    }

    #[test]
    fn all_regular_tools_deferred_puts_the_breakpoint_on_the_search_tool() {
        let tools = anthropic_tools(vec![tool("mcp__a__b", true, 10)], true);
        assert!(tools[0].get("cache_control").is_none());
        assert!(tools[1].get("cache_control").is_some());
    }

    #[test]
    fn note_names_the_deferred_tools() {
        let note = deferred_tools_note(&[
            tool("read_files", false, 1),
            tool("mcp__jira__search", true, 1),
        ])
        .unwrap();
        assert!(note.starts_with(DEFERRED_TOOLS_HEADING));
        assert!(note.contains("- mcp__jira__search\n"));
        assert!(!note.contains("read_files"));
        assert!(deferred_tools_note(&[tool("read_files", false, 1)]).is_none());
    }

    #[test]
    fn stripping_restores_a_plain_request() {
        let tool_defs = vec![
            tool("read_files", false, 10),
            tool("mcp__jira__search", true, 10),
        ];
        let mut body = json!({
            "system": [
                {"type": "text", "text": "You are helpful."},
                {
                    "type": "text",
                    "text": deferred_tools_note(&tool_defs).unwrap(),
                    "cache_control": {"type": "ephemeral"}
                },
            ],
            "tools": anthropic_tools(tool_defs.clone(), true),
        });
        strip_tool_search(&mut body);
        assert_eq!(body["tools"], json!(anthropic_tools(tool_defs, false)));
        assert_eq!(
            body["system"],
            json!([{
                "type": "text",
                "text": "You are helpful.",
                "cache_control": {"type": "ephemeral"}
            }])
        );
    }

    #[test]
    fn only_invalid_requests_about_tool_search_count_as_rejection() {
        let rejection: anyhow::Error = ApiError::InvalidRequest(
            r#"{"error":{"message":"tools.3.defer_loading: Extra inputs are not permitted"}}"#
                .to_string(),
        )
        .into();
        assert!(rejects_tool_search(&rejection));
        let other: anyhow::Error = ApiError::InvalidRequest("max_tokens too large".into()).into();
        assert!(!rejects_tool_search(&other));
        let overloaded: anyhow::Error = ApiError::ServiceError("tool_search busy".into()).into();
        assert!(!rejects_tool_search(&overloaded));
    }
}
