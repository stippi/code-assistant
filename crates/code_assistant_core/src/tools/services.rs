//! Code-assistant's application services, handed to tools through
//! [`ToolContext::extensions`].
//!
//! The core [`ToolContext`] stays application-agnostic; everything
//! code-assistant-specific that tools need (project manager, UI, plan state,
//! sub-agent runner) lives here. Tools access it through the
//! [`ToolServicesAccess`] accessors, which perform the single downcast.

use crate::agent::SubAgentRunner;
use crate::config::ProjectManager;
use crate::session::monitor::SessionMonitors;
use crate::session::wakeup::SessionWakeups;
use crate::tools::core::ToolContext;
use crate::tools::seen_files::SeenFiles;
use crate::tools::terminal_interrupts::TerminalInterrupts;
use crate::types::PlanState;
use crate::ui::UserInterface;
use pty_session::PtySessionManager;
use std::sync::Arc;

/// The services code-assistant provides to its tools.
///
/// Handles are owned (`Arc`) because the struct travels type-erased through
/// `ToolContext::extensions`, which requires a `'static` type.
pub struct ToolServices {
    /// Project manager for accessing files
    pub project_manager: Arc<dyn ProjectManager>,
    /// Plan state for plan-related tools. The agent moves its plan state in
    /// for the duration of a tool invocation and takes it back afterwards.
    pub plan: Option<PlanState>,
    /// Optional UI instance for streaming output and resource events
    pub ui: Option<Arc<dyn UserInterface>>,
    /// Optional sub-agent runner used by the `spawn_agent` tool
    pub sub_agent_runner: Option<Arc<dyn SubAgentRunner>>,
    /// Optional session-bound wakeup handle for the `schedule_wakeup` /
    /// `cancel_wakeup` tools
    pub wakeups: Option<SessionWakeups>,
    /// Optional session-bound monitor handle for the `monitor` /
    /// `stop_monitor` tools; also tells the session when a background job
    /// of `execute_command` exits
    pub monitors: Option<SessionMonitors>,
    /// Optional registry of live PTY sessions for `execute_command`'s
    /// session mode and the `write_stdin` tool. Lives on the session
    /// instance so sessions survive across agent runs.
    pub pty_sessions: Option<Arc<PtySessionManager>>,
    /// Optional registry of cancel flags for in-flight blocking
    /// `execute_command` invocations, so the UI can interrupt a foreground
    /// command by tool_id. Lives on the session instance.
    pub terminal_interrupts: Option<Arc<TerminalInterrupts>>,
    /// Optional registry of live browser sessions for the `browser_*` tools.
    /// Lives on the session instance so an authenticated browser survives
    /// across agent runs.
    pub browser_sessions: Option<Arc<web::BrowserSessionManager>>,
    /// Optional read-only view of the session store, for the session
    /// introspection tools (`search_sessions`, `get_session_content`). Wired
    /// from the owning `SessionManager`'s persistence; when absent the tools
    /// fall back to the default on-disk store.
    pub session_source: Option<Arc<dyn crate::session_query::SessionSource>>,
    /// The MCP servers whose resources the file tools reach through the
    /// `:mcp:<server>` scope: the agent's registry's servers, minus those the
    /// session switched off. `None` where MCP resources are not offered.
    pub mcp_resources: Option<Arc<mcp_client::McpResourceServers>>,
    /// The file contents this agent has seen; changes to files that changed
    /// since go through [`SeenFiles::change`] and fail.
    pub seen_files: Arc<SeenFiles>,
    /// Where the agent writes tool results too large for the conversation;
    /// the file tools read this session's files there without asking.
    pub output_spill: Option<Arc<crate::tools::output_spill::OutputSpill>>,
    /// The session's sandbox for the commands the agent runs (not for MCP
    /// servers, which are never sandboxed). Under Full Access nothing is
    /// sandboxed, so nothing asks to leave it: commands ignore
    /// `ask_user_approval` and the file tools reach outside the project
    /// without asking. `None` where the embedder sets none; the tools then
    /// ask as with a sandbox.
    pub sandbox_policy: Option<sandbox::SandboxPolicy>,
}

impl ToolServices {
    pub fn new(project_manager: Arc<dyn ProjectManager>) -> Self {
        Self {
            project_manager,
            plan: None,
            ui: None,
            sub_agent_runner: None,
            wakeups: None,
            monitors: None,
            pty_sessions: None,
            terminal_interrupts: None,
            browser_sessions: None,
            session_source: None,
            mcp_resources: None,
            seen_files: Arc::default(),
            output_spill: None,
            sandbox_policy: None,
        }
    }

    /// Whether the session runs without a sandbox (Full Access): then no
    /// tool asks to go beyond one.
    pub fn unsandboxed(&self) -> bool {
        self.sandbox_policy
            .as_ref()
            .is_some_and(|policy| !policy.requires_restrictions())
    }
}

/// Accessors for [`ToolServices`] on the application-agnostic [`ToolContext`].
pub trait ToolServicesAccess {
    /// The services bundle. Panics when the context was built without one —
    /// all code-assistant call sites provide it.
    fn services(&self) -> &ToolServices;
    fn services_mut(&mut self) -> &mut ToolServices;

    fn project_manager(&self) -> &dyn ProjectManager;
    fn ui(&self) -> Option<&dyn UserInterface>;
    fn sub_agent_runner(&self) -> Option<&dyn SubAgentRunner>;
    fn pty_sessions(&self) -> Option<&PtySessionManager>;
    fn browser_sessions(&self) -> Option<&web::BrowserSessionManager>;
    fn mcp_resources(&self) -> Option<&mcp_client::McpResourceServers>;
    fn seen_files(&self) -> Arc<SeenFiles>;
}

impl ToolServicesAccess for ToolContext<'_> {
    fn services(&self) -> &ToolServices {
        self.extension::<ToolServices>()
            .expect("ToolContext is missing code-assistant's ToolServices")
    }

    fn services_mut(&mut self) -> &mut ToolServices {
        self.extension_mut::<ToolServices>()
            .expect("ToolContext is missing code-assistant's ToolServices")
    }

    fn project_manager(&self) -> &dyn ProjectManager {
        self.services().project_manager.as_ref()
    }

    fn ui(&self) -> Option<&dyn UserInterface> {
        self.extension::<ToolServices>()
            .and_then(|services| services.ui.as_deref())
    }

    fn sub_agent_runner(&self) -> Option<&dyn SubAgentRunner> {
        self.extension::<ToolServices>()
            .and_then(|services| services.sub_agent_runner.as_deref())
    }

    fn pty_sessions(&self) -> Option<&PtySessionManager> {
        self.extension::<ToolServices>()
            .and_then(|services| services.pty_sessions.as_deref())
    }

    fn browser_sessions(&self) -> Option<&web::BrowserSessionManager> {
        self.extension::<ToolServices>()
            .and_then(|services| services.browser_sessions.as_deref())
    }

    fn mcp_resources(&self) -> Option<&mcp_client::McpResourceServers> {
        self.extension::<ToolServices>()
            .and_then(|services| services.mcp_resources.as_deref())
    }

    fn seen_files(&self) -> Arc<SeenFiles> {
        self.services().seen_files.clone()
    }
}
