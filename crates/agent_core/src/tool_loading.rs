//! Loading deferred tools on demand.
//!
//! Tools tagged [`DEFERRABLE`](tools_core::spec::capabilities::DEFERRABLE) (e.g. those of MCP servers) are worth keeping
//! out of the model's context until it needs them, once their definitions are
//! large (see [`llm::tool_search::worth_deferring`]). A run settles how:
//!
//! - [`ToolLoading::Native`]: the provider loads them itself (Anthropic's tool
//!   search); every tool is sent, deferred ones flagged.
//! - [`ToolLoading::Fallback`]: for every other provider, and for the text
//!   dialects. Deferred tools are left out of the request, the system prompt
//!   names them, and the model loads their definitions with
//!   [`SEARCH_TOOLS`]. With native tool calling it calls them through
//!   [`CALL_TOOL`], since a tool missing from the request's `tools` cannot be
//!   called directly; the loop unwraps such a call into a call of the named
//!   tool before anything else sees it (permissions, journal, execution). Text
//!   dialects parse any registered tool, so they call loaded tools directly.
//! - [`ToolLoading::Eager`]: nothing is deferred.
//!
//! The fallback keeps the prompt cache intact: the request's tool list never
//! changes, and a search's result is appended to the conversation like any
//! tool result, its text stored with the call so a replay is byte-identical.
//! A [`CALL_TOOL`] call whose arguments are obviously wrong is answered with
//! the tool's schema, so the model may call a tool straight from the name list
//! and only pays for a search when it guessed wrong.

use crate::execution::RuntimeToolOutput;
use crate::types::ToolRequest;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Cow;
use tools_core::spec::capabilities::{FULL_OUTPUT, READ_ONLY};
use tools_core::{
    AnnotatedToolDefinition, Render, ResourcesTracker, Tool, ToolContext, ToolRegistry, ToolResult,
    ToolSpec,
};

/// Loads the definitions of deferred tools.
pub const SEARCH_TOOLS: &str = "search_tools";
/// Calls a deferred tool (native tool calling only).
pub const CALL_TOOL: &str = "call_tool";

/// Results per search unless the model asks for another number.
const DEFAULT_MAX_RESULTS: usize = 5;
const MAX_RESULTS_LIMIT: usize = 20;

/// How a run offers deferrable tools (see the module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolLoading {
    #[default]
    Eager,
    Native,
    Fallback,
}

impl ToolLoading {
    /// Decide for a run offering `tools` (the loading tools themselves
    /// excluded). `native_support`: the provider loads deferred tools itself
    /// and the dialect is native tool calling. `fallback_registered`: the
    /// registry holds [`SEARCH_TOOLS`] and [`CALL_TOOL`] for this scope.
    pub fn decide(
        tools: &[AnnotatedToolDefinition],
        native_support: bool,
        fallback_registered: bool,
    ) -> Self {
        let definitions: Vec<llm::ToolDefinition> =
            tools.iter().map(crate::types::to_tool_definition).collect();
        if !llm::tool_search::worth_deferring(&definitions) {
            ToolLoading::Eager
        } else if native_support {
            ToolLoading::Native
        } else if fallback_registered {
            ToolLoading::Fallback
        } else {
            ToolLoading::Eager
        }
    }
}

/// Whether `name` is one of the tools of the fallback.
pub fn is_loading_tool(name: &str) -> bool {
    name == SEARCH_TOOLS || name == CALL_TOOL
}

/// Register [`SEARCH_TOOLS`] and [`CALL_TOOL`], carrying `capabilities` (the
/// application's scope tags). The loop answers both itself; they are offered
/// only while a run uses the fallback.
pub fn register(registry: &mut ToolRegistry, capabilities: &[&'static str]) {
    let capabilities: Vec<Cow<'static, str>> =
        capabilities.iter().map(|tag| Cow::Borrowed(*tag)).collect();
    registry.register(Box::new(SearchToolsTool {
        capabilities: capabilities.clone(),
    }));
    registry.register(Box::new(CallToolTool { capabilities }));
}

/// The system prompt section naming the deferred tools.
pub fn catalog_section(deferred: &[AnnotatedToolDefinition], native_tools: bool) -> String {
    let how_to_call = if native_tools {
        format!("then call one with `{CALL_TOOL}`, passing its name and its parameters")
    } else {
        "then call them like any other tool".to_string()
    };
    let mut section = format!(
        "# Deferred tools\n\n\
         These tools are available, but their definitions are not loaded yet. Load the ones \
         you need with `{SEARCH_TOOLS}` (`select:<name>,<name>` loads exactly these, or search \
         by keywords), {how_to_call}. A loaded definition stays in the conversation; there is \
         no need to load a tool again.\n\n"
    );
    for tool in deferred {
        section.push_str("- ");
        section.push_str(&tool.name);
        section.push('\n');
    }
    section
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SearchToolsInput {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_results: Option<usize>,
}

/// The answer to a search: the loaded tools and the text the model reads,
/// fixed when the search ran (a replay must not re-render it from tools
/// whose descriptions may have changed since).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSearchOutput {
    pub query: String,
    pub loaded: Vec<String>,
    pub text: String,
}

impl Render for ToolSearchOutput {
    fn status(&self) -> String {
        match self.loaded.len() {
            0 => "No matching tools".to_string(),
            1 => "Loaded 1 tool".to_string(),
            n => format!("Loaded {n} tools"),
        }
    }

    fn render(&self, _: &mut ResourcesTracker) -> String {
        self.text.clone()
    }

    fn render_for_ui(&self, _: &mut ResourcesTracker) -> String {
        if self.loaded.is_empty() {
            self.text.clone()
        } else {
            self.loaded.join("\n")
        }
    }
}

impl ToolResult for ToolSearchOutput {
    fn is_success(&self) -> bool {
        true
    }
}

/// Run a search over the `deferred` tools and render the answer. With native
/// tool calling the definitions are given as JSON Schema, for a text dialect
/// as `dialect_docs` renders them.
pub fn search(
    input: &SearchToolsInput,
    deferred: &[AnnotatedToolDefinition],
    native_tools: bool,
    dialect_docs: impl FnOnce(&[AnnotatedToolDefinition]) -> Option<String>,
) -> ToolSearchOutput {
    let max_results = input
        .max_results
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .clamp(1, MAX_RESULTS_LIMIT);
    let found = find(&input.query, deferred, max_results);
    let loaded: Vec<String> = found.iter().map(|tool| tool.name.clone()).collect();
    let text = if found.is_empty() {
        let names: Vec<&str> = deferred.iter().map(|tool| tool.name.as_str()).collect();
        format!(
            "No deferred tool matches \"{}\". The deferred tools are: {}",
            input.query,
            names.join(", ")
        )
    } else {
        let found: Vec<AnnotatedToolDefinition> = found.into_iter().cloned().collect();
        if native_tools {
            json_schema_docs(&found)
        } else {
            let docs = dialect_docs(&found).unwrap_or_else(|| json_schema_docs(&found));
            format!("{docs}\n\nCall these tools like any other tool.")
        }
    };
    ToolSearchOutput {
        query: input.query.clone(),
        loaded,
        text,
    }
}

fn json_schema_docs(tools: &[AnnotatedToolDefinition]) -> String {
    let mut text = String::new();
    for tool in tools {
        text.push_str(&format!(
            "## {}\n\n{}\n\nParameters (JSON Schema): {}\n\n",
            tool.name, tool.description, tool.parameters
        ));
    }
    text.push_str(&format!(
        "Call these tools with `{CALL_TOOL}`: `name` is the tool's name, `arguments` its \
         parameters as a JSON object."
    ));
    text
}

/// The deferred tools matching `query`, best first: `select:a,b` names them
/// exactly; otherwise each word scores where it occurs (name, description,
/// parameter names), and a word starting with `+` must occur in the name.
fn find<'a>(
    query: &str,
    deferred: &'a [AnnotatedToolDefinition],
    max_results: usize,
) -> Vec<&'a AnnotatedToolDefinition> {
    let query = query.trim();
    if let Some(names) = query.strip_prefix("select:") {
        let mut found: Vec<&AnnotatedToolDefinition> = Vec::new();
        for tool in names
            .split(',')
            .map(str::trim)
            .filter_map(|name| deferred.iter().find(|tool| tool.name == name))
        {
            if found.len() == MAX_RESULTS_LIMIT {
                break;
            }
            if !found.iter().any(|seen| seen.name == tool.name) {
                found.push(tool);
            }
        }
        return found;
    }
    let words: Vec<(bool, String)> = query
        .split_whitespace()
        .map(|word| match word.strip_prefix('+') {
            Some(required) => (true, required.to_lowercase()),
            None => (false, word.to_lowercase()),
        })
        .filter(|(_, word)| !word.is_empty())
        .collect();
    let mut scored: Vec<(usize, usize, &AnnotatedToolDefinition)> = deferred
        .iter()
        .enumerate()
        .filter_map(|(index, tool)| {
            let name = tool.name.to_lowercase();
            let description = tool.description.to_lowercase();
            let parameters = parameter_text(&tool.parameters);
            if words
                .iter()
                .any(|(required, word)| *required && !name.contains(word.as_str()))
            {
                return None;
            }
            let score: usize = words
                .iter()
                .map(|(_, word)| {
                    let word = word.as_str();
                    if name == word {
                        10
                    } else {
                        3 * usize::from(name.contains(word))
                            + usize::from(description.contains(word))
                            + usize::from(parameters.contains(word))
                    }
                })
                .sum();
            (score > 0).then_some((score, index, tool))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(max_results)
        .map(|(_, _, tool)| tool)
        .collect()
}

/// Names and descriptions of a schema's parameters, lower-cased.
fn parameter_text(schema: &Value) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return String::new();
    };
    let mut text = String::new();
    for (name, property) in properties {
        text.push_str(&name.to_lowercase());
        text.push(' ');
        if let Some(description) = property.get("description").and_then(Value::as_str) {
            text.push_str(&description.to_lowercase());
            text.push(' ');
        }
    }
    text
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CallToolInput {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

/// Turn a [`CALL_TOOL`] call into a call of the tool it names (same id), or
/// the message to answer it with.
pub fn unwrap_call(
    request: &ToolRequest,
    registry: &ToolRegistry,
) -> std::result::Result<ToolRequest, String> {
    let input: CallToolInput = serde_json::from_value(request.input.clone()).map_err(|error| {
        format!("Invalid {CALL_TOOL} input: {error}. Pass the tool's `name` and its `arguments`.")
    })?;
    if is_loading_tool(&input.name) {
        return Err(format!(
            "Call `{}` directly, not through `{CALL_TOOL}`.",
            input.name
        ));
    }
    let Some(tool) = registry.get(&input.name) else {
        return Err(format!(
            "Unknown tool '{}'. Load deferred tools with `{SEARCH_TOOLS}` to see their names.",
            input.name
        ));
    };
    let arguments = match input.arguments {
        Value::Null => json!({}),
        // Some models send the arguments as a JSON string.
        Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
        arguments => arguments,
    };
    let schema = tool.spec().parameters_schema;
    let Some(object) = arguments.as_object() else {
        return Err(format!(
            "The `arguments` of {CALL_TOOL} must be a JSON object. The parameters of '{}' \
             (JSON Schema): {schema}",
            input.name
        ));
    };
    let missing: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| !object.contains_key(*name))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "Missing required parameter(s) of '{}': {}. Its parameters (JSON Schema): {schema}",
            input.name,
            missing.join(", ")
        ));
    }
    Ok(ToolRequest {
        id: request.id.clone(),
        name: input.name,
        input: arguments,
        start_offset: request.start_offset,
        end_offset: request.end_offset,
    })
}

/// [`SEARCH_TOOLS`] in the registry: its spec, and its output for restoring
/// sessions. The loop answers the calls.
struct SearchToolsTool {
    capabilities: Vec<Cow<'static, str>>,
}

#[async_trait::async_trait]
impl Tool for SearchToolsTool {
    type Input = SearchToolsInput;
    type Output = ToolSearchOutput;

    fn spec(&self) -> ToolSpec {
        let mut capabilities = self.capabilities.clone();
        capabilities.push(Cow::Borrowed(READ_ONLY));
        // Loaded definitions are of no use cut short.
        capabilities.push(Cow::Borrowed(FULL_OUTPUT));
        ToolSpec {
            name: Cow::Borrowed(SEARCH_TOOLS),
            description: Cow::Borrowed(
                "Load the definitions of deferred tools (named in the system prompt) so they can \
                 be called. `query`: `select:<name>,<name>` loads exactly these tools; otherwise \
                 keywords matched against tool names, descriptions and parameters (`+word` \
                 requires the word in the name). Load several tools in one call when you need \
                 them.",
            ),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "`select:<name>,<name>`, or keywords"
                    },
                    "max_results": {
                        "type": "integer",
                        "description": "How many tools a keyword search loads at most (default 5)"
                    }
                },
                "required": ["query"]
            }),
            annotations: None,
            capabilities,
            multiline_params: &[],
            hidden: false,
            title_template: Some("Loading tools: {query}"),
        }
    }

    async fn execute<'a>(
        &self,
        _context: &mut ToolContext<'a>,
        _input: &mut Self::Input,
    ) -> Result<Self::Output> {
        Err(anyhow!("{SEARCH_TOOLS} is answered by the agent loop"))
    }
}

/// [`CALL_TOOL`] in the registry; the loop unwraps the calls.
struct CallToolTool {
    capabilities: Vec<Cow<'static, str>>,
}

#[async_trait::async_trait]
impl Tool for CallToolTool {
    type Input = CallToolInput;
    type Output = RuntimeToolOutput;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Cow::Borrowed(CALL_TOOL),
            description: Cow::Borrowed(
                "Call a deferred tool. `name` is the tool's name, `arguments` its parameters as \
                 a JSON object, as its definition (loaded with search_tools) describes them.",
            ),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The deferred tool to call"},
                    "arguments": {"type": "object", "description": "The tool's parameters"}
                },
                "required": ["name", "arguments"]
            }),
            annotations: None,
            capabilities: self.capabilities.clone(),
            multiline_params: &[],
            hidden: false,
            title_template: Some("Calling {name}"),
        }
    }

    async fn execute<'a>(
        &self,
        _context: &mut ToolContext<'a>,
        _input: &mut Self::Input,
    ) -> Result<Self::Output> {
        Err(anyhow!("{CALL_TOOL} is answered by the agent loop"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(name: &str, description: &str, defer_loading: bool) -> AnnotatedToolDefinition {
        AnnotatedToolDefinition {
            name: name.to_string(),
            description: description.to_string(),
            parameters: json!({
                "type": "object",
                "properties": {"issue": {"type": "string", "description": "Issue key"}},
                "required": ["issue"]
            }),
            annotations: None,
            defer_loading,
        }
    }

    fn deferred() -> Vec<AnnotatedToolDefinition> {
        vec![
            definition("mcp__jira__search", "Search Jira issues", true),
            definition("mcp__jira__get_issue", "Read one Jira issue", true),
            definition("mcp__slack__send", "Send a Slack message", true),
        ]
    }

    #[test]
    fn decision() {
        let small = vec![definition("mcp__a__b", "x", true)];
        let large = vec![definition("mcp__a__b", &"x".repeat(20_000), true)];
        assert_eq!(ToolLoading::decide(&small, false, true), ToolLoading::Eager);
        assert_eq!(ToolLoading::decide(&large, true, true), ToolLoading::Native);
        assert_eq!(
            ToolLoading::decide(&large, false, true),
            ToolLoading::Fallback
        );
        assert_eq!(
            ToolLoading::decide(&large, false, false),
            ToolLoading::Eager
        );
    }

    #[test]
    fn loaded_definitions_are_never_moved_out_of_the_conversation() {
        let mut registry = ToolRegistry::new();
        register(&mut registry, &[]);
        assert!(registry.tool_has_capability(SEARCH_TOOLS, FULL_OUTPUT));
    }

    #[test]
    fn select_loads_exactly_the_named_tools() {
        let tools = deferred();
        let found = find(
            "select:mcp__slack__send, mcp__jira__search, nope",
            &tools,
            5,
        );
        let names: Vec<&str> = found.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["mcp__slack__send", "mcp__jira__search"]);
    }

    #[test]
    fn select_loads_a_tool_named_twice_once() {
        let tools = deferred();
        let found = find(
            "select:mcp__jira__search,mcp__slack__send,mcp__jira__search",
            &tools,
            5,
        );
        let names: Vec<&str> = found.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["mcp__jira__search", "mcp__slack__send"]);
    }

    #[test]
    fn keywords_rank_name_matches_first_and_honour_required_words() {
        let tools = deferred();
        let names = |query: &str| -> Vec<String> {
            find(query, &tools, 5)
                .iter()
                .map(|t| t.name.clone())
                .collect()
        };
        // The name counts most, then description and parameters (all three
        // tools take an `issue`).
        assert_eq!(
            names("issue"),
            [
                "mcp__jira__get_issue",
                "mcp__jira__search",
                "mcp__slack__send"
            ]
        );
        assert_eq!(
            names("+jira issue"),
            ["mcp__jira__get_issue", "mcp__jira__search"]
        );
        assert_eq!(names("+slack message"), ["mcp__slack__send"]);
        assert!(names("calendar").is_empty());
    }

    #[test]
    fn native_answers_carry_the_schema_and_how_to_call() {
        let tools = deferred();
        let input = SearchToolsInput {
            query: "select:mcp__jira__search".into(),
            max_results: None,
        };
        let output = search(&input, &tools, true, |_| unreachable!());
        assert_eq!(output.loaded, ["mcp__jira__search"]);
        assert!(output.text.contains("## mcp__jira__search"));
        assert!(output.text.contains("\"required\":[\"issue\"]"));
        assert!(output.text.contains(CALL_TOOL));
    }

    #[test]
    fn text_dialect_answers_use_the_dialects_docs() {
        let tools = deferred();
        let input = SearchToolsInput {
            query: "slack".into(),
            max_results: None,
        };
        let output = search(&input, &tools, false, |found| {
            Some(format!("<docs for {}>", found[0].name))
        });
        assert!(output.text.starts_with("<docs for mcp__slack__send>"));
        assert!(!output.text.contains(CALL_TOOL));
    }

    #[test]
    fn no_match_lists_the_deferred_tools() {
        let output = search(
            &SearchToolsInput {
                query: "calendar".into(),
                max_results: None,
            },
            &deferred(),
            true,
            |_| None,
        );
        assert!(output.loaded.is_empty());
        assert!(output.text.contains("mcp__slack__send"));
    }

    #[test]
    fn catalog_names_the_tools_and_how_to_call_them() {
        let native = catalog_section(&deferred(), true);
        assert!(native.contains("- mcp__jira__search\n") && native.contains(CALL_TOOL));
        let text = catalog_section(&deferred(), false);
        assert!(!text.contains(CALL_TOOL));
    }
}
