use anyhow::{Context as _, Result};
use llm::{ContentBlock, Message};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::agent::{Agent, AgentComponents, DefaultSubAgentRunner, SubAgentCancellationRegistry};
use crate::config::ProjectManager;
use crate::persistence::{ChatMetadata, ChatSession, FileSessionPersistence, SessionModelConfig};
use crate::session::effort::EffortChoice;
use crate::session::instance::SessionInstance;
use crate::session::sleep_inhibitor::SleepInhibitor;
use crate::session::{SessionCheckpoint, SessionConfig};
use crate::ui::ui_events::{MessageData, ToolResultData, UiEvent};
use crate::utils::file_utils;
use command_executor::{CommandExecutor, SandboxedCommandExecutor};
use llm::LLMProvider;
use llm::capabilities::Effort;
use sandbox::SandboxPolicy;
use tools_core::permissions::{
    PermissionDecision, PermissionMediator, PermissionRequest, PermissionRequestReason,
};
use tracing::{debug, error, info, warn};

/// What registry a run needs: the project it operates in, and whether that
/// project's local `.mcp.json` servers should be included (i.e. the user has
/// approved them). `Default` — no project, no local MCP, no session — is the
/// global-only registry used for the process-startup pre-warm.
#[derive(Debug, Clone, Default)]
pub struct RegistryRequest {
    pub project_dir: Option<PathBuf>,
    pub include_local_mcp: bool,
    /// The MCP servers the requesting session has switched off, `None` when
    /// no session asks (the pre-warm). The registry still connects them —
    /// it is shared — but an expired login is renewed through the browser
    /// only for a server a session has switched on.
    pub session_disabled_mcp_servers: Option<Vec<String>>,
}

impl RegistryRequest {
    /// The registry request of a session with `config`: its project, the MCP
    /// servers it switched off, and whether the project's `.mcp.json` is
    /// trusted — which may ask the user through `mediator` (see
    /// [`SessionManager::resolve_local_mcp_trust`]), so call it without the
    /// manager locked.
    pub async fn for_session(
        config: &SessionConfig,
        mediator: Option<&dyn PermissionMediator>,
    ) -> Self {
        let project_dir = config.effective_project_path().cloned();
        let disabled = crate::tools::mcp_selection::session_disabled_mcp_servers(config);
        let include_local_mcp =
            SessionManager::resolve_local_mcp_trust(project_dir.as_deref(), mediator).await;
        Self {
            project_dir,
            include_local_mcp,
            session_disabled_mcp_servers: Some(disabled),
        }
    }
}

/// Immutable configuration captured when a run reserves its session.
/// Settings changed during preparation belong to a subsequent run.
pub(crate) struct RunConfig {
    pub session: SessionConfig,
    pub model: Option<SessionModelConfig>,
    pub task: RunTask,
    /// Builds the LLM clients of sub-agents and of the auto-mode reviewer;
    /// `None` uses the configured providers.
    pub sub_agent_llm: Option<crate::session::service::LlmClientFactory>,
    /// Reads the pull request of the session's branch once the run ends;
    /// `None` (runs started on the manager directly) leaves that to the
    /// lifecycle sweep.
    pub github: Option<github::Client>,
}

/// What a run does.
#[derive(Default)]
pub(crate) enum RunTask {
    /// Answer the last user message (and messages queued meanwhile).
    #[default]
    Answer,
    /// Open a new context (`/new`, `/handoff`).
    NewContext(crate::session::new_context::NewContextRun),
    /// Write a handoff prompt for the composer without changing the
    /// history (see [`crate::session::idle_handoff`]).
    PrepareHandoff,
}

/// Provides the tool registry for the next agent run. Consulted at the
/// start of every run, so embedders can rebuild the registry from their
/// current configuration (e.g. reconnect MCP servers after a settings
/// change) and scope it to the run's project (see [`RegistryRequest`]).
/// Within one run the registry stays the one the run started with; the
/// provider must be cheap when nothing changed (return the same `Arc`).
pub type ToolRegistryProvider = Arc<
    dyn Fn(
            RegistryRequest,
        ) -> futures::future::BoxFuture<'static, Arc<crate::tools::core::ToolRegistry>>
        + Send
        + Sync,
>;

/// Status and restart of the MCP servers behind a [`ToolRegistryProvider`],
/// for the frontends' MCP menu.
#[async_trait::async_trait]
pub trait McpServerControl: Send + Sync {
    /// The connection state of every server that has been connected (or
    /// tried to), by config name.
    fn statuses(&self)
    -> std::collections::BTreeMap<String, crate::ui::ui_events::McpServerHealth>;

    /// Close `name`'s connection and connect it again, as part of the
    /// registry for `req`, which is returned: whoever holds it keeps the new
    /// connection alive. Also restarts a server that failed or never started.
    async fn restart(
        &self,
        name: &str,
        req: RegistryRequest,
    ) -> Arc<crate::tools::core::ToolRegistry>;

    /// The servers whose expired login waits for the user's go-ahead (see
    /// [`UiEvent::McpLoginsRequested`](crate::ui::ui_events::UiEvent::McpLoginsRequested)).
    fn login_requests(&self) -> Vec<String> {
        Vec::new()
    }

    /// Answer the request to log `name` in again: `ok` opens the browser.
    fn answer_login(&self, _name: &str, _ok: bool) {}

    /// Log server `name`, configured as `server`, in through the browser, as
    /// the user asked: answers a waiting request to log it in again and joins
    /// a login already running for it. Resolves once the login finished;
    /// registries built without the server's tools are rebuilt on their next
    /// run.
    async fn login(
        &self,
        name: &str,
        _server: &crate::tools::mcp::McpServerConfig,
    ) -> anyhow::Result<()> {
        anyhow::bail!("MCP server '{name}' cannot be logged in here")
    }
}

/// Result of checking whether a session may switch to another model.
#[derive(Debug, Clone)]
pub struct ModelSwitchCheck {
    pub model_name: String,
    pub allowed: bool,
    pub reason: Option<String>,
}

impl ModelSwitchCheck {
    pub fn allowed(model_name: impl Into<String>) -> Self {
        Self {
            model_name: model_name.into(),
            allowed: true,
            reason: None,
        }
    }

    pub fn blocked(model_name: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            model_name: model_name.into(),
            allowed: false,
            reason: Some(reason.into()),
        }
    }

    pub fn error_message(&self) -> String {
        self.reason.clone().unwrap_or_else(|| {
            format!(
                "Model '{}' cannot be selected for the current session.",
                self.model_name
            )
        })
    }
}

/// Result of a successful model switch.
#[derive(Debug, Clone)]
pub struct ModelSwitchOutcome {
    pub warning: Option<String>,
}

/// Yields the user's current default model, if one is configured.
pub type DefaultModelLookup = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// A transcript snapshot: messages plus tool results for one active path.
#[derive(Debug, Clone)]
pub struct TranscriptData {
    pub messages: Vec<MessageData>,
    pub tool_results: Vec<ToolResultData>,
}

/// The main SessionManager that manages multiple active sessions with on-demand agents
pub struct SessionManager {
    /// Persistence layer for saving/loading sessions
    persistence: FileSessionPersistence,

    /// Active session instances (session_id -> SessionInstance)
    /// These can have running agents
    active_sessions: HashMap<String, SessionInstance>,

    /// The currently UI-active session ID
    active_session_id: Option<String>,

    /// Template configuration applied to each new session
    session_config_template: SessionConfig,

    /// Model new sessions start with when `default_model_lookup` yields none
    /// (or is not set, e.g. because `--model` pinned the model).
    default_model_name: String,

    /// Looks up the user's current default model each time one is needed,
    /// so a changed setting applies to the next new session.
    default_model_lookup: Option<DefaultModelLookup>,

    /// CLI-level override that forces every new session into the diff-format
    /// editing tool, regardless of the model's `edit_format` preference.
    ///
    /// This corresponds to `--use-diff-format` on the command line. When
    /// false, the model's `edit_format` from the model selection is honored.
    force_diff_format: bool,

    /// Prevents system idle sleep while any agent is running.
    /// Shared with spawned agent tasks so they can signal completion.
    sleep_inhibitor: Arc<SleepInhibitor>,

    /// The tool registry shared by all sessions this manager runs.
    tool_registry: Arc<crate::tools::core::ToolRegistry>,

    /// When set, refreshes `tool_registry` at the start of every agent run
    /// (see [`ToolRegistryProvider`]); `None` keeps the construction-time
    /// registry for the manager's lifetime.
    tool_registry_provider: Option<ToolRegistryProvider>,
    /// Restarts the provider's MCP servers; `None` without one.
    mcp_server_control: Option<Arc<dyn McpServerControl>>,

    /// Builds the hook set for each agent this manager starts; `None` uses
    /// code-assistant's default hooks.
    hooks_factory: Option<agent_core::hooks::HookRegistryFactory>,

    /// Handle to the process-wide wakeup scheduler; when set, agents get the
    /// `schedule_wakeup` / `cancel_wakeup` tools bound to their session.
    wakeup_handle: Option<crate::session::wakeup::WakeupHandle>,

    /// Handle to the process' monitors; when set, agents get the `monitor`
    /// / `stop_monitor` tools bound to their session, and are told when a
    /// background job exits.
    monitor_handle: Option<crate::session::monitor::MonitorHandle>,

    /// Timers preparing a handoff for long sessions left idle; armed when a
    /// run ends.
    idle_handoff: Option<crate::session::idle_handoff::IdleHandoffTimers>,

    /// Receives the results of background sub-agents; without it, agents
    /// can only spawn sub-agents they wait for.
    sub_agent_sink: Option<Arc<dyn crate::agent::sub_agent::SubAgentSink>>,

    /// Records running turns and background sub-agents for the next start
    /// of the app; `None` records nothing.
    session_restore: Option<Arc<crate::session::restore::SessionRestore>>,

    /// If set, an unanswered permission prompt fails closed after this long
    /// (see [`SessionPermissionMediator`]). Left `None` for interactive
    /// frontends; set by embedders that run unattended lanes (channels,
    /// scheduled jobs) so a prompt nobody answers can't block a turn forever.
    ///
    /// [`SessionPermissionMediator`]: crate::session::permissions::SessionPermissionMediator
    permission_timeout: Option<std::time::Duration>,

    /// The core→UI broadcast stream all sessions publish to.
    events: crate::session::event_stream::EventStream,
}

impl SessionManager {
    /// Create a new SessionManager.
    pub fn new(
        persistence: FileSessionPersistence,
        session_config_template: SessionConfig,
        default_model_name: String,
        tool_registry: Arc<crate::tools::core::ToolRegistry>,
        events: crate::session::event_stream::EventStream,
    ) -> Self {
        // The CLI's `--use-diff-format` flag is plumbed through the template's
        // `use_diff_blocks` field. Capture it as the override and reset the
        // template so subsequent per-session resolution from the model selection
        // isn't shadowed by a stale template value.
        let force_diff_format = session_config_template.use_diff_blocks;
        let mut session_config_template = session_config_template;
        session_config_template.use_diff_blocks = false;

        Self {
            persistence,
            active_sessions: HashMap::new(),
            active_session_id: None,
            session_config_template,
            default_model_name,
            default_model_lookup: None,
            force_diff_format,
            sleep_inhibitor: Arc::new(SleepInhibitor::default()),
            tool_registry,
            tool_registry_provider: None,
            mcp_server_control: None,
            hooks_factory: None,
            wakeup_handle: None,
            monitor_handle: None,
            idle_handoff: None,
            sub_agent_sink: None,
            session_restore: None,
            permission_timeout: None,
            events,
        }
    }

    /// Install a hook factory applied to every agent this manager starts.
    /// Embedders use this to customize e.g. the system prompt provider.
    pub fn set_hooks_factory(&mut self, factory: agent_core::hooks::HookRegistryFactory) {
        self.hooks_factory = Some(factory);
    }

    /// Install the wakeup scheduler handle (see
    /// [`crate::session::wakeup::spawn_wakeup_scheduler`]). Wiring layers set
    /// this right after constructing the service; without it, agents run
    /// without the wakeup tools.
    pub fn set_wakeup_handle(&mut self, handle: crate::session::wakeup::WakeupHandle) {
        self.wakeup_handle = Some(handle);
    }

    /// Install the monitor handle (see [`crate::session::monitor`]). Wiring
    /// layers set this right after constructing the service; without it,
    /// agents run without the monitor tools and background jobs exit
    /// unannounced.
    pub fn set_monitor_handle(&mut self, handle: crate::session::monitor::MonitorHandle) {
        self.monitor_handle = Some(handle);
    }

    /// The wakeup scheduler handle, if installed.
    pub fn wakeup_handle(&self) -> Option<&crate::session::wakeup::WakeupHandle> {
        self.wakeup_handle.as_ref()
    }

    /// The monitor handle, if installed.
    pub fn monitor_handle(&self) -> Option<&crate::session::monitor::MonitorHandle> {
        self.monitor_handle.as_ref()
    }

    /// Install the record of what to restore after the app restarts (see
    /// [`crate::session::restore`]): running turns and background
    /// sub-agents are recorded there. Wakeups and monitors are recorded by
    /// their own handles, given the same record.
    pub fn set_session_restore(&mut self, restore: Arc<crate::session::restore::SessionRestore>) {
        self.session_restore = Some(restore);
    }

    /// The record of what to restore after the app restarts, if installed.
    pub fn session_restore(&self) -> Option<Arc<crate::session::restore::SessionRestore>> {
        self.session_restore.clone()
    }

    /// A turn answering the user starts in `session_id`: recorded, so the
    /// next start of the app continues it if it is cut off. Its end — of any
    /// kind — clears the record; quitting the app does not.
    pub(crate) fn note_turn_started(&self, session_id: &str) {
        if let Some(restore) = &self.session_restore {
            restore.turn_started(session_id);
        }
    }

    fn note_turn_ended(&self, session_id: &str) {
        if let Some(restore) = &self.session_restore {
            restore.turn_ended(session_id);
        }
    }

    /// The command executor a session's commands run with: `base`, inside
    /// the sandbox the session's policy asks for.
    pub(crate) fn session_command_executor(
        &self,
        session_id: &str,
        base: Box<dyn CommandExecutor>,
    ) -> Result<Box<dyn CommandExecutor>> {
        let instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        let policy = &instance.session.config.sandbox_policy;
        Ok(if policy.requires_restrictions() {
            Box::new(SandboxedCommandExecutor::new(
                base,
                policy.clone(),
                Some(instance.sandbox_context.clone()),
                Some(session_id.to_string()),
            ))
        } else {
            base
        })
    }

    /// Stop a monitor of a session without a notification. Returns whether
    /// it was still running.
    pub fn stop_monitor(&self, session_id: &str, monitor_id: u64) -> bool {
        self.monitor_handle
            .as_ref()
            .is_some_and(|handle| handle.stop(session_id, monitor_id))
    }

    /// The latest output lines of a running monitor of a session, oldest
    /// first; `None` when it is not running.
    pub fn monitor_output(
        &self,
        session_id: &str,
        monitor_id: u64,
    ) -> Option<Vec<crate::session::monitor::MonitorOutputLine>> {
        self.monitor_handle
            .as_ref()?
            .recent_output(session_id, monitor_id)
    }

    /// Install the receiver of background sub-agent results (normally the
    /// [`crate::session::SessionService`]). Wiring layers set this right
    /// after constructing the service; without it, `spawn_agent` cannot run
    /// sub-agents in the background.
    pub fn set_sub_agent_sink(&mut self, sink: Arc<dyn crate::agent::sub_agent::SubAgentSink>) {
        self.sub_agent_sink = Some(sink);
    }

    /// Install the idle handoff timers (see
    /// [`crate::session::idle_handoff::spawn_idle_handoff`]). Wiring layers
    /// set this right after constructing the service; without it, no
    /// handoff is prepared.
    pub fn set_idle_handoff(&mut self, timers: crate::session::idle_handoff::IdleHandoffTimers) {
        self.idle_handoff = Some(timers);
    }

    /// The idle handoff timers, if installed.
    pub(crate) fn idle_handoff(&self) -> Option<&crate::session::idle_handoff::IdleHandoffTimers> {
        self.idle_handoff.as_ref()
    }

    /// Remove a `/handoff` message nothing followed, because its run was
    /// stopped or failed before the new context opened; an edit it replaced
    /// becomes the active branch again. Returns whether it was removed.
    pub(crate) fn retract_unanswered_handoff(&mut self, session_id: &str) -> Result<bool> {
        let mut retracted = false;
        let session = self.persistence.update_entry(session_id, |session| {
            let Some(&last) = session.active_path.last() else {
                return Ok(());
            };
            let node = &session.message_nodes[&last];
            let has_children = session
                .message_nodes
                .values()
                .any(|child| child.parent_id == Some(last));
            if !crate::session::new_context::is_handoff_request(&node.message) || has_children {
                return Ok(());
            }
            let parent = node.parent_id;
            session.message_nodes.remove(&last);
            session.active_path.pop();
            let sibling = session
                .get_children_sorted(parent)
                .last()
                .map(|sibling| sibling.id);
            if let Some(sibling) = sibling {
                session.switch_branch(sibling)?;
            }
            retracted = true;
            Ok(())
        })?;
        self.replace_instance_session(session);
        Ok(retracted)
    }

    /// The transcript of a resident session's active path.
    pub(crate) fn transcript(&self, session_id: &str) -> Result<TranscriptData> {
        let instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        let messages = instance
            .convert_messages_to_ui_data(instance.session.config.tool_syntax)
            .context("Failed to convert messages")?;
        let tool_results = self
            .tool_results_ui_data(session_id)
            .context("Failed to convert tool results")?;
        Ok(TranscriptData {
            messages,
            tool_results,
        })
    }

    /// The session's transcript as a [`UiEvent::SetMessages`], for views to
    /// show it again after its history changed outside a run's stream.
    pub(crate) fn transcript_event(&self, session_id: &str) -> Result<UiEvent> {
        let transcript = self.transcript(session_id)?;
        Ok(UiEvent::SetMessages {
            messages: transcript.messages,
            session_id: Some(session_id.to_string()),
            tool_results: transcript.tool_results,
        })
    }

    /// Whether the session should get a prepared handoff now: idle (not
    /// errored), its current context ends with the agent's answer, the
    /// request for that answer had at least `threshold_tokens` of input, and
    /// nothing was prepared for this state yet. Marks it as prepared.
    pub(crate) fn claim_handoff_preparation(
        &mut self,
        session_id: &str,
        threshold_tokens: u64,
    ) -> Result<bool> {
        self.ensure_session_loaded(session_id)?;
        let instance = self.active_sessions.get_mut(session_id).unwrap();
        if instance.get_activity_state() != crate::session::instance::SessionActivityState::Idle {
            return Ok(false);
        }
        // Runs save through their own manager; read what they stored.
        instance.reload_from_persistence(&self.persistence)?;
        let session = &instance.session;
        let head = session.active_path.last().copied();
        if head.is_none() || head == instance.handoff_prepared_for {
            return Ok(false);
        }
        let messages = session.get_active_messages_cloned();
        // The current context starts after the last compaction or new
        // context; the size of the one before does not count.
        let context_start = messages
            .iter()
            .rposition(|message| message.is_compaction_summary)
            .map_or(0, |index| index + 1);
        let Some(answer) = messages[context_start..]
            .last()
            .filter(|message| message.role == llm::MessageRole::Assistant)
        else {
            return Ok(false);
        };
        let input_tokens = answer
            .usage
            .as_ref()
            .map(|usage| {
                u64::from(usage.input_tokens)
                    + u64::from(usage.cache_creation_input_tokens)
                    + u64::from(usage.cache_read_input_tokens)
            })
            .unwrap_or(0);
        if input_tokens < threshold_tokens {
            return Ok(false);
        }
        instance.handoff_prepared_for = head;
        Ok(true)
    }

    /// Fail unanswered permission prompts closed after `timeout`, so unattended
    /// lanes (channels, scheduled jobs) can't block a turn forever waiting on a
    /// prompt nobody answers. Unset (the default) waits indefinitely.
    pub fn set_permission_timeout(&mut self, timeout: std::time::Duration) {
        self.permission_timeout = Some(timeout);
    }

    /// The sleep inhibitor shared by this manager's agents, for other
    /// wake-lock holders (the wakeup scheduler).
    pub fn sleep_inhibitor(&self) -> Arc<SleepInhibitor> {
        self.sleep_inhibitor.clone()
    }

    /// Replace the tool registry shared by the sessions this manager runs.
    /// Wiring layers use this when the full registry is only available after
    /// asynchronous setup (e.g. connecting MCP servers) — swap before the
    /// first agent starts; already-created session instances keep the
    /// registry they were built with.
    pub fn set_tool_registry(&mut self, tool_registry: Arc<crate::tools::core::ToolRegistry>) {
        self.tool_registry = tool_registry;
    }

    /// Install a registry provider consulted at the start of every agent
    /// run (see [`ToolRegistryProvider`]). This is the seam for dynamic
    /// tool configuration: a running agent keeps the registry it started
    /// with, the next run picks up whatever the provider returns.
    pub fn set_tool_registry_provider(&mut self, provider: ToolRegistryProvider) {
        self.tool_registry_provider = Some(provider);
    }

    /// Install the MCP status/restart handle of the registry provider.
    pub fn set_mcp_server_control(&mut self, control: Arc<dyn McpServerControl>) {
        self.mcp_server_control = Some(control);
    }

    pub fn mcp_server_control(&self) -> Option<Arc<dyn McpServerControl>> {
        self.mcp_server_control.clone()
    }

    /// The tool registry the next agent run would currently use.
    pub fn tool_registry(&self) -> &Arc<crate::tools::core::ToolRegistry> {
        &self.tool_registry
    }

    /// Clone the registry loader under the lock; poll it only after releasing it.
    pub fn registry_loader(&self) -> ToolRegistryProvider {
        self.tool_registry_provider.clone().unwrap_or_else(|| {
            let registry = self.tool_registry.clone();
            Arc::new(move |_| {
                let registry = registry.clone();
                Box::pin(async move { registry })
            })
        })
    }

    pub(crate) fn reserve_agent_run(
        &mut self,
        session_id: &str,
        cancellation: tools_core::RunCancellation,
    ) -> Result<()> {
        anyhow::ensure!(
            crate::persistence::layout::sub_agent_parent(session_id).is_none(),
            "A sub-agent's transcript is read-only"
        );
        self.ensure_session_loaded(session_id)?;
        let instance = self.active_sessions.get_mut(session_id).unwrap();
        anyhow::ensure!(
            instance.get_activity_state().is_terminal(),
            "Session is already running"
        );
        let lock =
            file_utils::try_acquire_agent_lock(&self.persistence.layout().agent_lock(session_id)?)?
                .ok_or_else(|| anyhow::anyhow!("Session is running in another instance"))?;
        instance.begin_agent_run();
        instance.cancellation = cancellation;
        instance.agent_lock = Some(lock);
        instance.set_activity_state(crate::session::instance::SessionActivityState::AgentRunning);
        instance.sleep_guard = Some(self.sleep_inhibitor.agent_guard());
        self.events.publish_ui(
            session_id,
            UiEvent::UpdateSessionActivityState {
                session_id: session_id.to_string(),
                activity_state: crate::session::instance::SessionActivityState::AgentRunning,
            },
        );
        Ok(())
    }

    pub(crate) fn finish_failed_setup(
        &mut self,
        session_id: &str,
        cancellation: &tools_core::RunCancellation,
        error: String,
    ) {
        let Some(instance) = self.active_sessions.get_mut(session_id) else {
            return;
        };
        if !instance.cancellation.same_run(cancellation) || instance.agent_lock.is_none() {
            return;
        }
        instance.agent_lock = None;
        instance.sleep_guard = None;
        if let Some(restore) = &self.session_restore {
            restore.turn_ended(session_id);
        }
        let state = if cancellation.is_cancelled() {
            crate::session::instance::SessionActivityState::Idle
        } else {
            crate::session::instance::SessionActivityState::Errored { message: error }
        };
        instance.set_activity_state(state.clone());
        self.events.publish_ui(
            session_id,
            UiEvent::UpdateSessionActivityState {
                session_id: session_id.to_string(),
                activity_state: state,
            },
        );
    }

    /// Pull the registry for `req` from the provider (no-op without one) and
    /// assign it to `session_id`'s instance — and only that one. Sessions in
    /// other projects keep the registry of their own last run; MCP tool
    /// executions render independently of any registry (see
    /// [`crate::tools::mcp::deserialize_tool_execution`]), so no session
    /// depends on following a foreign run's swap. The manager-level registry
    /// follows too: it is this run's working registry and the default for
    /// instances that have not run yet.
    async fn refresh_tool_registry(&mut self, session_id: &str, req: RegistryRequest) {
        let Some(provider) = &self.tool_registry_provider else {
            return;
        };
        let fresh = provider(req).await;
        self.adopt_tool_registry(session_id, fresh);
    }

    /// Make `fresh` the registry of `session_id`'s instance and the
    /// manager's working registry (see [`Self::refresh_tool_registry`]).
    pub fn adopt_tool_registry(
        &mut self,
        session_id: &str,
        fresh: Arc<crate::tools::core::ToolRegistry>,
    ) {
        if !Arc::ptr_eq(&fresh, &self.tool_registry) {
            info!("Tool registry refreshed for the next agent run");
            self.tool_registry = fresh.clone();
        }
        // Assign even when the manager already held it: a second session in
        // the same project gets the same `Arc` from the provider's cache, but
        // its instance may still hold an older registry.
        if let Some(instance) = self.active_sessions.get_mut(session_id)
            && !Arc::ptr_eq(&instance.tool_registry, &fresh)
        {
            instance.tool_registry = fresh;
        }
    }

    /// Decide whether a run in `project_dir` may load that project's local
    /// `.mcp.json` servers. Returns `false` when there is no project or no
    /// `.mcp.json`. An untrusted (or edited) `.mcp.json` is prompted through
    /// `handler`: "always (this project)" persists the trust across sessions
    /// (keyed to the file's contents), "load once" allows just this run, and
    /// denial (or no frontend to ask) skips the local servers. Launching a
    /// project's MCP servers runs project-supplied commands, so this gate is
    /// what keeps an untrusted repository from doing that silently.
    pub async fn resolve_local_mcp_trust(
        project_dir: Option<&Path>,
        handler: Option<&dyn PermissionMediator>,
    ) -> bool {
        let Some(dir) = project_dir else {
            return false;
        };
        let Ok(content) = std::fs::read_to_string(dir.join(".mcp.json")) else {
            return false; // no project-local .mcp.json
        };
        let fingerprint = crate::tools::mcp_trust::fingerprint(&content);
        if crate::tools::mcp_trust::is_trusted(dir, &fingerprint) {
            return true;
        }
        let Some(handler) = handler else {
            warn!(
                "Project {} has an untrusted .mcp.json but this frontend cannot ask; \
                 skipping its MCP servers",
                dir.display()
            );
            return false;
        };
        let server_names = crate::tools::mcp::parse_local_mcp_json(&content)
            .map(|cfg| cfg.servers.into_keys().collect::<Vec<_>>())
            .unwrap_or_default();
        let decision = handler
            .request_permission(PermissionRequest {
                tool_id: None,
                tool_name: ".mcp.json",
                reason: PermissionRequestReason::TrustLocalMcp {
                    project_dir: dir,
                    server_names,
                },
            })
            .await;
        match decision {
            Ok(PermissionDecision::GrantedPersistent) => {
                if let Err(error) = crate::tools::mcp_trust::add_trusted(dir, &fingerprint) {
                    warn!("Failed to persist .mcp.json trust: {error:#}");
                }
                true
            }
            Ok(PermissionDecision::GrantedOnce | PermissionDecision::GrantedSession) => true,
            Ok(PermissionDecision::Denied) => false,
            Err(error) => {
                warn!("Trust prompt for .mcp.json failed: {error:#}");
                false
            }
        }
    }

    /// The core→UI broadcast stream this manager's sessions publish to.
    pub fn event_stream(&self) -> &crate::session::event_stream::EventStream {
        &self.events
    }

    /// Returns the session config template.
    pub fn session_config_template(&self) -> &SessionConfig {
        &self.session_config_template
    }

    /// The config a brand-new session starts from: the template, in
    /// `init_path` when given, with the state of every MCP server and built-in
    /// tool group its project starts with (see [`crate::tools::mcp_selection`],
    /// [`crate::tools::builtin_selection`]). Sessions derived
    /// from another one (e.g. a fresh start) copy that session's config
    /// instead.
    pub fn new_session_config(&self, init_path: Option<PathBuf>) -> SessionConfig {
        let mut config = self.session_config_template.clone();
        if init_path.is_some() {
            config.init_path = init_path;
        }
        crate::tools::mcp_selection::seed_new_session(&mut config);
        crate::tools::builtin_selection::seed_new_session(&mut config);
        config
    }

    /// Create a new session and return its ID
    pub fn create_session(&mut self, name: Option<String>) -> Result<String> {
        // Always create sessions with a default model config
        let default_model_config = self.default_model_config();
        self.create_session_with_config(name, None, Some(default_model_config))
    }

    /// Get the default model configuration
    fn default_model_config(&self) -> SessionModelConfig {
        SessionModelConfig::new(self.default_model_name())
    }

    /// The model new sessions start with and sessions without an own model
    /// configuration use: the looked-up default, else the startup model.
    pub fn default_model_name(&self) -> String {
        self.default_model_lookup
            .as_ref()
            .and_then(|lookup| lookup())
            .unwrap_or_else(|| self.default_model_name.clone())
    }

    /// Install the lookup of the current default model (see
    /// [`Self::follow_configured_default_model`]).
    pub fn set_default_model_lookup(&mut self, lookup: DefaultModelLookup) {
        self.default_model_lookup = Some(lookup);
    }

    /// Follow the default model configured in `default-model.json`. Frontends
    /// call this unless `--model` pinned their model.
    pub fn follow_configured_default_model(&mut self) {
        self.set_default_model_lookup(Arc::new(
            crate::session::default_model::configured_default_model,
        ));
    }

    /// Resolve whether a new session should use the diff-format edit tool.
    ///
    /// Precedence:
    /// 1. CLI override (`force_diff_format`, set via `--use-diff-format`).
    /// 2. The model's `edit_format` from the model selection.
    /// 3. Otherwise `false` (the simple `edit` tool).
    fn resolve_use_diff_blocks(&self, model_config: Option<&SessionModelConfig>) -> bool {
        if self.force_diff_format {
            return true;
        }
        let model_name = model_config
            .map(|c| c.model_name.clone())
            .unwrap_or_else(|| self.default_model_name());
        llm::provider_config::edit_format_for_model(&model_name).is_diff()
    }

    /// Create a new session with optional model config and return its ID
    pub fn create_session_with_config(
        &mut self,
        name: Option<String>,
        session_config_override: Option<SessionConfig>,
        model_config: Option<SessionModelConfig>,
    ) -> Result<String> {
        let project_root = session_config_override
            .as_ref()
            .unwrap_or(&self.session_config_template)
            .init_path
            .clone();
        let session_id = self.allocate_session_id(project_root.as_deref())?;
        self.create_session_with_id(session_id, name, session_config_override, model_config)
    }

    /// Reserve the ID of a new session of a project, for frontends that hand
    /// out the ID before the session is created (ACP's deferred creation).
    pub fn allocate_session_id(&self, project_root: Option<&std::path::Path>) -> Result<String> {
        self.persistence.allocate_session_id(project_root)
    }

    /// Create a new session with a specific ID (used for deferred session creation in ACP)
    pub fn create_session_with_id(
        &mut self,
        session_id: String,
        name: Option<String>,
        session_config_override: Option<SessionConfig>,
        model_config: Option<SessionModelConfig>,
    ) -> Result<String> {
        let session_name = name.unwrap_or_default(); // Empty string if no name provided

        let mut config = session_config_override.unwrap_or_else(|| self.new_session_config(None));

        // Resolve `use_diff_blocks` from the chosen model's `edit_format`,
        // unless the CLI override (`--use-diff-format`) forces it on.
        // The value is stamped into SessionConfig and locked for the
        // lifetime of the session — it must not change later, since
        // mid-session tool-layout swaps would corrupt the tool-call
        // history.
        config.use_diff_blocks = self.resolve_use_diff_blocks(model_config.as_ref());

        let session =
            ChatSession::new_empty(session_id.clone(), session_name, config, model_config);

        // Save to persistence
        self.persistence.create_chat_session(&session)?;

        // Create session instance
        let instance = SessionInstance::new(session, self.tool_registry.clone());

        // Add to active sessions
        self.active_sessions.insert(session_id.clone(), instance);

        Ok(session_id)
    }

    /// Make sure the session is resident in the manager, loading it from
    /// persistence when it is not. Message dispatch without a prior UI
    /// load — headless channel adapters, schedulers — hits sessions that
    /// exist only on disk after a restart; receiving a message must not
    /// require a frontend to have opened the session first.
    pub fn ensure_session_loaded(&mut self, session_id: &str) -> Result<()> {
        if self.active_sessions.contains_key(session_id) {
            return Ok(());
        }
        self.load_session(session_id).map(|_| ())
    }

    /// Load a session from persistence and make it active
    pub fn load_session(&mut self, session_id: &str) -> Result<Vec<Message>> {
        let instance =
            SessionInstance::load(&self.persistence, session_id, self.tool_registry.clone())?
                .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        let messages = instance.session.messages.clone();

        // Add to active sessions
        self.active_sessions
            .insert(session_id.to_string(), instance);

        Ok(messages)
    }

    /// Set the UI-active session and return an owned snapshot for rendering.
    ///
    /// When `edited_node_id` is `Some(_)`, the snapshot transcript is
    /// truncated to the messages before that node. This lets the
    /// UI restore an in-progress message edit (banner + truncated transcript)
    /// directly when connecting to a session whose draft is in edit mode,
    /// rather than loading the full transcript and then truncating it.
    pub async fn set_active_session(
        &mut self,
        session_id: String,
        edited_node_id: Option<crate::persistence::NodeId>,
    ) -> Result<crate::session::SessionSnapshot> {
        // Check if session exists
        let session_exists = self.active_sessions.contains_key(&session_id);

        // Load session if it doesn't exist
        if !session_exists {
            self.load_session(&session_id)?;
        }

        // Ensure the session has a model configuration and capture it for UI update
        let mut needs_persist = false;
        {
            let session_instance = self.active_sessions.get_mut(&session_id).unwrap();

            // Reload session from persistence to get latest state
            // This ensures we see any changes made by agents since session was loaded
            session_instance.reload_from_persistence(&self.persistence)?;
        }

        let model_config_for_event = {
            let existing_model_config = {
                let session_instance = self.active_sessions.get_mut(&session_id).unwrap();
                session_instance.session.model_config.clone()
            };

            if let Some(model_config) = existing_model_config {
                model_config
            } else {
                let default_model_config = self.default_model_config();
                {
                    let session_instance = self.active_sessions.get_mut(&session_id).unwrap();
                    session_instance.session.model_config = Some(default_model_config.clone());
                }
                needs_persist = true;
                default_model_config
            }
        };

        // Build the owned snapshot for the frontend
        let mut snapshot = {
            let session_instance = self.active_sessions.get_mut(&session_id).unwrap();
            let snapshot = session_instance.build_snapshot(&self.persistence, edited_node_id)?;
            // Mark what the UI now knows about (baseline for future incremental diffs)
            session_instance.last_ui_synced_path = session_instance.session.active_path.clone();
            session_instance.last_ui_synced_tool_count =
                session_instance.session.tool_executions.len();
            snapshot
        };

        snapshot.effort = EffortChoice::for_model(
            &model_config_for_event.model_name,
            model_config_for_event.effort,
        );
        // Frontends select models by key; older sessions name theirs.
        snapshot.current_model = llm::provider_config::ConfigurationSystem::load()
            .ok()
            .and_then(|config| config.resolve_key(&model_config_for_event.model_name))
            .unwrap_or(model_config_for_event.model_name);
        snapshot.armed_wakeups = self
            .wakeup_handle
            .as_ref()
            .map(|handle| handle.armed(&session_id))
            .unwrap_or_default();
        snapshot.active_monitors = self
            .monitor_handle
            .as_ref()
            .map(|handle| handle.active(&session_id))
            .unwrap_or_default();
        snapshot.allowed_models = self
            .allowed_models_for_session(&session_id)
            .unwrap_or_default();

        // Check if another process holds the agent lock for this session.
        // If so, mark it as RunningExternally so the UI disables input.
        if self.is_agent_locked_externally(&session_id) {
            debug!(
                "Session {} has an agent running in another process",
                session_id
            );
            snapshot.activity_state =
                crate::session::instance::SessionActivityState::RunningExternally;
        }

        // Set as active
        self.active_session_id = Some(session_id.clone());

        // Persist session if we had to backfill a default model configuration
        if needs_persist {
            let session_snapshot = {
                let session_instance = self.active_sessions.get(&session_id).unwrap();
                session_instance.session.clone()
            };
            self.persistence.update_entry(&session_id, |session| {
                // Backfill only if a concurrent settings update has not already
                // selected a model. Never replace its conversation or config.
                if session.model_config.is_none() {
                    session.model_config = session_snapshot.model_config;
                }
                Ok(())
            })?;
        }

        Ok(snapshot)
    }

    /// Incremental refresh of the currently viewed session.
    ///
    /// Reloads the session from persistence and compares the on-disk
    /// `active_path` against `last_ui_synced_path` (what the UI already shows).
    ///
    /// Returns:
    /// - `Ok(vec![])` if nothing changed or the UI already has these messages
    /// - `Ok(vec![AppendMessages { .. }])` if new nodes were appended externally
    /// - `Ok(vec![SetMessages { .. }])` if the paths diverged (full reload fallback)
    ///
    /// The key insight: we compare against `last_ui_synced_path` rather than
    /// the pre-reload `session.active_path`. This eliminates the race between
    /// a locally running agent's final `save_state()` and the file-watcher
    /// debounce — even if the state has already transitioned to Idle by the
    /// time the debounce fires, `last_ui_synced_path` was advanced during
    /// prior "while running" reloads, so no spurious diff is detected.
    pub fn refresh_session_incremental(&mut self, session_id: &str) -> Result<Vec<UiEvent>> {
        let session_instance = self
            .active_sessions
            .get_mut(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;

        // If the agent is running locally, streaming keeps the UI up-to-date.
        // Just reload from persistence to advance the baseline so future diffs
        // (after the agent finishes) don't see already-streamed content as "new".
        let activity = session_instance.get_activity_state();
        if !activity.is_terminal() {
            session_instance.reload_from_persistence(&self.persistence)?;
            session_instance.last_ui_synced_path = session_instance.session.active_path.clone();
            session_instance.last_ui_synced_tool_count =
                session_instance.session.tool_executions.len();
            return Ok(Vec::new());
        }

        // Reload from disk
        session_instance.reload_from_persistence(&self.persistence)?;

        let new_path = session_instance.session.active_path.clone();
        let new_tool_count = session_instance.session.tool_executions.len();

        // Compare against what the UI already has (not the pre-reload disk state).
        let synced_path = &session_instance.last_ui_synced_path;
        let synced_tool_count = session_instance.last_ui_synced_tool_count;

        // Case 1: Paths identical and no new tool results → no-op
        if new_path == *synced_path && new_tool_count == synced_tool_count {
            return Ok(Vec::new());
        }

        // Case 1b: Paths identical but new tool results appeared
        if new_path == *synced_path {
            let new_tool_results = session_instance
                .convert_tool_executions_since_to_ui_data(&self.persistence, synced_tool_count)?;
            if new_tool_results.is_empty() {
                return Ok(Vec::new());
            }
            session_instance.last_ui_synced_tool_count = new_tool_count;
            return Ok(vec![UiEvent::AppendMessages {
                messages: Vec::new(),
                tool_results: new_tool_results,
            }]);
        }

        // Case 2: Synced path is a strict prefix of new path → append only new nodes
        if new_path.len() > synced_path.len() && new_path.starts_with(synced_path) {
            debug!(
                "Incremental refresh for {session_id}: {} new node(s)",
                new_path.len() - synced_path.len()
            );

            let tool_syntax = session_instance.session.config.tool_syntax;
            let new_node_ids = &new_path[synced_path.len()..];

            let messages_data =
                session_instance.convert_messages_from_nodes(new_node_ids, tool_syntax)?;

            let new_tool_results = session_instance
                .convert_tool_executions_since_to_ui_data(&self.persistence, synced_tool_count)?;

            let mut events = Vec::new();

            if !messages_data.is_empty() || !new_tool_results.is_empty() {
                events.push(UiEvent::AppendMessages {
                    messages: messages_data,
                    tool_results: new_tool_results,
                });
            }

            events.push(UiEvent::UpdatePlan {
                plan: session_instance.session.plan.clone(),
            });

            session_instance.last_ui_synced_path = new_path;
            session_instance.last_ui_synced_tool_count = new_tool_count;

            return Ok(events);
        }

        // Case 3: Paths diverged → full reload of the transcript
        debug!("Incremental refresh for {session_id}: paths diverged, full reload");
        let snapshot = session_instance.build_snapshot(&self.persistence, None)?;
        session_instance.last_ui_synced_path = session_instance.session.active_path.clone();
        session_instance.last_ui_synced_tool_count = session_instance.session.tool_executions.len();
        Ok(vec![
            UiEvent::SetMessages {
                messages: snapshot.messages,
                session_id: Some(snapshot.session_id),
                tool_results: snapshot.tool_results,
            },
            UiEvent::UpdatePlan {
                plan: snapshot.plan,
            },
            UiEvent::UpdateSessionMetadata {
                metadata: snapshot.metadata,
            },
        ])
    }

    /// Advance the UI-sync baseline to match the current on-disk state.
    ///
    /// Call this after the local agent finishes and its UI has already
    /// streamed all content to the client.  This ensures the subsequent
    /// file-watcher debounce will find no diff and won't replay content
    /// that was already sent via streaming.
    pub fn advance_ui_sync_baseline(&mut self, session_id: &str) -> Result<()> {
        let session_instance = self
            .active_sessions
            .get_mut(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;

        session_instance.reload_from_persistence(&self.persistence)?;
        session_instance.last_ui_synced_path = session_instance.session.active_path.clone();
        session_instance.last_ui_synced_tool_count = session_instance.session.tool_executions.len();
        Ok(())
    }

    /// Add a user message to a session and return the new node_id.
    /// This is used to add the message before displaying it in the UI,
    /// ensuring the node_id is available for the edit button.
    pub fn add_user_message(
        &mut self,
        session_id: &str,
        content_blocks: Vec<llm::ContentBlock>,
        edited_node_id: Option<crate::persistence::NodeId>,
    ) -> Result<crate::persistence::NodeId> {
        let session_instance = self
            .active_sessions
            .get_mut(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;

        // Add the structured user message to the stored entry, as the edited
        // version of `edited_node_id` or at the end of the active path.
        let message = Message::new_user_content(content_blocks);
        let mut node_id = None;
        session_instance.session = self.persistence.update_entry(session_id, |session| {
            node_id = Some(match edited_node_id {
                Some(edited) => {
                    debug!("Adding an edit of node {edited} in session {session_id}");
                    session.add_edited_message(edited, message.clone())?
                }
                None => session.add_message(message.clone()),
            });
            Ok(())
        })?;
        let node_id = node_id.expect("update_entry ran the closure");

        // Notify message observers. Messages added here enter the agent later
        // via `restore_conversation`, which deliberately does not re-notify —
        // this call is what keeps observers (transcript mirrors, external
        // memory sync) complete for user messages sent to an idle session.
        if let Some(factory) = &self.hooks_factory {
            for observer in &factory().observers {
                observer.on_message(Some(session_id), &message);
            }
        }

        // Advance the UI-synced baseline: the user message is displayed immediately
        // by the UI, so the file watcher should not treat it as "new".
        session_instance.last_ui_synced_path = session_instance.session.active_path.clone();
        session_instance.last_ui_synced_tool_count = session_instance.session.tool_executions.len();

        Ok(node_id)
    }

    /// Get branch info for all siblings of a given node.
    /// Used after creating a new branch to update the UI for all sibling nodes.
    pub fn get_sibling_branch_infos(
        &self,
        session_id: &str,
        node_id: crate::persistence::NodeId,
    ) -> Vec<(crate::persistence::NodeId, crate::persistence::BranchInfo)> {
        let Some(session_instance) = self.active_sessions.get(session_id) else {
            return Vec::new();
        };

        // Get the branch info for the new node (which contains all siblings)
        let Some(branch_info) = session_instance.session.get_branch_info(node_id) else {
            return Vec::new();
        };

        // Return branch info for each sibling (they all have the same siblings but different active_index)
        branch_info
            .sibling_ids
            .iter()
            .enumerate()
            .map(|(idx, &sibling_id)| {
                let sibling_branch_info = crate::persistence::BranchInfo {
                    parent_node_id: branch_info.parent_node_id,
                    sibling_ids: branch_info.sibling_ids.clone(),
                    active_index: idx,
                };
                (sibling_id, sibling_branch_info)
            })
            .collect()
    }

    fn initialize_session_project(
        &mut self,
        session_id: &str,
        project_manager: &dyn ProjectManager,
    ) -> Result<()> {
        self.persistence.update_entry(session_id, |session| {
            if session.config.initial_project.is_empty()
                && let Some(path) = session.config.effective_project_path()
            {
                session.config.initial_project =
                    project_manager.add_temporary_project(path.clone())?;
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Add a user message and start the agent for it in one call.
    /// For callers that don't need the node_id (e.g., ACP, initial task).
    #[allow(clippy::too_many_arguments)]
    pub async fn start_agent_for_message(
        &mut self,
        session_id: &str,
        content_blocks: Vec<llm::ContentBlock>,
        edited_node_id: Option<crate::persistence::NodeId>,
        llm_provider: Box<dyn LLMProvider>,
        project_manager: Box<dyn ProjectManager>,
        command_executor: Box<dyn CommandExecutor>,
        permission_handler: Option<Arc<dyn PermissionMediator>>,
        registry_request: RegistryRequest,
    ) -> Result<()> {
        // Add the message first
        self.add_user_message(session_id, content_blocks, edited_node_id)?;

        // Then start the agent
        self.start_agent_for_session(
            session_id,
            llm_provider,
            project_manager,
            command_executor,
            permission_handler,
            None,
            None,
            registry_request,
        )
        .await
    }

    /// Start an agent for a session (message must already be added via
    /// add_user_message).
    ///
    /// `tool_scope_override` restricts this run to the tools carrying the
    /// scope's capability tag (offered to the LLM and enforced at dispatch)
    /// instead of the scope derived from the session config. Per-run only:
    /// nothing is persisted, the next run derives its scope normally. Used
    /// for system-initiated turns such as a memory-only session wrap-up.
    ///
    /// `turn_recorder` is the synchronous outcome tee of a controller-started
    /// turn (see [`crate::session::turn`]): it is wired into the run's
    /// publisher and finished when the agent task ends. `None` for ordinary
    /// user turns.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_agent_for_session(
        &mut self,
        session_id: &str,
        llm_provider: Box<dyn LLMProvider>,
        project_manager: Box<dyn ProjectManager>,
        command_executor: Box<dyn CommandExecutor>,
        permission_handler: Option<Arc<dyn PermissionMediator>>,
        tool_scope_override: Option<crate::tools::core::ToolScope>,
        turn_recorder: Option<Arc<crate::session::turn::TurnRecorder>>,
        registry_request: RegistryRequest,
    ) -> Result<()> {
        let cancellation = turn_recorder
            .as_ref()
            .map(|r| r.cancellation.clone())
            .unwrap_or_default();
        self.reserve_agent_run(session_id, cancellation.clone())?;
        self.note_turn_started(session_id);
        let instance = self.active_sessions.get(session_id).unwrap();
        let run_config = RunConfig {
            session: instance.session.config.clone(),
            model: instance.session.model_config.clone(),
            task: RunTask::Answer,
            sub_agent_llm: None,
            github: None,
        };
        self.refresh_tool_registry(session_id, registry_request)
            .await;
        let registry = self.tool_registry.clone();
        let result = self
            .start_reserved_agent_for_session(
                session_id,
                llm_provider,
                project_manager,
                command_executor,
                permission_handler,
                tool_scope_override,
                turn_recorder,
                registry,
                cancellation.clone(),
                run_config,
            )
            .await;
        if let Err(error) = &result {
            self.finish_failed_setup(session_id, &cancellation, format!("{error:#}"));
        }
        result
    }

    /// Commit a prepared run. No MCP/LLM network work may occur under this lock.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn start_reserved_agent_for_session(
        &mut self,
        session_id: &str,
        llm_provider: Box<dyn LLMProvider>,
        project_manager: Box<dyn ProjectManager>,
        command_executor: Box<dyn CommandExecutor>,
        permission_handler: Option<Arc<dyn PermissionMediator>>,
        tool_scope_override: Option<crate::tools::core::ToolScope>,
        turn_recorder: Option<Arc<crate::session::turn::TurnRecorder>>,
        registry: Arc<crate::tools::core::ToolRegistry>,
        cancellation: tools_core::RunCancellation,
        run_config: RunConfig,
    ) -> Result<()> {
        cancellation.check()?;
        let instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        anyhow::ensure!(
            instance.cancellation.same_run(&cancellation),
            "Run superseded"
        );
        self.tool_registry = registry.clone();
        self.active_sessions
            .get_mut(session_id)
            .unwrap()
            .tool_registry = registry;
        // A new run is the point where configuration changes take effect: pull
        // the registry the caller resolved for this run (scoped to the
        // session's project, and to whether its local `.mcp.json` was trusted)
        // before anything below binds to it. Trust is resolved by the caller —
        // not here — because prompting must happen without the manager lock
        // that wraps this call, or the response could never be delivered.

        // Project grouping is session-owned initialization, not a side effect
        // of a later agent checkpoint carrying its stale run configuration.
        self.initialize_session_project(session_id, project_manager.as_ref())?;

        // Prepare session - need to scope the mutable borrow carefully
        let (
            session_config,
            publisher,
            session_state,
            activity,
            pending_message_ref,
            pending_notifications_ref,
            waiting_command,
            pending_target,
            sandbox_context,
        ) = {
            let session_instance = self
                .active_sessions
                .get_mut(session_id)
                .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;

            // Make sure the session instance is not stale
            session_instance.reload_from_persistence(&self.persistence)?;

            // Note: User message should already be added via add_user_message()

            // Clone all needed data to avoid borrowing conflicts
            let name = session_instance.session.name.clone();
            let session_config = run_config.session;
            // The reservation already installed this run's fresh cancellation token.

            let publisher =
                session_instance.create_publisher(self.events.clone(), turn_recorder.clone());
            let activity = session_instance.activity.clone();
            let pending_message_ref = session_instance.pending_message.clone();
            let pending_notifications_ref = session_instance.pending_notifications.clone();
            let waiting_command = session_instance.waiting_command.clone();
            let pending_target = session_instance.pending_new_context_target.clone();

            let mut tool_executions: Vec<_> = session_instance
                .session
                .tool_executions
                .iter()
                // A tool that has since disappeared (e.g. a reconfigured MCP
                // server) must not brick the session: skip its records, the
                // conversation itself lives in the messages.
                .filter(|se| {
                    let available =
                        crate::tools::mcp::execution_renderable(se, self.tool_registry.as_ref());
                    if !available {
                        warn!(
                            "Skipping recorded execution of unavailable tool '{}'",
                            se.tool_name
                        );
                    }
                    available
                })
                .cloned()
                .collect();
            // The instance leaves results stored outside the session record
            // unread; a run needs all of them.
            self.persistence
                .resolve_tool_results(session_id, &mut tool_executions)?;
            let tool_executions = tool_executions
                .iter()
                .map(|se| {
                    crate::tools::mcp::deserialize_tool_execution(se, self.tool_registry.as_ref())
                })
                .collect::<Result<Vec<_>>>()?;

            let session_state = crate::session::SessionState {
                session_id: session_id.to_string(),
                name,
                name_set_by_user: session_instance.name_set_by_user.clone(),
                withheld_tools: session_instance.session.withheld_tools.clone(),
                blocked_tool_results: session_instance.session.blocked_tool_results.clone(),
                message_nodes: session_instance.session.message_nodes.clone(),
                active_path: session_instance.session.active_path.clone(),
                next_node_id: session_instance.session.next_node_id,
                messages: session_instance.session.get_active_messages_cloned(),
                tool_executions,

                plan: session_instance.session.plan.clone(),
                active_skills: session_instance.session.active_skills.clone(),
                config: session_config.clone(),
                next_request_id: Some(session_instance.session.next_request_id),
                model_config: run_config.model,
            };

            // Set activity state
            session_instance
                .set_activity_state(crate::session::instance::SessionActivityState::AgentRunning);

            (
                session_config,
                publisher,
                session_state,
                activity,
                pending_message_ref,
                pending_notifications_ref,
                waiting_command,
                pending_target,
                session_instance.sandbox_context.clone(),
            )
        };
        let task = run_config.task;
        let sub_agent_llm = run_config.sub_agent_llm;
        let github = run_config.github;
        let idle_handoff = self.idle_handoff.clone();
        let session_restore = self.session_restore.clone();
        let pending_message_for_task = pending_message_ref.clone();

        // Broadcast the initial state change
        self.events.publish_ui(
            session_id,
            crate::ui::UiEvent::UpdateSessionActivityState {
                session_id: session_id.to_string(),
                activity_state: crate::session::instance::SessionActivityState::AgentRunning,
            },
        );

        // Create agent components
        let session_manager_ref = Arc::new(Mutex::new(SessionManager::new(
            self.persistence.clone(),
            self.session_config_template.clone(),
            self.default_model_name.clone(),
            self.tool_registry.clone(),
            self.events.clone(),
        )));
        // For the turn outcome's token delta: the agent saves synchronously
        // through this manager, so its persisted state is complete when the
        // run ends.
        let manager_for_outcome = session_manager_ref.clone();

        let state_storage = Box::new(crate::agent::persistence::SessionStatePersistence::new(
            session_manager_ref,
        ));

        let sandbox_context_clone = sandbox_context.clone();

        let command_executor: Box<dyn CommandExecutor> =
            if session_config.sandbox_policy.requires_restrictions() {
                Box::new(SandboxedCommandExecutor::new(
                    command_executor,
                    session_config.sandbox_policy.clone(),
                    Some(sandbox_context_clone.clone()),
                    Some(session_id.to_string()),
                ))
            } else {
                command_executor
            };

        let sandboxed_project_manager = Arc::new(crate::config::SandboxAwareProjectManager::new(
            project_manager,
            sandbox_context_clone.clone(),
        ));

        // Get the cancellation registry from the session instance
        let sub_agent_cancellation_registry = self
            .active_sessions
            .get(session_id)
            .map(|s| s.sub_agent_cancellation_registry.clone())
            .unwrap_or_else(|| Arc::new(SubAgentCancellationRegistry::default()));

        // Create sub-agent runner
        let model_for_subagent = session_state
            .model_config
            .clone()
            .unwrap_or_else(|| self.default_model_config());
        // Permission tier and session-scoped grants, shared between the
        // agent and its sub-agents. The grants live on the session instance
        // so "always allow" answers survive across agent runs; the tier
        // always follows the (possibly reloaded) session config.
        let permissions = {
            let mut permissions = self
                .active_sessions
                .get(session_id)
                .map(|instance| instance.permissions.clone())
                .unwrap_or_default();
            permissions.tier = session_config.permission_tier;
            permissions.reviewer =
                (permissions.tier == tools_core::PermissionTier::Auto).then(|| {
                    Arc::new(crate::session::auto_mode::LlmToolCallReviewer::new(
                        crate::session::auto_mode::AutoModeConfig::load(),
                        &model_for_subagent.model_name,
                        session_config
                            .worktree_path
                            .clone()
                            .or_else(|| session_config.init_path.clone()),
                        sub_agent_llm.clone(),
                    )) as Arc<dyn tools_core::ToolCallReviewer>
                });
            permissions
        };

        // Tool results too large for the conversation go to files next to
        // the sessions, with the current `tools.json` settings.
        let output_spill = Some(Arc::new(
            crate::tools::output_spill::OutputSpill::from_config(
                self.persistence.tool_output_dir(),
            ),
        ));

        let sub_agent_runner: Arc<dyn crate::agent::SubAgentRunner> = Arc::new(
            DefaultSubAgentRunner::new(
                model_for_subagent,
                session_config.clone(),
                sandbox_context_clone,
                sub_agent_cancellation_registry.clone(),
                publisher.clone(),
                permission_handler.clone(),
                permissions.clone(),
                self.tool_registry.clone(),
                Some(self.session_source()),
                self.hooks_factory.clone(),
            )
            .with_parent_cancellation(cancellation.clone())
            .with_output_spill(output_spill.clone())
            .with_session_browsers(
                self.active_sessions
                    .get(session_id)
                    .map(|instance| instance.browsers.clone()),
            )
            .with_running_from(self.active_sessions.get(session_id), session_id)
            .with_background(self.active_sessions.get(session_id).and_then(|instance| {
                Some(crate::agent::sub_agent::BackgroundSupport {
                    session_id: session_id.to_string(),
                    ui: instance.create_publisher(self.events.clone(), None),
                    cancellation: instance.background_cancellation.clone(),
                    sink: self.sub_agent_sink.clone()?,
                })
            }))
            .with_llm_client_factory_if(sub_agent_llm)
            .with_restore(self.session_restore.clone())
            .with_transcripts(Some(Arc::new(
                crate::session::sub_agent_transcripts::SessionTranscripts {
                    parent_session_id: session_id.to_string(),
                    persistence: self.persistence.clone(),
                    events: self.events.clone(),
                    tool_registry: self.tool_registry.clone(),
                    config: session_config.clone(),
                    model: session_state.model_config.clone(),
                },
            ))),
        );

        let components = AgentComponents {
            llm_provider,
            project_manager: sandboxed_project_manager,
            command_executor: Arc::from(command_executor),
            ui: publisher.clone(),
            state_persistence: state_storage,
            permission_handler,
            permissions,
            tool_registry: self.tool_registry.clone(),
            sub_agent_runner: Some(sub_agent_runner),
            wakeups: self.wakeup_handle.clone().map(|handle| {
                crate::session::wakeup::SessionWakeups {
                    handle,
                    session_id: session_id.to_string(),
                    used_ids: self
                        .active_sessions
                        .get(session_id)
                        .map(|instance| {
                            crate::session::wakeup::highest_wakeup_id(
                                &instance.session.tool_executions,
                            )
                        })
                        .unwrap_or(0),
                }
            }),
            monitors: self.monitor_handle.clone().map(|handle| {
                crate::session::monitor::SessionMonitors {
                    handle,
                    session_id: session_id.to_string(),
                    used_ids: self
                        .active_sessions
                        .get(session_id)
                        .map(|instance| {
                            crate::session::monitor::highest_monitor_id(
                                &instance.session.tool_executions,
                            )
                        })
                        .unwrap_or(0),
                }
            }),
            pty_sessions: self
                .active_sessions
                .get(session_id)
                .map(|instance| instance.pty_sessions.clone()),
            browser_sessions: self
                .active_sessions
                .get(session_id)
                .map(|instance| instance.browsers.agent().clone()),
            terminal_interrupts: self
                .active_sessions
                .get(session_id)
                .map(|instance| instance.terminal_interrupts.clone()),
            session_source: Some(self.session_source()),
            hooks_factory: self.hooks_factory.clone(),
            seen_files: self
                .active_sessions
                .get(session_id)
                .map(|instance| instance.seen_files.clone())
                .unwrap_or_default(),
            output_spill,
        };

        let mut agent = Agent::new(components, session_config.clone());

        // Set the shared pending message reference
        agent.set_pending_message_ref(pending_message_ref);
        let pending_notifications_for_task = pending_notifications_ref.clone();
        agent.set_pending_notifications_ref(pending_notifications_ref);

        agent.set_cancellation(cancellation.clone());

        // Spawn the agent task.
        //
        // The `_agent_lock` guard is moved into the task so the cross-process
        // lock is held for exactly as long as the agent is running and released
        // automatically on completion, error, panic, or task abort.
        let session_id_clone = session_id.to_string();
        let events_clone = self.events.clone();
        let sleep_guard = self
            .active_sessions
            .get_mut(session_id)
            .unwrap()
            .sleep_guard
            .take();
        let agent_lock = self
            .active_sessions
            .get_mut(session_id)
            .unwrap()
            .agent_lock
            .take()
            .ok_or_else(|| anyhow::anyhow!("Run reservation lost"))?;
        let task_handle = tokio::spawn(async move {
            // Moved in — released when the run goes idle, or on drop.
            let mut run_guards = Some((agent_lock, sleep_guard));

            debug!("Starting agent for session {}", session_id_clone);

            let mut outcome = guarded_run(&session_id_clone, async {
                cancellation.check()?;
                agent.load_from_session_state(session_state).await?;
                if let Some(scope) = tool_scope_override {
                    agent.set_tool_scope(scope);
                    agent.invalidate_system_message_cache();
                }
                let _ = publisher
                    .send_event(UiEvent::UpdatePlan {
                        plan: agent.plan().clone(),
                    })
                    .await;
                // Whether the agent answered: only then is there a new
                // state worth preparing a handoff for when it idles.
                match task {
                    RunTask::Answer => agent.run_single_iteration().await.map(|()| true),
                    RunTask::NewContext(run) => {
                        let target = crate::session::new_context::ask_target(
                            &session_id_clone,
                            &events_clone,
                            &pending_target,
                        );
                        let outcome = run
                            .run(&mut agent, target, &pending_message_for_task)
                            .await?;
                        use crate::session::new_context::NewContextOutcome;
                        if outcome == (NewContextOutcome::HandedOver { generated: true }) {
                            // The new session continues; this one goes on as
                            // if the handoff had not happened, also for a
                            // message queued meanwhile. Taken back through
                            // the run's own manager, like the agent's saves;
                            // the owner reloads from storage.
                            let mut manager = manager_for_outcome.lock().await;
                            manager.ensure_session_loaded(&session_id_clone)?;
                            if manager.retract_unanswered_handoff(&session_id_clone)? {
                                let session = &manager
                                    .get_session(&session_id_clone)
                                    .ok_or_else(|| anyhow::anyhow!("Session not found"))?
                                    .session;
                                agent.restore_conversation(
                                    session.message_nodes.clone(),
                                    session.active_path.clone(),
                                    session.next_node_id,
                                );
                                let transcript = manager.transcript_event(&session_id_clone)?;
                                events_clone.publish_ui(&session_id_clone, transcript);
                            }
                        }
                        Ok(outcome == NewContextOutcome::Answered)
                    }
                    RunTask::PrepareHandoff => {
                        use crate::session::new_context::{Prepared, prepare_handoff};
                        match prepare_handoff(&mut agent, &pending_message_for_task).await? {
                            // Not offered when the user already asked for a
                            // `/new` or `/handoff` meanwhile.
                            Prepared::Prompt(prompt) => {
                                if waiting_command.lock().unwrap().is_none() {
                                    events_clone.publish_ui(
                                        &session_id_clone,
                                        UiEvent::HandoffPrepared { prompt },
                                    );
                                }
                                Ok(false)
                            }
                            Prepared::Nothing => Ok(false),
                            Prepared::Answered => Ok(true),
                        }
                    }
                }
            })
            .await;

            // A notification or user message queued after the agent last
            // looked (or during a run that never asks the model) would wait
            // for the next turn: answer it in this run instead. Both queues
            // stay locked from the last look until the session is idle, and
            // messages are queued only under their lock while a run is going
            // (`SessionManager::queue_notification_while_running`,
            // `queue_user_message_while_running`), so each one is either
            // answered here or finds the session idle and starts a turn.
            let mut answered = false;
            let (result, final_usage, final_state, waiting) = loop {
                let result = match outcome {
                    Ok(answered_now) => {
                        answered |= answered_now;
                        Ok(())
                    }
                    Err(_) if cancellation.is_cancelled() => Ok(()),
                    Err(error) => Err(error),
                };
                // Read usage while this run still owns the session. After publishing
                // Idle a successor may already append messages and save its own usage.
                let final_usage = if turn_recorder.is_some() {
                    let mut manager = manager_for_outcome.lock().await;
                    manager
                        .ensure_session_loaded(&session_id_clone)
                        .ok()
                        .and_then(|_| manager.get_session(&session_id_clone))
                        .map(|instance| instance.calculate_total_usage())
                } else {
                    None
                };
                let final_state = {
                    let notifications = pending_notifications_for_task.lock().unwrap();
                    let message = pending_message_for_task.lock().unwrap();
                    // Held like the queues: a `/new` or `/handoff` either
                    // waits here or finds the session idle.
                    let mut waiting = waiting_command.lock().unwrap();
                    let leftover = result.is_ok()
                        && !cancellation.is_cancelled()
                        && (notifications.is_some() || message.is_some());
                    (!leftover).then(|| {
                        // The turn ended (answered, failed or stopped): a
                        // restart has nothing to continue. Before going
                        // idle, so the record of a run started right after
                        // is not cleared.
                        if let Some(restore) = &session_restore {
                            restore.turn_ended(&session_id_clone);
                        }
                        // Release before going idle: a dispatch observing idle can acquire it.
                        drop(run_guards.take());
                        // `{:#}` includes the causes: the top-level context alone
                        // ("LLM request failed") rarely says what went wrong.
                        let final_state = match &result {
                            Ok(()) => crate::session::instance::SessionActivityState::Idle,
                            Err(e) => crate::session::instance::SessionActivityState::Errored {
                                message: format!("Agent error: {e:#}"),
                            },
                        };
                        activity.set(final_state.clone());
                        (final_state, waiting.take())
                    })
                };
                if let Some((final_state, waiting)) = final_state {
                    break (result, final_usage, final_state, waiting);
                }
                outcome = guarded_run(&session_id_clone, async {
                    agent.run_single_iteration().await.map(|()| true)
                })
                .await;
            };
            // Log the completion with detailed error information if failed
            match &result {
                Ok(()) => {
                    debug!(
                        "Agent completed successfully for session {}, state is Idle",
                        session_id_clone
                    );
                    if answered && let Some(timers) = &idle_handoff {
                        timers.arm(&session_id_clone);
                    }

                    // Broadcast Idle to UI
                    events_clone.publish_ui(
                        &session_id_clone,
                        crate::ui::UiEvent::UpdateSessionActivityState {
                            session_id: session_id_clone.clone(),
                            activity_state: crate::session::instance::SessionActivityState::Idle,
                        },
                    );
                }
                Err(e) => {
                    error!("Agent failed for session {}: {:#}", session_id_clone, e);
                    // Also log the full error chain for debugging
                    debug!(
                        "Agent error chain for session {}: {:?}",
                        session_id_clone, e
                    );

                    // The session is Errored (`final_state`), so the sidebar
                    // shows the error indicator and the error is displayed
                    // when the user connects to this session.

                    // Broadcast Errored state (sidebar update). We do NOT
                    // publish DisplayError here — frontends show the banner
                    // only when the errored session is the one being viewed
                    // (via the activity event or the snapshot's connect
                    // sequence).
                    events_clone.publish_ui(
                        &session_id_clone,
                        crate::ui::UiEvent::UpdateSessionActivityState {
                            session_id: session_id_clone.clone(),
                            activity_state: final_state,
                        },
                    );
                }
            }

            // Resolve the turn outcome for a controller-started turn. All of
            // the run's events already passed through the recorder tee (the
            // publisher is synchronous), so the record is complete here; the
            // token delta comes from the state the run persisted.
            if let Some(recorder) = turn_recorder {
                recorder.finish(result.as_ref().err().map(|e| format!("{e:#}")), final_usage);
            }

            // After the run has published its end, so the command's own run
            // starts after it. A message a stopped or failed run leaves
            // queued stays shown.
            if let Some(command) = waiting {
                events_clone.publish_ui(
                    &session_id_clone,
                    UiEvent::UpdatePendingMessage {
                        message: crate::session::instance::pending_summary(
                            &pending_message_for_task,
                            &waiting_command,
                        ),
                    },
                );
                command.settle(result.is_ok() && !cancellation.is_cancelled());
            }

            // Last: its network calls do not hold up the waiting command.
            if result.is_ok()
                && let Some(github) = &github
            {
                crate::session::lifecycle::refresh_branch_after_run(
                    &manager_for_outcome,
                    &session_id_clone,
                    github,
                )
                .await;
            }

            result
        });

        // Update the task handle for this session
        if let Some(session_instance) = self.active_sessions.get_mut(session_id) {
            session_instance.task_handle = Some(task_handle);
        }

        Ok(())
    }

    /// List all available sessions (both active and persisted)
    pub fn list_all_sessions(&self) -> Result<Vec<ChatMetadata>> {
        self.persistence.list_chat_sessions()
    }

    /// The stored sessions, for [`crate::session_query`] reads that do not
    /// load a session into the manager.
    pub fn session_source(&self) -> Arc<dyn crate::session_query::SessionSource> {
        Arc::new(self.persistence.clone())
    }

    /// The activity state of every loaded session. Sessions not loaded are
    /// idle.
    pub fn activity_states(
        &self,
    ) -> HashMap<String, crate::session::instance::SessionActivityState> {
        self.active_sessions
            .iter()
            .map(|(id, instance)| (id.clone(), instance.get_activity_state()))
            .collect()
    }

    /// Delete a session
    pub fn delete_session(&mut self, session_id: &str) -> Result<()> {
        // Remove from active sessions
        if let Some(mut session_instance) = self.active_sessions.remove(session_id) {
            session_instance.terminate_agent();
        }

        // Clear active session if it was the deleted one
        if self.active_session_id.as_deref() == Some(session_id) {
            self.active_session_id = None;
        }

        // A deleted session's armed wakeups must never fire
        if let Some(handle) = &self.wakeup_handle {
            handle.cancel_session(session_id.to_string());
        }
        if let Some(handle) = &self.monitor_handle {
            handle.stop_session(session_id);
        }
        if let Some(timers) = &self.idle_handoff {
            timers.disarm(session_id);
        }
        if let Some(restore) = &self.session_restore {
            restore.forget(session_id);
        }

        // Delete from persistence
        self.persistence.delete_chat_session(session_id)?;

        Ok(())
    }

    /// Cancel a running sub-agent by its tool ID
    /// Returns Ok(true) if the sub-agent was found and cancelled,
    /// Ok(false) if the sub-agent was not found (may have already completed)
    pub fn cancel_sub_agent(&self, session_id: &str, tool_id: &str) -> Result<bool> {
        if let Some(session_instance) = self.active_sessions.get(session_id) {
            Ok(session_instance.cancel_sub_agent(tool_id))
        } else {
            Err(anyhow::anyhow!("Session not found: {}", session_id))
        }
    }

    /// Terminate a running agent for a session (e.g. on user cancel).
    ///
    /// Run-owned guards release the process/wake locks on every exit path.
    pub fn terminate_session_agent(&mut self, session_id: &str) {
        if let Some(session) = self.active_sessions.get_mut(session_id) {
            session.terminate_agent();
            self.note_turn_ended(session_id);
        }
    }

    /// Take over the `schedule_wakeup` results of wakeups `ids`, which a
    /// process before the restart armed and this one arms again: they name
    /// this process from now on, so they are neither shown as lost nor kept
    /// from being marked as fired. Returns the results' new UI data.
    pub fn adopt_restored_wakeups(
        &mut self,
        session_id: &str,
        ids: &[u64],
    ) -> Result<Vec<crate::ui::ui_events::ToolResultData>> {
        use crate::tools::core::{Render, ResourcesTracker};
        use crate::tools::impls::wakeup::ScheduleWakeupOutput;

        let here = crate::session::wakeup::process_instance();
        let mut adopted = Vec::new();
        let session = self.persistence.update_entry(session_id, |session| {
            for exec in &mut session.tool_executions {
                if exec.tool_name != "schedule_wakeup" {
                    continue;
                }
                let Ok(mut output) =
                    serde_json::from_value::<ScheduleWakeupOutput>(exec.result_json.clone())
                else {
                    continue;
                };
                if !ids.contains(&output.wakeup_id)
                    || output.fired_at.is_some()
                    || output.armed_by.as_deref() == Some(here)
                {
                    continue;
                }
                output.armed_by = Some(here.to_string());
                exec.result_json = serde_json::to_value(&output)?;
                adopted.push((exec.tool_request.id.clone(), output));
            }
            Ok(())
        })?;
        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session = session;
        }
        Ok(adopted
            .into_iter()
            .map(|(tool_id, output)| {
                let mut tracker = ResourcesTracker::new();
                crate::ui::ui_events::ToolResultData {
                    tool_id,
                    status: crate::ui::ToolStatus::Success,
                    message: Some(output.status()),
                    output: Some(output.render_for_ui(&mut tracker)),
                    styled_output: None,
                    duration_seconds: None,
                    images: Vec::new(),
                    output_deferred: false,
                }
            })
            .collect())
    }

    /// Record in the stored result of `schedule_wakeup` that wakeup
    /// `wakeup_id` fired, and return the result's new UI data. `None` when
    /// this process armed no such wakeup in the session.
    pub fn mark_wakeup_fired(
        &mut self,
        session_id: &str,
        wakeup_id: u64,
    ) -> Result<Option<crate::ui::ui_events::ToolResultData>> {
        use crate::tools::core::{Render, ResourcesTracker};
        use crate::tools::impls::wakeup::ScheduleWakeupOutput;

        let mut fired = None;
        let session = self.persistence.update_entry(session_id, |session| {
            let armed_here = |output: &ScheduleWakeupOutput| {
                output.wakeup_id == wakeup_id
                    && output.armed_by.as_deref()
                        == Some(crate::session::wakeup::process_instance())
            };
            for exec in &mut session.tool_executions {
                if exec.tool_name != "schedule_wakeup" {
                    continue;
                }
                let Ok(mut output) =
                    serde_json::from_value::<ScheduleWakeupOutput>(exec.result_json.clone())
                else {
                    continue;
                };
                if armed_here(&output) {
                    output.fired_at = Some(chrono::Utc::now());
                    exec.result_json = serde_json::to_value(&output)?;
                    fired = Some((exec.tool_request.id.clone(), output));
                    break;
                }
            }
            Ok(())
        })?;
        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session = session;
        }
        Ok(fired.map(|(tool_id, output)| {
            let mut tracker = ResourcesTracker::new();
            crate::ui::ui_events::ToolResultData {
                tool_id,
                status: crate::ui::ToolStatus::Success,
                message: Some(output.status()),
                output: Some(output.render_for_ui(&mut tracker)),
                styled_output: None,
                duration_seconds: None,
                images: Vec::new(),
                output_deferred: false,
            }
        }))
    }

    /// Whether the execution of the tool call `tool_id` is stored, as far as
    /// persistence knows.
    pub fn is_tool_call_stored(&mut self, session_id: &str, tool_id: &str) -> Result<bool> {
        let Some(instance) = self.active_sessions.get_mut(session_id) else {
            return Ok(false);
        };
        let stored = |instance: &SessionInstance| {
            instance
                .session
                .tool_executions
                .iter()
                .any(|exec| exec.tool_request.id == tool_id)
        };
        if stored(instance) {
            return Ok(true);
        }
        // A running agent stores its calls in persistence only.
        instance.reload_from_persistence(&self.persistence)?;
        Ok(stored(instance))
    }

    /// Record in the stored `spawn_agent` result that the background
    /// sub-agent started by `tool_id` ended, with its final card state. What
    /// the model saw stays: the result itself arrives as a message.
    pub fn mark_sub_agent_finished(
        &mut self,
        session_id: &str,
        tool_id: &str,
        ui_output: &str,
    ) -> Result<Option<crate::ui::ui_events::ToolResultData>> {
        use crate::tools::core::{Render, ResourcesTracker};
        use crate::tools::impls::spawn_agent::SpawnAgentOutput;

        let mut finished = None;
        let session = self.persistence.update_entry(session_id, |session| {
            let Some(exec) = session
                .tool_executions
                .iter_mut()
                .find(|exec| exec.tool_name == "spawn_agent" && exec.tool_request.id == tool_id)
            else {
                return Ok(());
            };
            let mut output = serde_json::from_value::<SpawnAgentOutput>(exec.result_json.clone())?;
            output.running_in = None;
            if !ui_output.is_empty() {
                output.ui_output = Some(ui_output.to_string());
            }
            exec.result_json = serde_json::to_value(&output)?;
            finished = Some(output);
            Ok(())
        })?;
        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session = session;
        }
        Ok(finished.map(|output| {
            let mut tracker = ResourcesTracker::new();
            let status = match crate::agent::sub_agent::SubAgentOutput::from_json(
                &output.render_for_ui(&mut tracker),
            )
            .and_then(|o| o.activity)
            {
                Some(crate::agent::sub_agent::SubAgentActivity::Completed) => {
                    crate::ui::ToolStatus::Success
                }
                _ => crate::ui::ToolStatus::Error,
            };
            crate::ui::ui_events::ToolResultData {
                tool_id: tool_id.to_string(),
                status,
                message: Some(output.status()),
                output: Some(output.render_for_ui(&mut tracker)),
                styled_output: None,
                duration_seconds: None,
                images: Vec::new(),
                output_deferred: false,
            }
        }))
    }

    /// Whether a session (or a sub-agent's transcript) of this id is stored.
    pub fn session_exists(&self, session_id: &str) -> bool {
        self.persistence
            .layout()
            .journal(session_id)
            .is_ok_and(|journal| journal.exists())
    }

    /// Get an active session instance by ID.
    pub fn get_session(&self, session_id: &str) -> Option<&SessionInstance> {
        self.active_sessions.get(session_id)
    }

    /// The UI data of a resident session's tool results, deferring outputs
    /// stored outside the session record (see
    /// [`SessionInstance::convert_tool_executions_to_ui_data`]).
    pub fn tool_results_ui_data(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::ui::ui_events::ToolResultData>> {
        self.active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?
            .convert_tool_executions_to_ui_data(&self.persistence)
    }

    /// Prepare reading the complete UI data of a tool result of a resident
    /// session, to be done without the manager.
    pub fn tool_output_loaders(
        &self,
        session_id: &str,
        tool_ids: &[String],
    ) -> Result<Vec<crate::session::instance::ToolOutputLoader>> {
        let session = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        Ok(tool_ids
            .iter()
            .filter_map(|tool_id| {
                let loader = session.tool_output_loader(&self.persistence, tool_id);
                if loader.is_none() {
                    warn!("No tool execution {tool_id} in {session_id}");
                }
                loader
            })
            .collect())
    }

    /// Get a mutable session instance by ID
    pub fn get_session_mut(&mut self, session_id: &str) -> Option<&mut SessionInstance> {
        self.active_sessions.get_mut(session_id)
    }

    /// Heal a removed model without overwriting a selection made after the
    /// run was reserved, including selections written by another process.
    pub(crate) fn persist_model_fallback(
        &mut self,
        session_id: &str,
        expected_model: &str,
        fallback: &SessionModelConfig,
    ) -> Result<()> {
        let session = self.persistence.update_entry(session_id, |session| {
            if session
                .model_config
                .as_ref()
                .map(|model| model.model_name.as_str())
                == Some(expected_model)
            {
                session.model_config = Some(fallback.clone());
            }
            Ok(())
        })?;
        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session.model_config = session.model_config;
        }
        Ok(())
    }

    /// Get the model config for a session, if any
    pub fn get_session_model_config(&self, session_id: &str) -> Result<Option<SessionModelConfig>> {
        if let Some(instance) = self.active_sessions.get(session_id) {
            Ok(instance.session.model_config.clone())
        } else {
            // Load from persistence
            match self.persistence.load_chat_session_unresolved(session_id)? {
                Some(mut session) => {
                    if let Some(config) = session.model_config.take() {
                        Ok(Some(config))
                    } else {
                        Ok(None)
                    }
                }
                None => Ok(None),
            }
        }
    }

    /// Check whether a session may switch to `model_name`.
    ///
    /// Empty sessions can switch freely. Once a session has messages or tool
    /// executions, switching is allowed only within the same provider API client
    /// family (for example Anthropic direct <-> AI Core Anthropic, or Opus 4.6
    /// <-> Opus 4.7). Cross-family switches are blocked because reasoning and
    /// tool-call history may not be decodable by the new provider.
    pub fn check_model_switch_allowed(
        &self,
        session_id: &str,
        model_name: &str,
    ) -> Result<ModelSwitchCheck> {
        let session = if let Some(instance) = self.active_sessions.get(session_id) {
            instance.session.clone()
        } else {
            self.persistence
                .load_chat_session_unresolved(session_id)?
                .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?
        };

        let new_model_config = SessionModelConfig::new(model_name.to_string());
        Self::check_model_switch_for_session(&session, &new_model_config)
    }

    fn check_model_switch_for_session(
        session: &ChatSession,
        new_model_config: &SessionModelConfig,
    ) -> Result<ModelSwitchCheck> {
        let model_name = new_model_config.model_name.as_str();

        if session
            .model_config
            .as_ref()
            .is_some_and(|current| current.model_name == model_name)
        {
            return Ok(ModelSwitchCheck::allowed(model_name));
        }

        if session.message_count() == 0 && session.tool_executions.is_empty() {
            return Ok(ModelSwitchCheck::allowed(model_name));
        }

        if session.model_config.is_none() {
            return Ok(ModelSwitchCheck::allowed(model_name));
        }

        let config = llm::provider_config::ConfigurationSystem::load()?;
        Self::check_model_switch_for_session_with_config(session, new_model_config, &config)
    }

    fn check_model_switch_for_session_with_config(
        session: &ChatSession,
        new_model_config: &SessionModelConfig,
        config: &llm::provider_config::ConfigurationSystem,
    ) -> Result<ModelSwitchCheck> {
        let model_name = new_model_config.model_name.as_str();
        let Some(current_model_config) = session.model_config.as_ref() else {
            return Ok(ModelSwitchCheck::allowed(model_name));
        };

        let Ok(current_kind) = config.model_api_client_kind(&current_model_config.model_name)
        else {
            // The recorded model no longer exists in the configuration —
            // there is no API-client compatibility left to preserve, and
            // blocking here would pin the session to an unusable model.
            // Any configured model may take over (the escape hatch that
            // lets a session heal after the model selection changed underneath it).
            return Ok(ModelSwitchCheck::allowed(model_name));
        };
        let new_kind = config.model_api_client_kind(model_name).with_context(|| {
            format!("Failed to resolve provider API client for model '{model_name}'")
        })?;

        if current_kind == new_kind {
            Ok(ModelSwitchCheck::allowed(model_name))
        } else {
            Ok(ModelSwitchCheck::blocked(
                model_name,
                format!(
                    "Cannot switch this session from model '{}' ({}) to '{}' ({}). \
                     Model switching after a conversation has started is only allowed between models that use the same provider API client. \
                     Create a new session to use this model.",
                    current_model_config.model_name, current_kind, model_name, new_kind
                ),
            ))
        }
    }

    /// List models that may be selected for this session according to
    /// [`Self::check_model_switch_allowed`].
    pub fn allowed_models_for_session(&self, session_id: &str) -> Result<Vec<String>> {
        let mut models = llm::provider_config::ConfigurationSystem::load()?.list_models();
        models.sort();

        let mut allowed = Vec::new();
        for model in models {
            match self.check_model_switch_allowed(session_id, &model) {
                Ok(check) if check.allowed => allowed.push(model),
                Ok(_) => {}
                Err(e) => {
                    debug!(
                        "Skipping model '{}' for session {} because compatibility check failed: {}",
                        model, session_id, e
                    );
                }
            }
        }
        Ok(allowed)
    }

    /// Update the persisted model config for a session.
    ///
    /// For empty sessions this also updates the locked edit-tool layout from
    /// the selected model's `edit_format`. For non-empty sessions, switching is
    /// allowed only within the same provider API client family.
    pub fn set_session_model_config(
        &mut self,
        session_id: &str,
        model_config: Option<SessionModelConfig>,
    ) -> Result<ModelSwitchOutcome> {
        let use_diff_blocks = self.resolve_use_diff_blocks(model_config.as_ref());
        let session = self.persistence.update_entry(session_id, |session| {
            if let Some(new_config) = model_config.as_ref() {
                let check = Self::check_model_switch_for_session(session, new_config)?;
                if !check.allowed {
                    anyhow::bail!(check.error_message());
                }
            } else if session.message_count() > 0 || !session.tool_executions.is_empty() {
                anyhow::bail!(
                    "Cannot clear the model for a session after a conversation has started."
                );
            }
            if session.message_count() == 0 && session.tool_executions.is_empty() {
                session.config.use_diff_blocks = use_diff_blocks;
            }
            session.model_config = model_config.clone();
            Ok(())
        })?;
        let is_empty = session.message_count() == 0 && session.tool_executions.is_empty();
        let agent_running = self
            .active_sessions
            .get(session_id)
            .is_some_and(|instance| !instance.get_activity_state().is_terminal());

        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session.model_config = model_config;
            if is_empty {
                instance.session.config.use_diff_blocks = session.config.use_diff_blocks;
            }
        }

        let warning = if agent_running {
            Some("Model switch will take effect on the next agent iteration.".to_string())
        } else {
            None
        };

        Ok(ModelSwitchOutcome { warning })
    }

    /// Choose the reasoning effort of a session's next runs (`None`: the
    /// model's default). Returns the updated model config.
    pub fn set_session_effort(
        &mut self,
        session_id: &str,
        effort: Option<Effort>,
    ) -> Result<SessionModelConfig> {
        let fallback = self.default_model_config();
        let session = self.persistence.update_entry(session_id, |session| {
            let model_config = session.model_config.get_or_insert(fallback);
            model_config.effort = effort;
            Ok(())
        })?;
        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session.model_config = session.model_config.clone();
        }
        session
            .model_config
            .context("session has no model config after setting its effort")
    }

    /// Name the session as the user asked. From then on the agent no longer
    /// names it: a running agent's `name_session` calls are refused, and its
    /// checkpoints keep this name.
    pub fn rename_session(&mut self, session_id: &str, name: &str) -> Result<ChatMetadata> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "A session name cannot be empty");
        let session = self.persistence.update_entry(session_id, |session| {
            session.set_name_by_user(name.to_string());
            Ok(())
        })?;
        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session.set_name_by_user(session.name.clone());
            instance
                .name_set_by_user
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let metadata = session.metadata();
        self.events.publish_ui(
            session_id,
            UiEvent::UpdateSessionMetadata {
                metadata: metadata.clone(),
            },
        );
        Ok(metadata)
    }

    pub fn set_session_sandbox_policy(
        &mut self,
        session_id: &str,
        policy: SandboxPolicy,
    ) -> Result<()> {
        self.persistence.update_entry(session_id, |session| {
            session.config.sandbox_policy = policy.clone();
            Ok(())
        })?;

        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session.config.sandbox_policy = policy;
        }

        Ok(())
    }

    /// Set the permission tier for a session. Takes effect on the next
    /// agent run; session-scoped grants are kept.
    pub fn set_session_permission_tier(
        &mut self,
        session_id: &str,
        tier: tools_core::PermissionTier,
    ) -> Result<()> {
        self.persistence.update_entry(session_id, |session| {
            session.config.permission_tier = tier;
            Ok(())
        })?;

        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session.config.permission_tier = tier;
            instance.permissions.tier = tier;
        }

        Ok(())
    }

    /// Switch an MCP server (by config name) on or off for a session, persist
    /// it, update the live instance and remember it for the session's project,
    /// whose next sessions start that way. Returns the recomputed server list
    /// (available servers with their per-session enabled state) for the UI.
    /// Mirrors [`set_session_permission_tier`]; takes effect on the next run
    /// (tools are bound at run start).
    ///
    /// [`set_session_permission_tier`]: Self::set_session_permission_tier
    pub fn set_session_mcp_server_enabled(
        &mut self,
        session_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<Vec<crate::ui::ui_events::McpServerToggle>> {
        use crate::tools::mcp_selection;

        let session = self.persistence.update_entry(session_id, |session| {
            mcp_selection::switch_server(&mut session.config, name, enabled);
            Ok(())
        })?;

        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            mcp_selection::switch_server(&mut instance.session.config, name, enabled);
        }

        if let Err(e) = mcp_selection::remember_for_project(&session.config, name, enabled) {
            warn!("Failed to remember the MCP server choice for the project: {e:#}");
        }
        Ok(mcp_selection::session_mcp_servers(&session.config))
    }

    /// Switch a built-in tool group on or off for a session, like
    /// [`set_session_mcp_server_enabled`]: persisted, applied to the live
    /// instance, remembered for the project, effective on the next run.
    /// Returns the recomputed group list for the UI.
    ///
    /// [`set_session_mcp_server_enabled`]: Self::set_session_mcp_server_enabled
    pub fn set_session_builtin_tool_enabled(
        &mut self,
        session_id: &str,
        id: &str,
        enabled: bool,
    ) -> Result<Vec<crate::ui::ui_events::BuiltinToolToggle>> {
        use crate::tools::builtin_selection;

        let session = self.persistence.update_entry(session_id, |session| {
            builtin_selection::switch_group(&mut session.config, id, enabled);
            Ok(())
        })?;

        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            builtin_selection::switch_group(&mut instance.session.config, id, enabled);
        }

        if let Err(e) = builtin_selection::remember_for_project(&session.config, id, enabled) {
            warn!("Failed to remember the built-in tool choice for the project: {e:#}");
        }
        Ok(builtin_selection::session_builtin_tools(&session.config))
    }

    /// Build the event-stream permission mediator for a session, used by the
    /// `SessionService`-driven frontends (GPUI, terminal). ACP supplies its
    /// own protocol-level mediator instead.
    pub fn permission_mediator(&self, session_id: &str) -> Result<Arc<dyn PermissionMediator>> {
        let instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        Ok(Arc::new(
            crate::session::permissions::SessionPermissionMediator::new(
                session_id.to_string(),
                self.events.clone(),
                instance.pending_permission_requests.clone(),
                self.permission_timeout,
            ),
        ))
    }

    /// Feed the user's answers back to a pending `ask_question` request.
    /// Returns false when the request is unknown (already settled).
    pub fn resolve_question_request(
        &self,
        session_id: &str,
        request_id: &str,
        outcome: crate::session::questions::QuestionOutcome,
    ) -> Result<bool> {
        let instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        Ok(instance.pending_questions.resolve(request_id, outcome))
    }

    /// Feed a user's decision back to a pending permission request.
    /// Returns false when the request is unknown (already settled).
    pub fn resolve_permission_request(
        &self,
        session_id: &str,
        request_id: &str,
        decision: tools_core::PermissionDecision,
    ) -> Result<bool> {
        let instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        Ok(instance
            .pending_permission_requests
            .resolve(request_id, decision))
    }

    /// Set the worktree path and branch for a session.
    ///
    /// When a worktree is set, the agent operates in the worktree directory
    /// instead of the original project path. The sandbox context is updated
    /// to allow access to the new path.
    pub fn set_session_worktree(
        &mut self,
        session_id: &str,
        worktree_path: Option<PathBuf>,
        branch: Option<String>,
    ) -> Result<()> {
        self.persistence.update_entry(session_id, |session| {
            session.config.worktree_path = worktree_path.clone();
            session.config.branch = branch.clone();
            Ok(())
        })?;

        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session.config.worktree_path = worktree_path.clone();
            instance.session.config.branch = branch;

            // Register the worktree path as a sandbox root so file
            // operations and commands are allowed there.
            if let Some(path) = &worktree_path {
                let _ = instance.sandbox_context.register_root(path);
            }
        }

        Ok(())
    }

    // ── Lifecycle ────────────────────────────────────────────────────────

    /// Every session's lifecycle record (visits, settlement). Sessions
    /// absent from the map have the default record.
    pub fn session_lifecycles(
        &self,
    ) -> Result<HashMap<String, crate::session::lifecycle::SessionLifecycle>> {
        self.persistence.load_lifecycles()
    }

    /// Change a session's lifecycle record and tell every view about it.
    pub fn update_session_lifecycle(
        &self,
        session_id: &str,
        update: impl FnOnce(&mut crate::session::lifecycle::SessionLifecycle),
    ) -> Result<crate::session::lifecycle::SessionLifecycle> {
        let lifecycle = self.persistence.update_lifecycle(session_id, update)?;
        self.events.publish_ui(
            session_id,
            UiEvent::UpdateSessionLifecycle {
                session_id: session_id.to_string(),
                lifecycle: lifecycle.clone(),
            },
        );
        Ok(lifecycle)
    }

    /// Apply the settlement rules that need no lookup — inactivity, and a
    /// pull request already known to be merged — to every candidate in one
    /// write, then ask the views to reload their list. Run before the first
    /// listing so a long-unused store does not paint a thousand rows that
    /// settle one by one; the sweep calls it again every round.
    pub fn settle_inactive(
        &self,
        config: &crate::session::lifecycle::LifecycleConfig,
        now: std::time::SystemTime,
    ) -> Result<Vec<(String, crate::session::lifecycle::SettledReason)>> {
        use crate::session::lifecycle::{SettledReason, SettlementCandidate, auto_settlement};
        let mut decisions: HashMap<String, (SettledReason, std::time::SystemTime)> = HashMap::new();
        for candidate in self.settlement_candidates()? {
            let reason = auto_settlement(
                SettlementCandidate {
                    lifecycle: &candidate.lifecycle,
                    updated_at: candidate.updated_at,
                    busy: candidate.busy,
                    branch_merged: candidate.lifecycle.pull_request_merged(),
                },
                now,
                config,
            );
            if let Some(reason) = reason {
                // Inactive work ended when it was last touched; a merge
                // settles it now.
                let at = match reason {
                    SettledReason::Inactivity => candidate.updated_at,
                    _ => now,
                };
                decisions.insert(candidate.session_id, (reason, at));
            }
        }
        if decisions.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = decisions.keys().cloned().collect();
        let changed = self.persistence.update_lifecycles(&ids, |id, lifecycle| {
            let (reason, at) = decisions[id];
            lifecycle.settle(reason, at);
        })?;
        if !changed.is_empty() {
            self.events.publish_app(UiEvent::RefreshChatList);
        }
        Ok(changed
            .into_iter()
            .map(|(id, _)| (id.clone(), decisions[&id].0))
            .collect())
    }

    /// Remember the branch a session works on when it has none yet: the
    /// branch checked out in its project after a run, unless that is the
    /// base branch. Sessions switched to a worktree already carry theirs.
    /// Returns the repository root and branch to look a pull request up for.
    pub fn record_observed_branch(
        &mut self,
        session_id: &str,
    ) -> Result<Option<(PathBuf, String)>> {
        let Some(instance) = self.active_sessions.get(session_id) else {
            return Ok(None);
        };
        let Some(path) = instance.session.config.effective_project_path().cloned() else {
            return Ok(None);
        };
        let Ok(repo) = git::GitRepository::open(&path) else {
            return Ok(None);
        };
        let root = repo.workdir().to_path_buf();
        if let Some(branch) = &instance.session.config.branch {
            return Ok(Some((root, branch.clone())));
        }
        let Some(branch) = repo.current_branch() else {
            return Ok(None);
        };
        if repo
            .default_base_branch()
            .is_some_and(|base| crate::session::lifecycle::is_base_branch(&branch, &base))
        {
            return Ok(None);
        }
        let session = self.persistence.update_entry(session_id, |session| {
            if session.config.branch.is_none() {
                session.config.branch = Some(branch.clone());
            }
            Ok(())
        })?;
        if let Some(instance) = self.active_sessions.get_mut(session_id) {
            instance.session.config.branch = session.config.branch.clone();
        }
        self.events.publish_ui(
            session_id,
            UiEvent::UpdateSessionMetadata {
                metadata: session.metadata(),
            },
        );
        Ok(Some((root, branch)))
    }

    /// The unsettled sessions, with what the automatic settlement rules need
    /// to know about each. A session is busy while an agent runs it here or
    /// in another process. The repository root is resolved only for sessions
    /// on a branch, since only those face the merge rule.
    pub fn settlement_candidates(&self) -> Result<Vec<crate::session::lifecycle::SettlementInput>> {
        let lifecycles = self.persistence.load_lifecycles()?;
        let mut candidates = Vec::new();
        for metadata in self.persistence.list_chat_sessions()? {
            let lifecycle = lifecycles.get(&metadata.id).cloned().unwrap_or_default();
            if lifecycle.is_settled() {
                continue;
            }
            let running_here = self
                .active_sessions
                .get(&metadata.id)
                .is_some_and(|instance| !instance.get_activity_state().is_terminal());
            // A wakeup still to fire or a running monitor continues the
            // session.
            let wakeup_armed = self
                .wakeup_handle
                .as_ref()
                .is_some_and(|handle| !handle.armed(&metadata.id).is_empty());
            let monitored = self
                .monitor_handle
                .as_ref()
                .is_some_and(|handle| !handle.active(&metadata.id).is_empty());
            let busy = running_here
                || wakeup_armed
                || monitored
                || self.is_agent_locked_externally(&metadata.id);
            let repo_root = metadata
                .branch
                .as_ref()
                .and_then(|_| self.resolve_project_path(&metadata.initial_project));
            candidates.push(crate::session::lifecycle::SettlementInput {
                session_id: metadata.id,
                updated_at: metadata.updated_at,
                lifecycle,
                busy,
                branch: metadata.branch,
                repo_root,
            });
        }
        Ok(candidates)
    }

    /// Resolve a project name to its filesystem path.
    ///
    /// Checks `projects.json` first.  If the name isn't a persisted project,
    /// scans all persisted sessions for one whose `initial_project` matches
    /// and returns its `init_path`.  Returns `None` when the path cannot be
    /// determined.
    pub fn resolve_project_path(&self, project_name: &str) -> Option<PathBuf> {
        // 1. Check persisted projects
        if let Ok(projects) = crate::config::load_projects()
            && let Some(project) = projects.get(project_name)
        {
            return Some(project.path.clone());
        }

        // 2. Scan active sessions
        for instance in self.active_sessions.values() {
            if instance.session.initial_project() == project_name
                && let Some(path) = instance.session.config.effective_project_path()
            {
                return Some(path.clone());
            }
        }

        // 3. Scan persisted sessions
        if let Ok(metadata_list) = self.persistence.list_chat_sessions() {
            for meta in &metadata_list {
                if meta.initial_project == project_name
                    && let Ok(Some(session)) =
                        self.persistence.load_chat_session_unresolved(&meta.id)
                    && let Some(path) = session.config.effective_project_path()
                {
                    return Some(path.clone());
                }
            }
        }

        None
    }

    /// Check whether a session's agent lock is held by another process.
    ///
    /// Returns `true` if an external process is running an agent for this
    /// session. Used by the UI to decide whether to disable the message input.
    pub fn is_agent_locked_externally(&self, session_id: &str) -> bool {
        // If *we* have the session in our active_sessions with a running task,
        // the lock is ours, not external.
        if let Some(instance) = self.active_sessions.get(session_id)
            && !instance.get_activity_state().is_terminal()
        {
            return false; // Our own agent holds the lock
        }

        let Ok(lock_path) = self.persistence.layout().agent_lock(session_id) else {
            return false;
        };
        file_utils::is_agent_locked(&lock_path)
    }

    /// Get the latest session ID for auto-resuming
    pub fn get_latest_session_id(&self) -> Result<Option<String>> {
        self.persistence.get_latest_session_id()
    }

    /// Get metadata for a specific session
    pub fn get_session_metadata(&self, session_id: &str) -> Result<Option<ChatMetadata>> {
        self.persistence.get_chat_session_metadata(session_id)
    }

    /// Record a skill activation (deduped) so compaction can remind the
    /// model if the injected body is summarised away.
    pub fn activate_session_skill(&mut self, session_id: &str, name: &str) -> Result<()> {
        let session = self.persistence.update_entry(session_id, |session| {
            if !session.active_skills.iter().any(|s| s == name) {
                session.active_skills.push(name.to_string());
            }
            Ok(())
        })?;
        self.replace_instance_session(session);
        Ok(())
    }

    /// Switch the active path of a session to a sibling branch.
    pub fn switch_session_branch(
        &mut self,
        session_id: &str,
        new_node_id: crate::persistence::NodeId,
    ) -> Result<()> {
        let session = self
            .persistence
            .update_entry(session_id, |session| session.switch_branch(new_node_id))?;
        self.replace_instance_session(session);
        Ok(())
    }

    /// Bring the active instance, if any, up to the entry just stored.
    fn replace_instance_session(&mut self, session: ChatSession) {
        if let Some(instance) = self.active_sessions.get_mut(&session.id) {
            instance.session = session;
        }
    }

    /// Merge a running agent's checkpoint into the stored session. Only the
    /// conversation delta and run-owned fields are written; settings changed
    /// meanwhile, by this or another process, stay untouched.
    pub fn commit_checkpoint(&mut self, checkpoint: SessionCheckpoint<'_>) -> Result<()> {
        let metadata = self.persistence.commit_checkpoint(&checkpoint)?;

        // A run commits through a manager of its own that holds no active
        // instance, so the notification must not depend on one.
        self.events.publish_ui(
            checkpoint.session_id,
            UiEvent::UpdateSessionMetadata { metadata },
        );
        Ok(())
    }

    /// Get the current context size for the active session
    /// Returns the input tokens + cache reads from the most recent assistant message
    pub fn get_current_context_size(&self) -> u32 {
        if let Some(session_id) = &self.active_session_id
            && let Some(session_instance) = self.active_sessions.get(session_id)
        {
            return session_instance.get_current_context_size();
        }
        0
    }

    /// Calculate total usage for the active session
    pub fn get_total_session_usage(&self) -> llm::Usage {
        if let Some(session_id) = &self.active_session_id
            && let Some(session_instance) = self.active_sessions.get(session_id)
        {
            return session_instance.calculate_total_usage();
        }
        llm::Usage::zero()
    }

    /// Get usage data for a specific session
    pub fn get_session_usage(&self, session_id: &str) -> Option<(u32, llm::Usage)> {
        if let Some(session_instance) = self.active_sessions.get(session_id) {
            let context_size = session_instance.get_current_context_size();
            let total_usage = session_instance.calculate_total_usage();
            Some((context_size, total_usage))
        } else {
            None
        }
    }

    /// Queue a text-only user message for a running agent session
    pub fn queue_user_message(&mut self, session_id: &str, message: String) -> Result<bool> {
        self.queue_user_message_while_running(
            session_id,
            vec![ContentBlock::Text {
                text: message,
                phase: None,
                start_time: None,
                end_time: None,
            }],
        )
    }

    /// Check for completed agent tasks and handle their results
    /// This should be called periodically to catch agent failures
    pub async fn check_completed_tasks(&mut self) -> Result<()> {
        let mut completed_sessions = Vec::new();

        // Check all active sessions for completed tasks
        for (session_id, session_instance) in &mut self.active_sessions {
            if let Some(ref mut task_handle) = session_instance.task_handle {
                // Check if the task is finished (non-blocking)
                if task_handle.is_finished() {
                    // Task is complete, get the result
                    match task_handle.await {
                        Ok(Ok(())) => {
                            debug!(
                                "Agent task completed successfully for session {}",
                                session_id
                            );
                        }
                        Ok(Err(e)) => {
                            error!("Agent task failed for session {}: {}", session_id, e);
                            // Log the full error chain for debugging
                            debug!("Agent error chain for session {}: {:?}", session_id, e);
                            // Note: Error display is handled in the agent task itself
                        }
                        Err(join_error) => {
                            if join_error.is_cancelled() {
                                debug!("Agent task was cancelled for session {}", session_id);
                            } else if join_error.is_panic() {
                                error!(
                                    "Agent task panicked for session {}: {:?}",
                                    session_id, join_error
                                );
                            } else {
                                error!(
                                    "Agent task join error for session {}: {}",
                                    session_id, join_error
                                );
                            }
                        }
                    }
                    completed_sessions.push(session_id.clone());
                }
            }
        }

        // Clear task handles for completed sessions
        for session_id in completed_sessions {
            if let Some(session_instance) = self.active_sessions.get_mut(&session_id) {
                session_instance.task_handle = None;
            }
        }

        Ok(())
    }

    /// Queue structured content (text + attachments) if an agent runs in the
    /// session, appended to what is already pending. Returns `false` for an
    /// idle session, which the caller starts a turn in instead.
    ///
    /// Like [`Self::queue_notification_while_running`], the state is read
    /// under the pending message's lock, which a run holds while it checks
    /// for leftovers and goes idle.
    pub fn queue_user_message_while_running(
        &self,
        session_id: &str,
        content_blocks: Vec<ContentBlock>,
    ) -> Result<bool> {
        let session_instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;

        let mut pending = session_instance.pending_message.lock().unwrap();
        if session_instance.get_activity_state().is_terminal() {
            return Ok(false);
        }
        match pending.as_mut() {
            Some(existing) => {
                // Append new content blocks to existing pending blocks
                existing.extend(content_blocks);
            }
            None => {
                *pending = Some(content_blocks);
            }
        }

        Ok(true)
    }

    /// Drop the queued notifications whose text `stale` matches; the others
    /// stay in order.
    pub fn withdraw_notifications(
        &self,
        session_id: &str,
        stale: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let session_instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;

        let mut pending = session_instance.pending_notifications.lock().unwrap();
        if let Some(blocks) = pending.as_mut() {
            blocks.retain(|block| !matches!(block, ContentBlock::Text { text, .. } if stale(text)));
            // An empty queue would still count as something to answer.
            if blocks.is_empty() {
                *pending = None;
            }
        }
        Ok(())
    }

    /// Queue a background notification if an agent runs in the session; it
    /// joins the notifications already waiting, apart from the user's
    /// pending message. Returns `false` for an idle session, which the
    /// caller starts a turn in instead.
    ///
    /// The queue's lock is held while the state is read: a run ends by
    /// checking the queue and going idle under the same lock, so a
    /// notification is either queued for it to answer or finds the session
    /// idle.
    pub fn queue_notification_while_running(
        &self,
        session_id: &str,
        message: &str,
    ) -> Result<bool> {
        let session_instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;

        let mut pending = session_instance.pending_notifications.lock().unwrap();
        if session_instance.get_activity_state().is_terminal() {
            return Ok(false);
        }
        pending
            .get_or_insert_with(Vec::new)
            .push(ContentBlock::new_text(message));
        Ok(true)
    }

    /// Let a `/new` or `/handoff` wait for the session's run to end. Returns
    /// `false` for an idle session, which the caller starts the command in
    /// instead.
    ///
    /// Like [`Self::queue_user_message_while_running`], the state is read
    /// under the slot's lock, which a run holds while it goes idle: the
    /// command either waits for the run or finds the session idle.
    pub(crate) fn queue_command_while_running(
        &self,
        session_id: &str,
        command: crate::session::new_context::WaitingCommand,
    ) -> Result<bool> {
        let session_instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;

        let mut waiting = session_instance.waiting_command.lock().unwrap();
        if session_instance.get_activity_state().is_terminal() {
            return Ok(false);
        }
        anyhow::ensure!(
            waiting.is_none(),
            "A /new or /handoff already waits for the agent to finish"
        );
        *waiting = Some(command);
        Ok(true)
    }

    /// Take what the user queued out of the queue for editing: the pending
    /// message and a waiting `/new` or `/handoff`. Returns their text.
    pub fn request_pending_message_for_edit(&mut self, session_id: &str) -> Result<Option<String>> {
        let session_instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;

        let taken = crate::session::instance::pending_summary(
            &session_instance.pending_message,
            &session_instance.waiting_command,
        );
        session_instance.pending_message.lock().unwrap().take();
        // Dropped unsettled: the command will not start.
        session_instance.waiting_command.lock().unwrap().take();
        Ok(taken)
    }

    /// What the user has queued, as frontends show it, without taking it.
    pub fn get_pending_message(&self, session_id: &str) -> Result<Option<String>> {
        let session_instance = self
            .active_sessions
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;

        Ok(session_instance.pending_summary())
    }
}

/// Await one step of an agent run, turning a panic into an error, so the
/// cleanup after it still runs: without this, a panic would leave the
/// session stuck in the AgentRunning state.
async fn guarded_run(session_id: &str, run: impl Future<Output = Result<bool>>) -> Result<bool> {
    use futures::FutureExt;
    match std::panic::AssertUnwindSafe(run).catch_unwind().await {
        Ok(result) => result,
        Err(panic_payload) => {
            let panic_msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown panic".to_string()
            };
            error!("Agent task panicked for session {session_id}: {panic_msg}");
            Err(anyhow::anyhow!("Agent panicked: {}", panic_msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::{MessageNode, NodeId};
    use std::collections::HashMap;
    use std::time::SystemTime;
    use tempfile::TempDir;

    fn temp_persistence() -> (FileSessionPersistence, TempDir) {
        let dir = TempDir::new().expect("temp dir");
        let persistence = FileSessionPersistence::new_with_root_dir(dir.path().to_path_buf());
        (persistence, dir)
    }

    /// Commit `messages` as a linear conversation, the way a run's first
    /// checkpoints would.
    fn commit_messages(manager: &mut SessionManager, session_id: &str, messages: Vec<Message>) {
        let nodes: Vec<MessageNode> = messages
            .into_iter()
            .enumerate()
            .map(|(index, message)| MessageNode {
                id: index as NodeId + 1,
                message,
                parent_id: (index > 0).then_some(index as NodeId),
                created_at: SystemTime::now(),
                extension: None,
            })
            .collect();
        let changed_nodes: Vec<&MessageNode> = nodes.iter().collect();
        let active_path: Vec<NodeId> = nodes.iter().map(|node| node.id).collect();
        manager
            .commit_checkpoint(SessionCheckpoint {
                session_id,
                name: "run",
                changed_nodes: &changed_nodes,
                active_path: &active_path,
                next_node_id: nodes.len() as NodeId + 1,
                changed_executions: Vec::new(),
                plan: &crate::types::PlanState::default(),
                active_skills: &[],
                next_request_id: 1,
                withheld_tools: &Default::default(),
                blocked_tool_results: &Default::default(),
            })
            .unwrap();
    }

    fn build_manager(force_diff: bool) -> (SessionManager, TempDir) {
        let (persistence, dir) = temp_persistence();
        let template = SessionConfig {
            use_diff_blocks: force_diff,
            ..SessionConfig::default()
        };
        let manager = SessionManager::new(
            persistence,
            template,
            "test-model".to_string(),
            crate::tools::test_registry(),
            crate::session::event_stream::EventStream::new(),
        );
        (manager, dir)
    }

    #[test]
    fn new_sessions_follow_the_looked_up_default_model() {
        let (mut manager, _dir) = build_manager(false);
        let current = Arc::new(std::sync::Mutex::new(None::<String>));
        let lookup_value = current.clone();
        manager.set_default_model_lookup(Arc::new(move || lookup_value.lock().unwrap().clone()));

        // Nothing configured: the startup model.
        let first = manager.create_session(None).unwrap();
        // Changed while running: the next session starts with it.
        *current.lock().unwrap() = Some("other-model".to_string());
        let second = manager.create_session(None).unwrap();

        let model = |id: &str| {
            manager
                .get_session_model_config(id)
                .unwrap()
                .unwrap()
                .model_name
        };
        assert_eq!(model(&first), "test-model");
        assert_eq!(model(&second), "other-model");
    }

    /// A run commits through its own manager, which never loads the session
    /// as an active instance. Frontends still need the fresh usage numbers.
    #[tokio::test]
    async fn checkpoint_publishes_metadata_without_active_instance() {
        let (mut owner, dir) = build_manager(false);
        let id = owner.create_session(None).unwrap();

        let events = crate::session::event_stream::EventStream::new();
        let mut subscription = events.subscribe();
        let mut run_manager = SessionManager::new(
            FileSessionPersistence::new_with_root_dir(dir.path().to_path_buf()),
            SessionConfig::default(),
            "test-model".into(),
            crate::tools::test_registry(),
            events,
        );
        let usage = llm::Usage {
            input_tokens: 10,
            output_tokens: 20,
            cache_creation_input_tokens: 30,
            cache_read_input_tokens: 40,
        };
        commit_messages(
            &mut run_manager,
            &id,
            vec![
                Message::new_user("task"),
                Message::new_assistant("done").with_usage(usage.clone()),
                // Its stream was cut short before any usage arrived.
                Message::new_user("more"),
                Message::new_assistant("stopped").with_usage(llm::Usage::zero()),
            ],
        );

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), subscription.recv())
            .await
            .expect("checkpoint published no event")
            .unwrap();
        assert_eq!(event.session_id.as_deref(), Some(id.as_str()));
        match event.payload {
            crate::session::EventPayload::Ui(UiEvent::UpdateSessionMetadata { metadata }) => {
                assert_eq!(metadata.id, id);
                assert_eq!(metadata.last_usage, usage);
                assert_eq!(metadata.total_usage, usage);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    /// A rename reaches a running agent through the instance's shared flag,
    /// and the run's later checkpoints keep the user's name.
    #[tokio::test]
    async fn a_rename_outlasts_the_checkpoints_of_a_running_agent() {
        let (mut owner, dir) = build_manager(false);
        let id = owner.create_session(None).unwrap();
        let flag = owner.active_sessions[&id].name_set_by_user.clone();
        let mut subscription = owner.events.subscribe();

        assert!(owner.rename_session(&id, "   ").is_err());
        let metadata = owner.rename_session(&id, "  Chosen name ").unwrap();
        assert_eq!(metadata.name, "Chosen name");
        assert!(flag.load(std::sync::atomic::Ordering::Acquire));
        match subscription.recv().await.unwrap().payload {
            crate::session::EventPayload::Ui(UiEvent::UpdateSessionMetadata { metadata }) => {
                assert_eq!(metadata.name, "Chosen name");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let mut run_manager = SessionManager::new(
            FileSessionPersistence::new_with_root_dir(dir.path().to_path_buf()),
            SessionConfig::default(),
            "test-model".into(),
            crate::tools::test_registry(),
            crate::session::event_stream::EventStream::new(),
        );
        commit_messages(&mut run_manager, &id, vec![Message::new_user("task")]);
        let stored = owner.persistence.load_chat_session(&id).unwrap().unwrap();
        assert_eq!(stored.name, "Chosen name");
        assert!(stored.name_set_by_user);
    }

    /// A run commits through a manager of its own, so the owner's instance
    /// lags behind the stored entry. Session-level writes must build on the
    /// stored entry, not replace it with that stale copy.
    fn owner_with_stale_instance() -> (SessionManager, String, TempDir) {
        let (mut owner, dir) = build_manager(false);
        let id = owner.create_session(None).unwrap();
        let mut run_manager = SessionManager::new(
            FileSessionPersistence::new_with_root_dir(dir.path().to_path_buf()),
            SessionConfig::default(),
            "test-model".into(),
            crate::tools::test_registry(),
            crate::session::event_stream::EventStream::new(),
        );
        commit_messages(
            &mut run_manager,
            &id,
            vec![Message::new_user("task"), Message::new_assistant("done")],
        );
        (owner, id, dir)
    }

    #[test]
    fn adding_a_user_message_appends_to_messages_the_instance_has_not_seen() {
        let (mut owner, id, _dir) = owner_with_stale_instance();

        let node_id = owner
            .add_user_message(&id, vec![llm::ContentBlock::new_text("next")], None)
            .unwrap();

        let stored = owner.persistence.load_chat_session(&id).unwrap().unwrap();
        assert_eq!(stored.active_path, vec![1, 2, node_id]);
        let instance = owner.get_session(&id).unwrap();
        assert_eq!(instance.session.active_path, stored.active_path);
        assert_eq!(instance.last_ui_synced_path, stored.active_path);
    }

    #[test]
    fn activating_a_skill_keeps_messages_the_instance_has_not_seen() {
        let (mut owner, id, _dir) = owner_with_stale_instance();

        owner.activate_session_skill(&id, "review").unwrap();

        let stored = owner.persistence.load_chat_session(&id).unwrap().unwrap();
        assert_eq!(stored.active_skills, vec!["review".to_string()]);
        assert_eq!(stored.get_active_messages().len(), 2);
        let instance = owner.get_session(&id).unwrap();
        assert_eq!(instance.session.get_active_messages().len(), 2);

        // Activating twice records the skill once.
        owner.activate_session_skill(&id, "review").unwrap();
        let stored = owner.persistence.load_chat_session(&id).unwrap().unwrap();
        assert_eq!(stored.active_skills, vec!["review".to_string()]);
    }

    #[test]
    fn switching_branch_keeps_messages_the_instance_has_not_seen() {
        let (mut owner, id, _dir) = owner_with_stale_instance();

        owner.switch_session_branch(&id, 1).unwrap();

        let stored = owner.persistence.load_chat_session(&id).unwrap().unwrap();
        assert_eq!(stored.active_path, vec![1, 2]);
        assert_eq!(stored.message_count(), 2);
        let instance = owner.get_session(&id).unwrap();
        assert_eq!(instance.session.active_path, vec![1, 2]);
    }

    #[test]
    fn new_sessions_record_the_state_of_every_mcp_server() {
        let config_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            config_dir.path().join("mcp-servers.json"),
            r#"{ "servers": {
                "on": { "command": "a" },
                "quiet": { "command": "b", "off_in_new_sessions": true }
            } }"#,
        )
        .unwrap();
        temp_env::with_var("CODE_ASSISTANT_CONFIG_DIR", Some(config_dir.path()), || {
            let (mut manager, _dir) = build_manager(false);
            let id = manager.create_session(None).unwrap();
            let config = &manager.get_session(&id).unwrap().session.config;
            assert_eq!(config.enabled_mcp_servers, vec!["on".to_string()]);
            assert_eq!(config.disabled_mcp_servers, vec!["quiet".to_string()]);
        });
    }

    #[test]
    fn a_switched_mcp_server_carries_over_to_the_projects_next_session() {
        let config_dir = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            config_dir.path().join("mcp-servers.json"),
            r#"{ "servers": { "jira": { "command": "a" } } }"#,
        )
        .unwrap();
        temp_env::with_var("CODE_ASSISTANT_CONFIG_DIR", Some(config_dir.path()), || {
            let (persistence, _dir) = temp_persistence();
            let mut manager = SessionManager::new(
                persistence,
                SessionConfig::default(),
                "test-model".to_string(),
                crate::tools::test_registry(),
                crate::session::event_stream::EventStream::new(),
            );
            let in_project = |manager: &mut SessionManager| {
                let config = manager.new_session_config(Some(project.path().to_path_buf()));
                manager
                    .create_session_with_config(None, Some(config), None)
                    .unwrap()
            };

            let first = in_project(&mut manager);
            let servers = manager
                .set_session_mcp_server_enabled(&first, "jira", false)
                .unwrap();
            assert!(!servers[0].enabled);
            let second = in_project(&mut manager);

            let config = &manager.get_session(&second).unwrap().session.config;
            assert_eq!(config.disabled_mcp_servers, vec!["jira".to_string()]);
        });
    }

    #[test]
    fn a_switched_builtin_tool_group_carries_over_to_the_projects_next_session() {
        let config_dir = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        temp_env::with_var("CODE_ASSISTANT_CONFIG_DIR", Some(config_dir.path()), || {
            let (persistence, _dir) = temp_persistence();
            let mut manager = SessionManager::new(
                persistence,
                SessionConfig::default(),
                "test-model".to_string(),
                crate::tools::test_registry(),
                crate::session::event_stream::EventStream::new(),
            );
            let in_project = |manager: &mut SessionManager| {
                let config = manager.new_session_config(Some(project.path().to_path_buf()));
                manager
                    .create_session_with_config(None, Some(config), None)
                    .unwrap()
            };

            let first = in_project(&mut manager);
            let groups = manager
                .set_session_builtin_tool_enabled(&first, "browser", false)
                .unwrap();
            assert!(groups.iter().any(|g| g.id == "browser" && !g.enabled));
            let second = in_project(&mut manager);

            let config = &manager.get_session(&second).unwrap().session.config;
            assert_eq!(config.disabled_builtin_tools, vec!["browser".to_string()]);
            assert_eq!(
                crate::tools::builtin_selection::session_excluded_capabilities(config),
                vec!["toolset:browser".to_string()]
            );
        });
    }

    #[test]
    fn checkpoint_preserves_all_session_settings_after_external_changes() {
        let (mut manager, dir) = build_manager(false);
        let id = manager.create_session(None).unwrap();
        commit_messages(&mut manager, &id, vec![Message::new_user("task")]);
        // Another manager owns the settings, independently of the run's manager.
        let mut settings = SessionManager::new(
            FileSessionPersistence::new_with_root_dir(dir.path().to_path_buf()),
            SessionConfig::default(),
            "test-model".into(),
            crate::tools::test_registry(),
            crate::session::event_stream::EventStream::new(),
        );
        settings
            .set_session_permission_tier(&id, tools_core::PermissionTier::AllTools)
            .unwrap();
        settings
            .set_session_sandbox_policy(&id, SandboxPolicy::ReadOnly)
            .unwrap();
        settings
            .set_session_worktree(
                &id,
                Some(dir.path().join("worktree")),
                Some("new-branch".into()),
            )
            .unwrap();
        settings
            .set_session_mcp_server_enabled(&id, "disabled-server", false)
            .unwrap();
        let mut expected = settings
            .persistence
            .load_chat_session(&id)
            .unwrap()
            .unwrap();
        expected.config.init_path = Some(dir.path().join("project"));
        expected.config.initial_project = "session-owned-project".into();
        expected.config.tool_syntax = crate::types::ToolSyntax::Caret;
        expected.config.use_diff_blocks = true;
        expected.model_config = Some(SessionModelConfig::new("new-model".into()));
        expected.plan_collapsed = true;
        settings
            .persistence
            .update_entry(&id, |stored| {
                *stored = expected.clone();
                Ok(())
            })
            .unwrap();

        commit_messages(&mut manager, &id, vec![Message::new_user("task")]);
        let saved = manager.persistence.load_chat_session(&id).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&saved.config).unwrap(),
            serde_json::to_value(&expected.config).unwrap()
        );
        assert_eq!(saved.model_config.as_ref().unwrap().model_name, "new-model");
        assert!(saved.plan_collapsed);
        assert_eq!(saved.get_active_messages().len(), 1);
    }

    #[test]
    fn checkpoint_settings_wait_for_entry_lock_and_read_latest_conversation() {
        use std::sync::mpsc;
        use std::time::Duration;
        let (mut manager, _dir) = build_manager(false);
        let id = manager.create_session(None).unwrap();
        let lock_path = manager.persistence.layout().entry_lock(&id).unwrap();
        let lock = file_utils::lock_exclusive(&lock_path).unwrap();
        let mut latest = manager.persistence.load_chat_session(&id).unwrap().unwrap();
        let persistence = manager.persistence.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker_id = id.clone();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            manager
                .set_session_permission_tier(&worker_id, tools_core::PermissionTier::AllTools)
                .unwrap();
            done_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        let blocked = done_rx.recv_timeout(Duration::from_millis(200)).is_err();
        // The holder of the entry lock writes a newer conversation before releasing it.
        latest.add_message(Message::new_user("arrived during settings update"));
        persistence.overwrite_journal_unlocked(&latest).unwrap();
        drop(lock);
        worker.join().unwrap();
        assert!(
            blocked,
            "settings must hold the entry lock across load and save"
        );
        let saved = persistence.load_chat_session(&id).unwrap().unwrap();
        assert_eq!(saved.get_active_messages().len(), 1);
        assert_eq!(
            saved.config.permission_tier,
            tools_core::PermissionTier::AllTools
        );
    }

    #[test]
    fn checkpoint_project_initialization_is_session_owned_and_stable() {
        let (mut manager, _dir) = build_manager(false);
        let config = SessionConfig {
            init_path: Some(PathBuf::from("./project")),
            ..Default::default()
        };
        let id = manager
            .create_session_with_config(None, Some(config.clone()), None)
            .unwrap();
        let projects = crate::mocks::MockProjectManager::new();
        manager.initialize_session_project(&id, &projects).unwrap();
        let initialized = manager.persistence.load_chat_session(&id).unwrap().unwrap();
        assert!(!initialized.config.initial_project.is_empty());
        manager
            .set_session_worktree(
                &id,
                Some(PathBuf::from("./worktree")),
                Some("branch".into()),
            )
            .unwrap();
        manager.initialize_session_project(&id, &projects).unwrap();
        commit_messages(&mut manager, &id, vec![Message::new_user("task")]);
        let saved = manager.persistence.load_chat_session(&id).unwrap().unwrap();
        assert_eq!(
            saved.config.initial_project,
            initialized.config.initial_project
        );
        assert_eq!(
            saved.config.worktree_path,
            Some(PathBuf::from("./worktree"))
        );
    }

    #[test]
    fn checkpoint_keeps_branches_and_execution_records_not_loaded_by_run() {
        let (mut manager, _dir) = build_manager(false);
        let id = manager.create_session(None).unwrap();
        commit_messages(&mut manager, &id, vec![Message::new_user("task")]);
        let mut session = manager.persistence.load_chat_session(&id).unwrap().unwrap();
        let branch = session.add_message(Message::new_assistant("another branch"));
        session.message_nodes.get_mut(&branch).unwrap().extension =
            Some(serde_json::json!({"snapshot": true}));
        session.tool_executions.push(
            agent_core::types::ToolExecution::create_parse_error(
                "unavailable-tool".into(),
                "retained evidence".into(),
            )
            .serialize()
            .unwrap(),
        );
        manager
            .persistence
            .update_entry(&id, |stored| {
                *stored = session.clone();
                Ok(())
            })
            .unwrap();
        commit_messages(&mut manager, &id, vec![Message::new_user("task")]);
        let saved = manager.persistence.load_chat_session(&id).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&saved.message_nodes[&branch]).unwrap(),
            serde_json::to_value(&session.message_nodes[&branch]).unwrap()
        );
        assert_eq!(saved.next_node_id, session.next_node_id);
        assert_eq!(
            serde_json::to_value(&saved.tool_executions).unwrap(),
            serde_json::to_value(&session.tool_executions).unwrap()
        );
    }

    fn provider_config(
        provider: &str,
        config: serde_json::Value,
    ) -> llm::provider_config::ProviderConfig {
        llm::provider_config::ProviderConfig {
            label: provider.to_string(),
            provider: provider.to_string(),
            config,
        }
    }

    fn model_config(provider: &str, id: &str) -> llm::provider_config::ModelConfig {
        llm::provider_config::ModelConfig::new(provider, id)
    }

    fn model_switch_test_config() -> llm::provider_config::ConfigurationSystem {
        llm::provider_config::ConfigurationSystem {
            providers: HashMap::from([
                (
                    "anthropic-direct".to_string(),
                    provider_config("anthropic", serde_json::json!({})),
                ),
                (
                    "openai-responses".to_string(),
                    provider_config("openai-responses", serde_json::json!({})),
                ),
                (
                    "aicore".to_string(),
                    provider_config(
                        "ai-core",
                        serde_json::json!({
                            "models": {
                                "claude-aicore-id": "anthropic-deployment",
                                "gpt-aicore-id": {
                                    "deployment_id": "openai-deployment",
                                    "api_type": "openai-responses"
                                }
                            }
                        }),
                    ),
                ),
            ]),
            models: HashMap::from([
                (
                    "claude-direct".to_string(),
                    model_config("anthropic-direct", "claude-direct-id"),
                ),
                (
                    "claude-aicore".to_string(),
                    model_config("aicore", "claude-aicore-id"),
                ),
                (
                    "gpt-responses".to_string(),
                    model_config("openai-responses", "gpt-responses-id"),
                ),
                (
                    "gpt-aicore".to_string(),
                    model_config("aicore", "gpt-aicore-id"),
                ),
            ]),
            discovery: Default::default(),
        }
    }

    fn non_empty_session(model_name: &str) -> ChatSession {
        let mut session = ChatSession::new_empty(
            "session-id".to_string(),
            "test".to_string(),
            SessionConfig::default(),
            Some(SessionModelConfig::new(model_name.to_string())),
        );
        session.add_message(Message::new_user("hello"));
        session
    }

    #[test]
    fn model_switch_same_api_client_allowed_after_conversation_started() {
        let config = model_switch_test_config();
        let session = non_empty_session("claude-direct");
        let target = SessionModelConfig::new("claude-aicore".to_string());

        let check =
            SessionManager::check_model_switch_for_session_with_config(&session, &target, &config)
                .expect("compatibility check");

        assert!(check.allowed);
    }

    #[test]
    fn model_switch_different_api_client_blocked_after_conversation_started() {
        let config = model_switch_test_config();
        let session = non_empty_session("claude-direct");
        let target = SessionModelConfig::new("gpt-responses".to_string());

        let check =
            SessionManager::check_model_switch_for_session_with_config(&session, &target, &config)
                .expect("compatibility check");

        assert!(!check.allowed);
        assert!(
            check.error_message().contains("same provider API client"),
            "unexpected error message: {}",
            check.error_message()
        );
    }

    /// A session whose recorded model was removed from the model selection must be
    /// allowed to switch to any configured model — there is no API-client
    /// compatibility left to preserve, and blocking would pin the session
    /// to an unusable model (headless channels could never recover).
    #[test]
    fn model_switch_away_from_a_vanished_model_is_allowed() {
        let config = model_switch_test_config();
        let session = non_empty_session("model-removed-from-config");
        let target = SessionModelConfig::new("claude-direct".to_string());

        let check =
            SessionManager::check_model_switch_for_session_with_config(&session, &target, &config)
                .expect("compatibility check");

        assert!(check.allowed);
    }

    #[test]
    fn model_switch_aicore_api_type_participates_in_compatibility() {
        let config = model_switch_test_config();
        let session = non_empty_session("gpt-responses");
        let target = SessionModelConfig::new("gpt-aicore".to_string());

        let check =
            SessionManager::check_model_switch_for_session_with_config(&session, &target, &config)
                .expect("compatibility check");

        assert!(check.allowed);
    }

    /// CLI override (`--use-diff-format`) takes precedence regardless of
    /// the model's `edit_format` preference.
    #[test]
    fn resolve_use_diff_blocks_cli_override_wins() {
        let (manager, _dir) = build_manager(true);

        // Force-diff is on; even a model name that won't be found in
        // the model selection (returns default `Simple`) should resolve to true.
        let cfg = SessionModelConfig::new("__nonexistent_test_model_xyz__".to_string());
        assert!(manager.resolve_use_diff_blocks(Some(&cfg)));

        // Same with no model config at all.
        assert!(manager.resolve_use_diff_blocks(None));
    }

    /// Without the CLI override, an unknown model name resolves to the
    /// default `EditFormat::Simple`, so `use_diff_blocks` is false.
    #[test]
    fn resolve_use_diff_blocks_unknown_model_defaults_simple() {
        let (manager, _dir) = build_manager(false);

        let cfg = SessionModelConfig::new("__nonexistent_test_model_xyz__".to_string());
        assert!(!manager.resolve_use_diff_blocks(Some(&cfg)));
        assert!(!manager.resolve_use_diff_blocks(None));
    }

    /// Constructing a `SessionManager` with a template that has
    /// `use_diff_blocks = true` should capture it as `force_diff_format`
    /// and reset the template field, so the template no longer carries
    /// the stale flag through to per-session resolution.
    #[test]
    fn session_manager_captures_force_diff_flag_from_template() {
        let (manager, _dir) = build_manager(true);
        assert!(manager.force_diff_format);
        assert!(!manager.session_config_template.use_diff_blocks);
    }

    fn fixed_registry_provider(
        registry: Arc<crate::tools::core::ToolRegistry>,
    ) -> ToolRegistryProvider {
        Arc::new(move |_req: RegistryRequest| {
            let registry = registry.clone();
            Box::pin(async move { registry })
        })
    }

    /// Permission mediator returning a fixed decision and counting prompts.
    struct CountingMediator {
        calls: std::sync::atomic::AtomicUsize,
        decision: PermissionDecision,
    }

    impl CountingMediator {
        fn new(decision: PermissionDecision) -> Self {
            Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
                decision,
            }
        }
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    #[async_trait::async_trait]
    impl PermissionMediator for CountingMediator {
        async fn request_permission(
            &self,
            _request: PermissionRequest<'_>,
        ) -> Result<PermissionDecision> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self.decision)
        }
    }

    const LOCAL_MCP: &str = r#"{ "mcpServers": { "srv": { "type": "stdio", "command": "uv" } } }"#;

    #[tokio::test]
    async fn local_mcp_trust_false_without_project_or_file() {
        // No project → nothing to load.
        assert!(!SessionManager::resolve_local_mcp_trust(None, None).await);
        // Project directory without a `.mcp.json` → nothing to load.
        let project = TempDir::new().unwrap();
        assert!(!SessionManager::resolve_local_mcp_trust(Some(project.path()), None).await);
    }

    #[tokio::test]
    async fn local_mcp_trust_denied_skips_servers() {
        let config = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join(".mcp.json"), LOCAL_MCP).unwrap();
        let handler = CountingMediator::new(PermissionDecision::Denied);
        let granted = temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            SessionManager::resolve_local_mcp_trust(Some(project.path()), Some(&handler)),
        )
        .await;
        assert!(!granted, "denied trust must skip the local servers");
        assert_eq!(handler.calls(), 1);
    }

    #[tokio::test]
    async fn local_mcp_trust_persistent_persists_and_stops_prompting() {
        let config = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join(".mcp.json"), LOCAL_MCP).unwrap();
        let handler = CountingMediator::new(PermissionDecision::GrantedPersistent);
        let (first, second) = temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let first =
                    SessionManager::resolve_local_mcp_trust(Some(project.path()), Some(&handler))
                        .await;
                let second =
                    SessionManager::resolve_local_mcp_trust(Some(project.path()), Some(&handler))
                        .await;
                (first, second)
            },
        )
        .await;
        assert!(first && second, "granted then trusted-from-store");
        assert_eq!(
            handler.calls(),
            1,
            "persisted trust means the second run does not re-prompt"
        );
    }

    #[tokio::test]
    async fn local_mcp_trust_once_does_not_persist() {
        let config = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join(".mcp.json"), LOCAL_MCP).unwrap();
        let handler = CountingMediator::new(PermissionDecision::GrantedOnce);
        let (first, second) = temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let first =
                    SessionManager::resolve_local_mcp_trust(Some(project.path()), Some(&handler))
                        .await;
                let second =
                    SessionManager::resolve_local_mcp_trust(Some(project.path()), Some(&handler))
                        .await;
                (first, second)
            },
        )
        .await;
        assert!(first && second, "each run is allowed once");
        assert_eq!(
            handler.calls(),
            2,
            "load-once is not remembered, so every run re-prompts"
        );
    }

    /// The provider seam: refreshing swaps the manager's registry and the
    /// registry of the session the refresh is for — and only that session's.
    /// Other sessions may be running in other projects with other registries;
    /// their rendering must not follow a foreign run's swap. An unchanged
    /// provider result (same `Arc`) is a no-op.
    #[tokio::test]
    async fn refresh_swaps_only_the_requesting_sessions_registry() {
        let (mut manager, _dir) = build_manager(false);
        let initial = manager.tool_registry().clone();
        let session_id = manager.create_session(None).expect("create session");
        let other_id = manager.create_session(None).expect("create session");

        // Without a provider, refreshing changes nothing.
        manager
            .refresh_tool_registry(&session_id, RegistryRequest::default())
            .await;
        assert!(Arc::ptr_eq(manager.tool_registry(), &initial));

        let fresh = crate::tools::test_registry();
        manager.set_tool_registry_provider(fixed_registry_provider(fresh.clone()));
        manager
            .refresh_tool_registry(&session_id, RegistryRequest::default())
            .await;

        assert!(Arc::ptr_eq(manager.tool_registry(), &fresh));
        let instance = manager.get_session(&session_id).expect("instance");
        assert!(Arc::ptr_eq(&instance.tool_registry, &fresh));
        let other = manager.get_session(&other_id).expect("instance");
        assert!(
            Arc::ptr_eq(&other.tool_registry, &initial),
            "a refresh for one session must not swap another session's registry"
        );

        // A later refresh *for* the other session catches its instance up,
        // even though the manager-level registry is already the same Arc.
        manager
            .refresh_tool_registry(&other_id, RegistryRequest::default())
            .await;
        let other = manager.get_session(&other_id).expect("instance");
        assert!(Arc::ptr_eq(&other.tool_registry, &fresh));
    }

    /// Starting an agent run is the point where the provider is consulted:
    /// the run must bind to the registry the provider currently returns.
    #[tokio::test]
    async fn starting_an_agent_run_pulls_the_registry_from_the_provider() {
        let (mut manager, _dir) = build_manager(false);
        let session_id = manager.create_session(None).expect("create session");

        let fresh = crate::tools::test_registry();
        assert!(!Arc::ptr_eq(manager.tool_registry(), &fresh));
        manager.set_tool_registry_provider(fixed_registry_provider(fresh.clone()));

        let llm = Box::new(crate::mocks::MockLLMProvider::new(vec![Ok(
            crate::mocks::create_test_response_text("done"),
        )]));
        let project_manager = Box::new(crate::mocks::MockProjectManager::default());
        let command_executor = Box::new(crate::mocks::create_command_executor_mock());
        manager
            .start_agent_for_message(
                &session_id,
                vec![ContentBlock::new_text("hi")],
                None,
                llm,
                project_manager,
                command_executor,
                None,
                RegistryRequest::default(),
            )
            .await
            .expect("start agent");

        assert!(Arc::ptr_eq(manager.tool_registry(), &fresh));
    }
}
