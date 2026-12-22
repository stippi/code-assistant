//! code-assistant's agent: a thin wrapper that assembles
//! [`agent_core::AgentRuntime`] with the application's plugins, dialects,
//! services, and persistence, and keeps the session-level concerns (loading
//! session state, project registration, scope switching) that are not part
//! of the generic loop.

use crate::agent::persistence::{AgentStatePersistence, SessionStateAdapter};
use crate::config::ProjectManager;
use crate::persistence::SessionModelConfig;
use crate::plugins::AgentAppState;
use crate::session::SessionConfig;
use crate::tools::core::ToolScope;
use crate::ui::{AgentUiAdapter, UserInterface};
use agent_core::{AgentRuntime, AgentRuntimeComponents};
use anyhow::Result;
use command_executor::CommandExecutor;
use llm::{LLMProvider, Message};
use std::sync::{Arc, Mutex};
use tools_core::permissions::{PermissionMediator, ToolPermissions};
use tracing::debug;

/// Runtime components required to construct an `Agent`.
pub struct AgentComponents {
    pub llm_provider: Box<dyn LLMProvider>,
    pub project_manager: Arc<dyn ProjectManager>,
    pub command_executor: Arc<dyn CommandExecutor>,
    pub ui: Arc<dyn UserInterface>,
    pub state_persistence: Box<dyn AgentStatePersistence>,
    pub permission_handler: Option<Arc<dyn PermissionMediator>>,
    /// Active permission tier plus session-scoped grants gating tool calls.
    pub permissions: ToolPermissions,

    /// The tool registry the agent selects and executes tools from.
    pub tool_registry: Arc<crate::tools::core::ToolRegistry>,

    /// Optional sub-agent runner used by the `spawn_agent` tool.
    pub sub_agent_runner: Option<Arc<dyn crate::agent::SubAgentRunner>>,

    /// Optional session-bound wakeup handle for the wakeup tools.
    pub wakeups: Option<crate::session::wakeup::SessionWakeups>,

    /// Optional session-bound monitor handle for the monitor tools and
    /// background-job exit notifications.
    pub monitors: Option<crate::session::monitor::SessionMonitors>,

    /// Optional PTY session registry, shared with the owning session
    /// instance so interactive sessions survive across agent runs.
    pub pty_sessions: Option<Arc<pty_session::PtySessionManager>>,

    /// Optional registry of cancel flags for blocking `execute_command`
    /// invocations, shared with the owning session instance so the UI can
    /// interrupt a foreground command by tool_id.
    pub terminal_interrupts: Option<Arc<crate::tools::TerminalInterrupts>>,

    /// Optional browser session registry, shared with the owning session
    /// instance so an authenticated browser survives across agent runs.
    pub browser_sessions: Option<Arc<web::BrowserSessionManager>>,

    /// Optional read-only view of the session store for the session
    /// introspection tools (`search_sessions`, `get_session_content`).
    pub session_source: Option<Arc<dyn crate::session_query::SessionSource>>,

    /// Hook set for this agent; `None` uses code-assistant's default hooks.
    /// Embedders install a factory to customize e.g. the system
    /// prompt while reusing the rest of the runtime.
    pub hooks_factory: Option<agent_core::hooks::HookRegistryFactory>,

    /// The file contents this agent has seen. The main agent's is shared
    /// with its session instance so it survives across agent runs; every
    /// sub-agent has its own.
    pub seen_files: Arc<crate::tools::seen_files::SeenFiles>,

    /// Where tool results too large for the conversation go; `None` keeps
    /// every result in the conversation.
    pub output_spill: Option<Arc<crate::tools::output_spill::OutputSpill>>,
}

impl AgentComponents {
    /// The parts every agent needs. Everything else starts empty: no
    /// permission prompts, no sub-agents and no session-bound services; set
    /// those on the result where a session provides them.
    pub fn new(
        llm_provider: Box<dyn LLMProvider>,
        project_manager: Arc<dyn ProjectManager>,
        command_executor: Arc<dyn CommandExecutor>,
        ui: Arc<dyn UserInterface>,
        state_persistence: Box<dyn AgentStatePersistence>,
        tool_registry: Arc<crate::tools::core::ToolRegistry>,
    ) -> Self {
        Self {
            llm_provider,
            project_manager,
            command_executor,
            ui,
            state_persistence,
            permission_handler: None,
            permissions: ToolPermissions::default(),
            tool_registry,
            sub_agent_runner: None,
            wakeups: None,
            monitors: None,
            pty_sessions: None,
            terminal_interrupts: None,
            browser_sessions: None,
            session_source: None,
            hooks_factory: None,
            seen_files: Arc::default(),
            output_spill: None,
        }
    }
}

pub struct Agent {
    runtime: AgentRuntime,
    project_manager: Arc<dyn ProjectManager>,
    /// Translates the loop's events into the application vocabulary and
    /// attaches the session id; kept here to update that id.
    ui_adapter: Arc<AgentUiAdapter>,
    /// Kept here so ephemeral throwaway browsers can be closed at the end of
    /// every turn (see [`Agent::run_single_iteration`]).
    browser_sessions: Option<Arc<web::BrowserSessionManager>>,
}

impl Agent {
    pub fn new(components: AgentComponents, session_config: SessionConfig) -> Self {
        let AgentComponents {
            llm_provider,
            project_manager,
            command_executor,
            ui,
            state_persistence,
            permission_handler,
            permissions,
            tool_registry,

            sub_agent_runner,
            wakeups,
            monitors,
            pty_sessions,
            terminal_interrupts,
            browser_sessions,
            session_source,
            hooks_factory,
            seen_files,
            output_spill,
        } = components;

        let app_state = AgentAppState::new(session_config.clone());
        let tool_capability = app_state.tool_scope.tag().to_string();
        // MCP servers and built-in tool groups the session deactivated → their
        // scope tags, which the runtime excludes from the offered/dispatchable
        // tool set.
        let disabled_mcp_servers =
            crate::tools::mcp_selection::session_disabled_mcp_servers(&session_config);
        let mut excluded_tool_capabilities: Vec<String> = disabled_mcp_servers
            .iter()
            .map(|server| mcp_client::server_scope_capability(server))
            .collect();
        excluded_tool_capabilities.extend(
            crate::tools::builtin_selection::session_excluded_capabilities(&session_config),
        );
        // Groups whose session service this agent lacks (a frontend that
        // cannot start a turn on its own wires no wakeups or monitors): their
        // tools could only fail, so they are not offered either.
        for (group, present) in [
            ("wakeups", wakeups.is_some()),
            ("monitors", monitors.is_some()),
        ] {
            let capability = crate::tools::builtin_selection::group_capability(group);
            if !present && !excluded_tool_capabilities.contains(&capability) {
                excluded_tool_capabilities.push(capability);
            }
        }

        let ui_adapter = Arc::new(AgentUiAdapter::new(ui.clone()));
        // Cloned out before the handle moves into the services provider, so the
        // turn-end cleanup can reach the ephemeral browsers.
        let browser_sessions_for_cleanup = browser_sessions.clone();
        let services_provider = Arc::new(crate::plugins::CodeAssistantToolServices {
            project_manager: project_manager.clone(),
            ui,

            sub_agent_runner,
            wakeups,
            monitors,
            pty_sessions,
            terminal_interrupts,
            browser_sessions,
            session_source,
            mcp_resources: crate::tools::mcp::session_resource_servers(
                &tool_registry,
                &disabled_mcp_servers,
            ),
            seen_files,
            output_spill: output_spill.clone(),
            sandbox_policy: Some(session_config.sandbox_policy.clone()),
        });

        let runtime = AgentRuntime::new(AgentRuntimeComponents {
            llm_provider,
            dialect: crate::tool_dialects::dialect_for(session_config.tool_syntax),
            ui: ui_adapter.clone(),
            stream_hidden_tools: tool_registry.hidden_tools(ToolScope::Agent.tag()),
            registry: tool_registry,
            tool_capability,
            excluded_tool_capabilities,
            command_executor,
            permission_handler,
            permissions,
            services_provider,
            output_spill: output_spill
                .map(|spill| spill as Arc<dyn agent_core::hooks::ToolOutputSpill>),
            state_persistence: Box::new(SessionStateAdapter::new(state_persistence)),
            hooks: hooks_factory
                .map(|factory| factory())
                .unwrap_or_else(crate::plugins::default_hooks),
            extensions: Box::new(app_state),
        });

        Self {
            runtime,
            project_manager,
            ui_adapter,
            browser_sessions: browser_sessions_for_cleanup,
        }
    }

    pub fn set_cancellation(&mut self, cancellation: tools_core::RunCancellation) {
        self.runtime.set_cancellation(cancellation);
    }

    /// The application state riding on the loop.
    pub(crate) fn app_state(&self) -> &AgentAppState {
        AgentAppState::of_ref(self.runtime.extensions())
    }

    /// The application state riding on the loop, mutably.
    fn app_state_mut(&mut self) -> &mut AgentAppState {
        AgentAppState::of(self.runtime.extensions_mut())
    }

    /// Enable diff blocks format for file editing (uses replace_in_file tool instead of edit)
    pub fn enable_diff_blocks(&mut self) {
        self.set_tool_scope(ToolScope::AgentWithDiffBlocks);
        self.app_state_mut().session_config.use_diff_blocks = true;
        // Clear cached system message so it gets regenerated with the new scope
        self.invalidate_system_message_cache();
    }

    /// Set the shared pending message reference from SessionInstance
    pub fn set_pending_message_ref(
        &mut self,
        pending_ref: Arc<Mutex<Option<Vec<llm::ContentBlock>>>>,
    ) {
        self.runtime.set_pending_message_ref(pending_ref);
    }

    /// Set the shared queue of background notifications from SessionInstance
    pub fn set_pending_notifications_ref(
        &mut self,
        pending_ref: Arc<Mutex<Option<Vec<llm::ContentBlock>>>>,
    ) {
        self.runtime.set_pending_notifications_ref(pending_ref);
    }

    /// Update the model hint used for selecting system prompts
    pub fn set_model_hint(&mut self, model_hint: Option<String>) {
        self.runtime.set_model_hint(model_hint);
    }

    /// Set the tool scope for this agent
    pub fn set_tool_scope(&mut self, scope: ToolScope) {
        self.app_state_mut().tool_scope = scope;
        self.runtime.set_tool_capability(scope.tag().to_string());
    }

    /// Set the session model configuration
    pub fn set_session_model_config(&mut self, config: SessionModelConfig) {
        self.app_state_mut().model_config = Some(config);
    }

    /// Set the session identity (id and name) for this agent
    pub fn set_session_identity(&mut self, session_id: String, session_name: String) {
        self.ui_adapter.set_session_id(Some(session_id.clone()));
        self.runtime.set_session_id(Some(session_id));
        self.app_state_mut().session_name = session_name;
    }

    /// The messages on the active path, in order.
    /// Why the last answer of the last run ended (see
    /// `AgentRuntime::last_stop_reason`).
    pub fn last_stop_reason(&self) -> Option<&llm::StopReason> {
        self.runtime.last_stop_reason()
    }

    pub fn message_history(&self) -> Vec<Message> {
        self.runtime.message_history()
    }

    /// Disable naming reminders (used for tests)
    #[cfg(test)]
    pub fn disable_naming_reminders(&mut self) {
        self.app_state_mut().naming_reminders_enabled = false;
    }

    /// Set session name (used for tests)
    #[cfg(test)]
    pub(crate) fn set_session_name(&mut self, name: String) {
        self.app_state_mut().session_name = name;
    }

    /// Adds a message to the history and saves the state.
    pub fn append_message(&mut self, message: Message) -> Result<()> {
        self.runtime.append_message(message)
    }

    /// Ask the model for a handoff text without changing the history (see
    /// [`AgentRuntime::generate_handoff`]).
    pub async fn generate_handoff(&mut self, prompt: Option<&str>) -> Result<String> {
        self.runtime.generate_handoff(prompt).await
    }

    /// Take over the conversation as stored, after it changed outside the
    /// loop (a `/handoff` message taken back).
    pub fn restore_conversation(
        &mut self,
        message_nodes: std::collections::BTreeMap<
            crate::persistence::NodeId,
            crate::persistence::MessageNode,
        >,
        active_path: crate::persistence::ConversationPath,
        next_node_id: crate::persistence::NodeId,
    ) {
        self.runtime
            .restore_conversation(message_nodes, active_path, next_node_id, Vec::new());
    }

    /// Open a fresh context whose first user message is `prompt` followed by
    /// `attachments`.
    pub fn append_new_context(
        &mut self,
        prompt: String,
        attachments: Vec<llm::ContentBlock>,
    ) -> Result<()> {
        self.runtime.append_new_context(prompt, attachments)
    }

    /// Run a single iteration of the agent loop without waiting for user input.
    /// One call drives the full turn (LLM + tool executions) until the agent
    /// needs user input again.
    pub async fn run_single_iteration(&mut self) -> Result<()> {
        let result = self.runtime.run_single_iteration().await;
        // The turn just finished (or errored): drop any ephemeral throwaway
        // browser so a forgotten `browser_navigate` on the default profile
        // can't leak a Chrome process or spam CDP errors between turns.
        // Persistent named profiles (e.g. "elster") survive on purpose, so
        // multi-turn browsing uses a named profile.
        if let Some(browsers) = &self.browser_sessions {
            browsers.close_ephemeral().await;
        }
        result
    }

    /// Load state from session state
    pub async fn load_from_session_state(
        &mut self,
        session_state: crate::session::SessionState,
    ) -> Result<()> {
        // Restore all state components
        self.ui_adapter
            .set_session_id(Some(session_state.session_id.clone()));
        self.runtime.set_session_id(Some(session_state.session_id));

        debug!(
            "loading {} messages from session (tree nodes: {})",
            session_state.messages.len(),
            session_state.message_nodes.len()
        );
        self.runtime.restore_conversation(
            session_state.message_nodes,
            session_state.active_path,
            session_state.next_node_id,
            session_state.messages,
        );
        self.runtime
            .set_tool_executions(session_state.tool_executions);
        self.runtime
            .set_withheld_tools(session_state.withheld_tools);
        self.runtime
            .set_blocked_tool_results(session_state.blocked_tool_results);

        {
            let state = self.app_state_mut();
            state.plan = session_state.plan.clone();
            state.active_skills = session_state.active_skills.clone();
            state.session_config = session_state.config;
        }
        let session_config = self.app_state().session_config.clone();
        self.runtime.set_dialect(crate::tool_dialects::dialect_for(
            session_config.tool_syntax,
        ));
        if session_config.use_diff_blocks {
            self.enable_diff_blocks();
        } else {
            self.app_state_mut().session_config.use_diff_blocks = false;
            self.set_tool_scope(ToolScope::Agent);
            self.invalidate_system_message_cache();
        }
        {
            let state = self.app_state_mut();
            state.session_name = session_state.name;
            state.name_set_by_user = session_state.name_set_by_user;
            state.model_config = session_state.model_config;
            state.context_limit_override = None;
        }
        if let Some(model_config) = self.app_state().model_config.clone() {
            // The model's key (provider/id), also for sessions that refer to
            // it by name. Used for system prompt selection by model ID.
            let model_hint = llm::provider_config::ConfigurationSystem::load()
                .ok()
                .and_then(|config| config.resolve_key(&model_config.model_name))
                .or_else(|| Some(model_config.model_name.clone()));
            self.set_model_hint(model_hint);
        }

        // Restore next_request_id from session, or calculate from existing messages for backward compatibility
        let next_request_id = session_state.next_request_id.unwrap_or_else(|| {
            self.runtime
                .message_history()
                .iter()
                .filter(|msg| matches!(msg.role, llm::MessageRole::Assistant))
                .count() as u64
                + 1
        });
        self.runtime.set_next_request_id(next_request_id);

        // Refresh project information from project manager (regenerates file trees and available_projects)
        self.init_projects()?;

        Ok(())
    }

    /// The restored plan state, for the caller to announce to the UI after a
    /// session load.
    pub fn plan(&self) -> &crate::types::PlanState {
        &self.app_state().plan
    }

    pub fn init_project_context(&mut self) -> Result<()> {
        {
            let state = self.app_state_mut();
            // Initialize empty structures for multi-project support
            state.file_trees = std::collections::HashMap::new();
            state.available_projects = Vec::new();

            // Reset the initial project
            state.session_config.initial_project = String::new();
        }

        self.init_projects()
    }

    fn init_projects(&mut self) -> Result<()> {
        // Use effective_project_path: worktree path takes priority over init_path
        if let Some(path) = self
            .app_state()
            .session_config
            .effective_project_path()
            .cloned()
        {
            // Add as temporary project and get its name
            let project_name = self.project_manager.add_temporary_project(path)?;

            // Only set initial_project if not already set (first init).
            // When switching worktrees the project registration changes but
            // the sidebar grouping (initial_project) must stay stable.
            if self.app_state().session_config.initial_project.is_empty() {
                self.app_state_mut().session_config.initial_project = project_name.clone();
            }

            // Create initial file tree for this project
            let mut explorer = self
                .project_manager
                .get_explorer_for_project(&project_name)?;
            let tree = explorer.create_initial_tree(2)?; // Limited depth for initial tree

            // Store file tree as string for system prompt
            self.app_state_mut()
                .file_trees
                .insert(project_name, tree.to_string());
        }

        // Load all available projects, in an order that does not change
        // between runs (the list is part of the system prompt)
        let all_projects = self.project_manager.get_projects()?;
        let mut project_names: Vec<&String> = all_projects.keys().collect();
        project_names.sort();
        for project_name in project_names {
            if !self.app_state().available_projects.contains(project_name) {
                self.app_state_mut()
                    .available_projects
                    .push(project_name.clone());
            }
        }

        Ok(())
    }

    /// Start a new agent task
    #[cfg(test)]
    pub async fn start_with_task(&mut self, task: String) -> Result<()> {
        debug!("Starting agent with task: {}", task);

        self.init_project_context()?;

        self.runtime.restore_conversation(
            std::collections::BTreeMap::new(),
            Vec::new(),
            1,
            Vec::new(),
        );
        use agent_core::AgentUi;
        self.ui_adapter
            .send_event(agent_core::AgentUiEvent::UserInputAppended {
                content: task.clone(),
                node_id: None, // Initial task message
            })
            .await?;

        // Create the initial user message
        self.append_message(Message::new_user(task.clone()))?;

        self.run_single_iteration().await
    }

    /// Invalidate the cached system message to force regeneration
    pub fn invalidate_system_message_cache(&mut self) {
        self.runtime.invalidate_system_message_cache();
    }

    /// Runs the iteration hooks over the rendered messages right before they
    /// are sent to the LLM (e.g. to inject system reminders).
    #[cfg(test)]
    pub(crate) fn shape_request_messages(&mut self, messages: Vec<Message>) -> Vec<Message> {
        self.runtime.shape_request_messages(messages)
    }

    /// Prepare messages for LLM request, dynamically rendering tool outputs.
    #[cfg(test)]
    pub fn render_tool_results_in_messages(&self) -> Vec<Message> {
        self.runtime.render_tool_results_in_messages()
    }

    #[cfg(test)]
    pub fn set_test_session_metadata(
        &mut self,
        session_id: String,
        model_config: SessionModelConfig,
    ) {
        self.ui_adapter.set_session_id(Some(session_id.clone()));
        self.runtime.set_session_id(Some(session_id));
        self.app_state_mut().model_config = Some(model_config);
    }

    #[cfg(test)]
    pub fn set_test_context_limit(&mut self, limit: u32) {
        self.app_state_mut().context_limit_override = Some(limit);
    }

    /// Images per request, 0 for no limit; tests leave the configuration
    /// alone with it.
    #[cfg(test)]
    pub fn set_test_image_limit(&mut self, limit: usize) {
        self.app_state_mut().image_limit_override = Some(limit);
    }

    #[cfg(test)]
    pub fn message_history_for_tests(&self) -> Vec<Message> {
        self.runtime.message_history()
    }

    /// Static helper to update tool call in text (kept for tests; the live
    /// path runs inside the runtime).
    #[cfg(test)]
    pub fn update_tool_call_in_text_static(
        text: &str,
        updated_request: &crate::tools::ToolRequest,
        dialect: &dyn agent_core::ToolDialect,
        registry: &crate::tools::core::ToolRegistry,
    ) -> Result<String> {
        AgentRuntime::update_tool_call_in_text_static(text, updated_request, dialect, registry)
    }
}
