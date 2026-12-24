// Parsing helpers for tool inputs (paths with ranges, search/replace blocks)
pub mod parse;

// Tool use filtering system
pub mod tool_use_filter;

// Tools configuration (tools.json)
pub mod config;

// MCP client mode: mcp-servers.json + registration of MCP server tools
pub mod mcp;

// Interactive OAuth login for HTTP MCP servers (loopback callback authorizer)
pub mod mcp_auth;

// Which MCP servers a session has on, and what a project's next session gets
pub mod mcp_selection;

// Each MCP server's connection, health and login state
mod mcp_server_state;

// The same for the built-in tool groups (browser, web, terminal, …)
pub mod builtin_selection;

// Persistent per-project trust for project-local `.mcp.json` files
pub mod mcp_trust;

// New trait-based tools implementation
pub mod core;
pub mod impls;

// ToolRegistryProvider that rebuilds the registry from the current config
pub mod registry_provider;

// Application services handed to tools through ToolContext::extensions
pub mod services;

// Per-session cancel flags for blocking execute_command invocations
pub mod terminal_interrupts;

// code-assistant's tool selection vocabulary (ToolScope, scope:* tags)
pub mod output_spill;
pub mod scope;
pub mod seen_files;

#[cfg(test)]
mod tests;

pub use parse::parse_search_replace_blocks;
pub use registry_provider::ConfigToolRegistry;
pub use services::{ToolServices, ToolServicesAccess};
pub use terminal_interrupts::TerminalInterrupts;

// The loop-side tool vocabulary lives in the agent core.
pub use agent_core::ToolRequest;

use crate::tools::core::{ToolRegistry, ToolsConfig};
use std::sync::Arc;

/// Build a registry with code-assistant's default tools, loading the tools
/// configuration (`tools.json`) from disk. Intended for the wiring layer:
/// create one per process entry point and share the `Arc`.
pub fn default_registry() -> Arc<ToolRegistry> {
    default_registry_for(false)
}

/// [`default_registry`], plus the [interactive tools](register_interactive_tools)
/// when `interactive` is set.
pub fn default_registry_for(interactive: bool) -> Arc<ToolRegistry> {
    let config = ToolsConfig::load().unwrap_or_default();
    let mut registry = ToolRegistry::new();
    register_default_tools(&mut registry, &config);
    register_frontend_tools(
        &mut registry,
        FrontendTools {
            interactive,
            ..FrontendTools::default()
        },
    );
    Arc::new(registry)
}

/// What the frontend running the agents can do, as far as the offered tools
/// depend on it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrontendTools {
    /// Renders questions for a human at the screen (GPUI): the
    /// [interactive tools](register_interactive_tools) are offered.
    pub interactive: bool,
    /// Turns start only on the client's prompt (ACP): `spawn_agent` is
    /// offered without `background`, whose result would have to start a turn
    /// (see [`withhold_background_sub_agents`]).
    pub prompt_driven: bool,
}

/// Adjust the [default tools](register_default_tools) to `frontend`.
pub fn register_frontend_tools(registry: &mut ToolRegistry, frontend: FrontendTools) {
    if frontend.interactive {
        register_interactive_tools(registry);
    }
    if frontend.prompt_driven {
        withhold_background_sub_agents(registry);
    }
}

/// Offer `spawn_agent` without its `background` parameter, in the same place
/// and tool group.
pub fn withhold_background_sub_agents(registry: &mut ToolRegistry) {
    if registry.get("spawn_agent").is_some() {
        registry.register(Box::new(impls::ForegroundSpawnAgentTool));
        registry.add_capability(
            "spawn_agent",
            builtin_selection::group_capability("sub_agents"),
        );
    }
}

/// [`default_registry`] plus the tools of the configured MCP servers: the
/// global `mcp-servers.json` set, and — when `local_mcp_dir` is set — the
/// project-local `.mcp.json` in that directory. Connections are drawn from
/// `pool` so servers shared with other registries stay connected rather than
/// being relaunched. Connecting is asynchronous (child processes, initialize
/// handshake), hence the async variant; wiring layers without a config or
/// without enabled servers pay nothing.
pub async fn default_registry_with_mcp(
    local_mcp_dir: Option<&std::path::Path>,
    pool: &dyn mcp_client::ConnectionProvider,
    interactive: bool,
) -> Arc<ToolRegistry> {
    let frontend = FrontendTools {
        interactive,
        ..FrontendTools::default()
    };
    registry_with_mcp_statuses(local_mcp_dir, pool, frontend)
        .await
        .0
}

/// [`default_registry_with_mcp`], also returning how each MCP server fared.
pub async fn registry_with_mcp_statuses(
    local_mcp_dir: Option<&std::path::Path>,
    pool: &dyn mcp_client::ConnectionProvider,
    frontend: FrontendTools,
) -> (Arc<ToolRegistry>, Vec<mcp::McpServerStatus>) {
    let config = ToolsConfig::load().unwrap_or_default();
    let mut registry = ToolRegistry::new();
    register_default_tools(&mut registry, &config);
    register_frontend_tools(&mut registry, frontend);
    let statuses = mcp::register_configured_mcp_tools_in(&mut registry, local_mcp_dir, pool).await;
    (Arc::new(registry), statuses)
}

/// Registry with code-assistant's default tools and an empty tools
/// configuration — a deterministic fixture for tests (no `tools.json`
/// influence, so e.g. `perplexity_ask` is never registered).
#[cfg(any(test, feature = "test-utils"))]
pub fn test_registry() -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    register_default_tools(&mut registry, &ToolsConfig::default());
    Arc::new(registry)
}

/// Register the tools that need a frontend able to render them for a human
/// at the screen (`ask_question`, `suggest_command`, which needs the user's
/// terminal panel). Only the GPUI wiring offers them; other frontends would
/// leave the agent waiting on a prompt nobody sees.
pub fn register_interactive_tools(registry: &mut ToolRegistry) {
    registry.register(Box::new(impls::AskQuestionTool));
    registry.register(Box::new(impls::SuggestCommandTool));
}

/// Register all of code-assistant's tools in the given registry, by topic.
/// Tools that depend on external services are skipped when their
/// configuration is missing.
pub fn register_default_tools(registry: &mut ToolRegistry, config: &ToolsConfig) {
    use impls::{
        CancelWakeupTool, DeleteFilesTool, EditTool, ExecuteCommandTool, GetSessionContentTool,
        GlobFilesTool, ListFilesTool, ListProjectsTool, ListSkillsTool, MonitorTool,
        NameSessionTool, PerplexityAskTool, ReadFilesTool, ReadSkillTool, ReplaceInFileTool,
        ScheduleWakeupTool, SearchFilesTool, SearchSessionsTool, SpawnAgentTool, StopMonitorTool,
        UpdatePlanTool, ViewDocumentsTool, ViewImagesTool, WebFetchTool, WebSearchTool,
        WriteFileTool, WriteStdinTool,
    };

    // The order reaches the model: tools that belong together stay together,
    // and it must stay the same from one registry to the next.

    // Finding and reading
    registry.register(Box::new(ListProjectsTool));
    registry.register(Box::new(ListFilesTool));
    registry.register(Box::new(GlobFilesTool));
    registry.register(Box::new(SearchFilesTool));
    registry.register(Box::new(ReadFilesTool));
    registry.register(Box::new(ViewDocumentsTool));
    registry.register(Box::new(ViewImagesTool));

    // Changing files
    registry.register(Box::new(EditTool));
    registry.register(Box::new(ReplaceInFileTool));
    registry.register(Box::new(WriteFileTool));
    registry.register(Box::new(DeleteFilesTool));

    // Running commands
    registry.register(Box::new(ExecuteCommandTool));
    registry.register(Box::new(WriteStdinTool));
    registry.register(Box::new(MonitorTool));
    registry.register(Box::new(StopMonitorTool));

    // The web
    registry.register(Box::new(WebSearchTool));
    registry.register(Box::new(WebFetchTool));
    if let Some(perplexity) = PerplexityAskTool::from_config(config) {
        registry.register(Box::new(perplexity));
    } else {
        tracing::debug!("Tool 'perplexity_ask' is not available (missing configuration)");
    }
    impls::browser::register(registry);

    // The agent's own work
    registry.register(Box::new(UpdatePlanTool));
    registry.register(Box::new(SpawnAgentTool));
    registry.register(Box::new(ScheduleWakeupTool));
    registry.register(Box::new(CancelWakeupTool));
    registry.register(Box::new(NameSessionTool));

    // Earlier sessions
    registry.register(Box::new(SearchSessionsTool));
    registry.register(Box::new(GetSessionContentTool));

    // Skills
    registry.register(Box::new(ListSkillsTool));
    registry.register(Box::new(ReadSkillTool));

    // Loading deferred tools (MCP tools), offered only where the provider
    // cannot load them itself (see `agent_core::tool_loading`)
    agent_core::tool_loading::register(registry, crate::tools::mcp::MCP_TOOL_SCOPES);

    builtin_selection::tag_groups(registry);
}
