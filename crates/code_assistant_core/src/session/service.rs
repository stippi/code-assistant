//! The UI→core command facade.
//!
//! [`SessionService`] is the single entry point for everything a frontend
//! wants the core to *do* (create sessions, send messages, switch models,
//! …). Each operation is a typed async method returning `Result<T>`, so a
//! caller gets *its* answer or *its* error — no correlation over shared
//! channels.
//!
//! Internally each method hands a command to a worker on the backend tokio
//! runtime, which keeps the caller's executor (e.g. GPUI) decoupled from
//! tokio. Commands that mutate a session run in that session's lane, one
//! after the other; read-only queries run as independent tasks; and a
//! separate control mailbox takes stop requests and permission replies so
//! they never wait behind queued work. Core→UI notifications keep flowing
//! through [`UiEvent`] and are not part of this API.

use crate::config::{DefaultProjectManager, ProjectManager, save_project};
use crate::injection::without_injections;
use crate::persistence::{ChatMetadata, DraftAttachment, MessageEdit, NodeId, SessionModelConfig};
use crate::pull_requests::{PullRequestSource, PullRequests};
use crate::session::SessionManager;
use crate::session::effort::EffortChoice;
use crate::session::event_stream::EventStream;
use crate::session::manager::RunTask;
use crate::session::new_context::{NewContextCommand, NewContextRun};
use crate::skills::{
    SkillsConfig, discover_session_catalog, render_skill_injection, resolve_skill_trigger,
};
use crate::types::{PlanState, Project};
use crate::ui::UiEvent;
use crate::ui::ui_events::ToolResultData;
use crate::utils::content::content_blocks_from;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use command_executor::CommandExecutor;
use llm::capabilities::Effort;
use llm::factory::create_llm_client_from_model;
use llm::provider_config::ConfigurationSystem;
use sandbox::SandboxPolicy;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

/// Creates the per-session command executor for agent runs. Injected by the
/// wiring so the core stays frontend-agnostic (the GPUI build supplies an
/// executor that can attach commands to live terminal views).
pub type CommandExecutorFactory = Arc<dyn Fn(&str) -> Box<dyn CommandExecutor> + Send + Sync>;

/// Builds the [`ProjectManager`] an agent run (and skill discovery) resolves
/// its `project` arguments against. Injected by the wiring so a consumer can
/// supply its own project set — pal, for instance, exposes a fixed
/// `workspace`/`home` set instead of the config-file-driven default.
pub type ProjectManagerFactory = Arc<dyn Fn() -> Box<dyn ProjectManager> + Send + Sync>;

/// The default factory: the config-file-driven [`DefaultProjectManager`],
/// preserving code-assistant's own behavior when a consumer does not override
/// the project set.
pub fn default_project_manager_factory() -> ProjectManagerFactory {
    Arc::new(|| Box::new(DefaultProjectManager::new()))
}

/// Builds the LLM client for a model name when an agent run starts. `None`
/// uses the configured providers (`create_llm_client_from_model`); tests and
/// fault-injection harnesses supply scripted providers here.
pub type LlmClientFactory = Arc<dyn Fn(&str) -> Result<Box<dyn llm::LLMProvider>> + Send + Sync>;

/// How long [`SessionService::send_queued_message_now`] waits for the stopped
/// run to end. Tools get a few seconds to stop before the run abandons them,
/// so a run that is still going after this is stuck somewhere else.
const SEND_NOW_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Options for running agents: LLM recording/playback plus the command
/// executor and project-manager factories.
#[derive(Clone)]
pub struct AgentRuntimeOptions {
    pub record_path: Option<PathBuf>,
    pub playback_path: Option<PathBuf>,
    pub fast_playback: bool,
    /// Builds the command executor for a session id when an agent is started.
    pub command_executor_factory: CommandExecutorFactory,
    /// Builds the project manager an agent run resolves `project` arguments
    /// against. See [`default_project_manager_factory`].
    pub project_manager_factory: ProjectManagerFactory,
    /// Overrides LLM client construction per run. See [`LlmClientFactory`].
    pub llm_client_factory: Option<LlmClientFactory>,
    /// Where pull requests are read from and their snapshots kept. `None`
    /// uses [`PullRequestSource::default`]; tests supply a client over a
    /// scripted transport.
    pub pull_requests: Option<PullRequestSource>,
}

/// A single entry in the input-area skill picker.
#[derive(Debug, Clone)]
pub struct SkillCatalogEntry {
    pub name: String,
    pub description: String,
    /// Human-readable scope label (`project` / `user` / `system`).
    pub scope_label: String,
}

/// Result of a successful model switch.
#[derive(Debug, Clone)]
pub struct ModelSwitchResult {
    /// Optional warning to surface to the user, e.g. when the switch will
    /// only affect the next agent iteration.
    pub warning: Option<String>,
    /// Models that remain valid choices for this session after the switch.
    pub allowed_models: Vec<String>,
}

pub use crate::session::manager::TranscriptData;

/// Everything the UI needs to start editing a past message.
#[derive(Debug, Clone)]
pub struct MessageEditContext {
    /// The text content of the message being edited.
    pub content: String,
    /// Any attachments from the original message.
    pub attachments: Vec<DraftAttachment>,
    /// The edited message and whether sending replaces it.
    pub edit: MessageEdit,
    /// Transcript truncated to messages before the one being edited.
    pub transcript: TranscriptData,
}

/// Result of switching to a different conversation branch.
#[derive(Debug, Clone)]
pub struct BranchSwitchData {
    pub transcript: TranscriptData,
    /// Plan state for the new active path.
    pub plan: PlanState,
}

/// Branch/worktree listing for a session's project.
#[derive(Debug, Clone)]
pub struct WorktreeListing {
    pub branches: Vec<git::Branch>,
    pub worktrees: Vec<git::Worktree>,
    pub current_branch: Option<String>,
    pub is_git_repo: bool,
}

/// Which changes the Review panel should compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ReviewMode {
    /// Local working-tree changes (staged, unstaged, untracked) vs `HEAD`.
    WorkingTree,
    /// The current branch vs a base branch, using merge-base (PR) semantics.
    BranchVsBase,
    /// What the current branch has committed but not pushed: the branch vs its
    /// upstream, using merge-base semantics. Nothing to show without upstream.
    Unpushed,
}

/// Progress of one repo's background review scan, carried alongside the data
/// so the UI can render an activity indicator per repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewScanState {
    /// Not scanned yet in this round (data, if any, is from the cache).
    Pending,
    /// Currently being scanned in the background.
    Scanning,
    /// Scan finished; data is fresh.
    Done,
}

/// Changed files for a single git repository within the reviewed project,
/// plus the per-repo metadata the UI needs to render its selectors.
#[derive(Debug, Clone)]
pub struct RepoReview {
    /// Absolute path to the repository's working directory.
    pub repo_root: PathBuf,
    /// Human-readable label (the repo directory's name).
    pub label: String,
    pub current_branch: Option<String>,
    /// Candidate base refs (local + remote branches) for `BranchVsBase` mode.
    pub base_candidates: Vec<String>,
    /// The base ref actually used in `BranchVsBase` mode (may have been
    /// defaulted from `None`).
    pub base: Option<String>,
    pub files: Vec<git::ChangedFile>,
    /// Aggregate added/deleted line counts (untracked files not included).
    pub stats: git::DiffStats,
    /// Scan progress for this repo in the current listing round.
    pub scan_state: ReviewScanState,
}

impl RepoReview {
    /// An entry for a discovered-but-not-yet-scanned repo.
    pub fn pending(repo_root: PathBuf, label: String) -> Self {
        Self {
            repo_root,
            label,
            current_branch: None,
            base_candidates: Vec::new(),
            base: None,
            files: Vec::new(),
            stats: git::DiffStats::default(),
            scan_state: ReviewScanState::Pending,
        }
    }
}

/// A git worktree the session was switched to.
#[derive(Debug, Clone)]
pub struct CreatedWorktree {
    pub path: PathBuf,
    pub branch: String,
}

/// Outcome of adding a project.
#[derive(Debug, Clone)]
pub enum AddProjectOutcome {
    /// Project saved and an initial session created for it.
    Added { session_id: String },
    /// The project already exists with the same name and path — no-op.
    AlreadyExists,
}

/// Shared state the worker hands to each command.
#[derive(Clone)]
struct ServiceCtx {
    manager: Arc<Mutex<SessionManager>>,
    runtime: Arc<AgentRuntimeOptions>,
    events: EventStream,
    pull_requests: Arc<PullRequests>,
}

impl ServiceCtx {
    /// Send a session-scoped notification to the broadcast stream.
    fn notify_session(&self, session_id: &str, event: UiEvent) {
        self.events.publish_ui(session_id, event);
    }
}

type BoxedCommandFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type Command = Box<dyn FnOnce(ServiceCtx) -> BoxedCommandFuture + Send>;

/// A command on its way to the worker, holding its admission permit until
/// it has run.
struct Dispatch {
    /// Commands in the same lane run one after the other, in arrival order.
    /// `None` runs the command on its own.
    lane: Option<String>,
    command: Command,
    permit: tokio::sync::OwnedSemaphorePermit,
}

/// At most this many commands are admitted at once, queued or running.
/// Callers beyond that wait before their command is even accepted.
const COMMAND_CAPACITY: usize = 64;

/// Cloneable handle to the session command worker. See module docs.
#[derive(Clone)]
pub struct SessionService {
    tx: async_channel::Sender<Dispatch>,
    control_tx: async_channel::Sender<Command>,
    admission: Arc<tokio::sync::Semaphore>,
    events: EventStream,
}

impl SessionService {
    /// Create the service handle and its worker future. The caller must
    /// spawn the worker on the tokio runtime that should execute commands
    /// (agents started by commands spawn tasks onto that runtime).
    ///
    /// `events` must be the same stream the [`SessionManager`] publishes to,
    /// so that [`SessionService::subscribe`] covers command results and agent
    /// streaming alike.
    pub fn new(
        manager: Arc<Mutex<SessionManager>>,
        runtime: Arc<AgentRuntimeOptions>,
        events: EventStream,
    ) -> (Self, impl Future<Output = ()>) {
        let (tx, rx) = async_channel::bounded::<Dispatch>(COMMAND_CAPACITY);
        let (control_tx, control_rx) = async_channel::bounded::<Command>(16);
        let admission = Arc::new(tokio::sync::Semaphore::new(COMMAND_CAPACITY));
        let pull_requests = Arc::new(PullRequests::new(
            runtime.pull_requests.clone().unwrap_or_default(),
            events.clone(),
        ));
        let ctx = ServiceCtx {
            manager,
            runtime,
            events: events.clone(),
            pull_requests,
        };
        let worker = async move {
            let control = {
                let ctx = ctx.clone();
                async move {
                    while let Ok(command) = control_rx.recv().await {
                        command(ctx.clone()).await;
                    }
                }
            };
            let dispatch = async move {
                let mut lanes = std::collections::HashMap::new();
                while let Ok(dispatch) = rx.recv().await {
                    match dispatch.lane {
                        None => {
                            let ctx = ctx.clone();
                            tokio::spawn(run_command(ctx, dispatch.command, dispatch.permit));
                        }
                        Some(name) => {
                            let lane = lanes.entry(name).or_insert_with(|| spawn_lane(ctx.clone()));
                            // Only fails once the lane task is gone, which
                            // takes the reply channel with it.
                            let _ = lane.send((dispatch.command, dispatch.permit));
                        }
                    }
                }
            };
            tokio::join!(dispatch, control);
        };
        (
            Self {
                tx,
                control_tx,
                admission,
                events,
            },
            worker,
        )
    }

    /// Subscribe to the core→UI broadcast stream.
    pub fn subscribe(&self) -> crate::session::event_stream::Subscription {
        self.events.subscribe()
    }

    /// Request that the running agent of a session stops at the next
    /// opportunity (streaming checkpoint). No-op if no agent is running.
    pub async fn request_stop(&self, session_id: String) -> Result<()> {
        self.call_control(move |ctx| async move {
            let manager = ctx.manager.lock().await;
            let session = manager
                .get_session(&session_id)
                .ok_or_else(|| anyhow!("Session {session_id} not found"))?;

            session.request_stop();
            Ok(())
        })
        .await
    }

    /// Interrupt (Ctrl-C) the `execute_command` terminal identified by
    /// `tool_id` in the given session — the UI's terminal-card stop button.
    /// Tries the background PTY session first, then a foreground blocking
    /// command. Returns `Ok(())` regardless of whether a match was found
    /// (the process may have already finished).
    pub async fn interrupt_terminal(&self, session_id: String, tool_id: String) -> Result<()> {
        self.call_control(move |ctx| async move {
            let manager = ctx.manager.lock().await;
            let session = manager
                .get_session(&session_id)
                .ok_or_else(|| anyhow!("Session {session_id} not found"))?;
            // Background (session-mode) command: signal its PtySession.
            if session.pty_sessions.interrupt_by_tool_id(&tool_id) {
                return Ok(());
            }
            // Foreground (blocking) command: set its cancel flag.
            session.terminal_interrupts.request(&tool_id);
            Ok(())
        })
        .await
    }

    /// Run a mutation that is not tied to one session, after earlier ones.
    async fn call<T, F, Fut>(&self, f: F) -> Result<T>
    where
        F: FnOnce(ServiceCtx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch(Some("global".into()), f).await
    }

    /// Run a mutation of one session, after that session's earlier ones.
    async fn call_session<T, F, Fut>(&self, session_id: String, f: F) -> Result<T>
    where
        F: FnOnce(ServiceCtx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch(Some(format!("session:{session_id}")), f)
            .await
    }

    /// Run a read-only query on its own, so slow git or filesystem work
    /// never holds up session commands.
    async fn call_io<T, F, Fut>(&self, f: F) -> Result<T>
    where
        F: FnOnce(ServiceCtx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch(None, f).await
    }

    async fn dispatch<T, F, Fut>(&self, lane: Option<String>, f: F) -> Result<T>
    where
        F: FnOnce(ServiceCtx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let permit = self.admission.clone().acquire_owned().await?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(Dispatch {
                lane,
                permit,
                command: Box::new(move |ctx| {
                    Box::pin(async move {
                        let _ = reply_tx.send(f(ctx).await);
                    })
                }),
            })
            .await
            .map_err(|_| anyhow!("session service is not running"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("session service dropped the request"))?
    }

    /// Control commands (stop, permission replies) bypass admission and the
    /// lanes: they must reach the manager even while it is busy. They still
    /// take the manager lock like everything else.
    async fn call_control<T, F, Fut>(&self, f: F) -> Result<T>
    where
        F: FnOnce(ServiceCtx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.control_tx
            .send(Box::new(move |ctx| {
                Box::pin(async move {
                    let _ = reply_tx.send(f(ctx).await);
                })
            }))
            .await
            .map_err(|_| anyhow!("session service is not running"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("session service dropped the request"))?
    }

    // ========================================================================
    // Session management
    // ========================================================================

    /// Create a new session, optionally bound to a project.
    pub async fn create_session(
        &self,
        name: Option<String>,
        initial_project: Option<String>,
    ) -> Result<String> {
        self.call(move |ctx| async move {
            let mut manager = ctx.manager.lock().await;
            if let Some(project) = initial_project {
                // Resolve the project path so the new session gets the correct
                // CWD — either from projects.json or from a sibling session
                // that already ran in that (temporary) project.
                let path = manager.resolve_project_path(&project);
                let mut config = manager.new_session_config(path);
                config.initial_project = project.clone();
                // Like a session without a project, it starts on the
                // default model: without one, no agent can run in it.
                let model_config = SessionModelConfig::new(manager.default_model_name());
                manager.create_session_with_config(name, Some(config), Some(model_config))
            } else {
                manager.create_session(name)
            }
        })
        .await
    }

    /// Create a session from a fully specified [`SessionConfig`] and an
    /// optional model override, for callers that must place a session in a
    /// specific sandbox / workdir / project rather than inheriting the
    /// deployment default — e.g. a supervised-delegation child that runs
    /// read-only, or confined to its own workdir, on its own model.
    ///
    /// Thin wrapper over [`SessionManager::create_session_with_config`]:
    /// unlike [`Self::create_session`] the caller owns the whole config. When
    /// `model` is `None` the manager's default model is used, so the session is
    /// always runnable (a session without a model configuration cannot start an
    /// agent).
    ///
    /// [`SessionConfig`]: crate::session::SessionConfig
    pub async fn create_session_with_config(
        &self,
        name: Option<String>,
        config: crate::session::SessionConfig,
        model: Option<String>,
    ) -> Result<String> {
        self.call(move |ctx| async move {
            let mut manager = ctx.manager.lock().await;
            let model_name = model.unwrap_or_else(|| manager.default_model_name());
            let model_config = Some(SessionModelConfig::new(model_name));
            manager.create_session_with_config(name, Some(config), model_config)
        })
        .await
    }

    /// The session-config template new sessions are minted from (sandbox
    /// policy, tool syntax, permission tier, project root). Callers building a
    /// [`SessionConfig`] for [`Self::create_session_with_config`] start from
    /// this so a specialised session (e.g. a delegation child) overrides only
    /// what it must and otherwise matches the deployment's normal sessions.
    ///
    /// [`SessionConfig`]: crate::session::SessionConfig
    pub async fn session_config_template(&self) -> Result<crate::session::SessionConfig> {
        self.call(move |ctx| async move {
            let manager = ctx.manager.lock().await;
            Ok(manager.session_config_template().clone())
        })
        .await
    }

    /// Terminate the running agent on a session (best-effort): aborts the
    /// in-flight turn and releases the cross-process agent lock. A session that
    /// is already idle is unaffected. Used to reclaim compute when a
    /// system-initiated turn — such as an isolated supervised-delegation child —
    /// is cancelled from the outside.
    pub async fn terminate_agent(&self, session_id: String) -> Result<()> {
        self.call_control(move |ctx| async move {
            let mut manager = ctx.manager.lock().await;
            manager.terminate_session_agent(&session_id);
            Ok(())
        })
        .await
    }

    /// Connect a session and return an owned snapshot for rendering. After
    /// applying the snapshot, the frontend follows the session on the
    /// broadcast stream (see [`SessionService::subscribe`]).
    pub async fn load_session(
        &self,
        session_id: String,
        edited_node_id: Option<NodeId>,
    ) -> Result<crate::session::SessionSnapshot> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let snapshot = {
                let mut manager = ctx.manager.lock().await;
                let snapshot = manager
                    .set_active_session(session_id.clone(), edited_node_id)
                    .await?;
                // Showing a session is visiting it: the unread mark clears.
                if let Err(e) = manager.update_session_lifecycle(&session_id, |lifecycle| {
                    lifecycle.visit(std::time::SystemTime::now())
                }) {
                    warn!("Failed to record the visit of {session_id}: {e:#}");
                }
                snapshot
            };
            Ok(snapshot)
        })
        .await
    }

    /// The complete UI data of tool results of a loaded session, including
    /// the outputs its snapshot deferred
    /// ([`crate::ui::ui_events::ToolResultData::output_deferred`]). One call
    /// for all of them, so a frontend gets them together; a result that
    /// can't be read is left out. Runs apart from the session's commands;
    /// the results are read without holding up other sessions.
    pub async fn load_tool_outputs(
        &self,
        session_id: String,
        tool_ids: Vec<String>,
    ) -> Result<Vec<ToolResultData>> {
        self.call_io(move |ctx| async move {
            let loaders = ctx
                .manager
                .lock()
                .await
                .tool_output_loaders(&session_id, &tool_ids)?;
            let results = tokio::task::spawn_blocking(move || {
                loaders
                    .into_iter()
                    .filter_map(|loader| {
                        let tool_id = loader.tool_id().to_string();
                        loader
                            .load()
                            .inspect_err(|e| {
                                warn!("Failed to load the output of tool {tool_id}: {e:#}")
                            })
                            .ok()
                    })
                    .collect()
            })
            .await?;
            Ok(results)
        })
        .await
    }

    pub async fn delete_session(&self, session_id: String) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let mut manager = ctx.manager.lock().await;
            manager.delete_session(&session_id)
        })
        .await
    }

    pub async fn list_sessions(&self) -> Result<Vec<ChatMetadata>> {
        self.call(move |ctx| async move {
            let manager = ctx.manager.lock().await;
            manager.list_all_sessions()
        })
        .await
    }

    /// A filtered projection of a stored session's content, read without
    /// making it the active session.
    pub async fn session_content(
        &self,
        session_id: String,
        projection: crate::session_query::ContentProjection,
    ) -> Result<crate::session_query::SessionContent> {
        self.call_io(move |ctx| async move {
            let source = ctx.manager.lock().await.session_source();
            tokio::task::spawn_blocking(move || {
                crate::session_query::get_session_content(source.as_ref(), &session_id, &projection)
            })
            .await
            .context("Reading the session was aborted")?
        })
        .await
    }

    /// The activity state of every loaded session; sessions absent from
    /// the map are idle.
    pub async fn session_activity_states(
        &self,
    ) -> Result<std::collections::HashMap<String, crate::session::instance::SessionActivityState>>
    {
        self.call(move |ctx| async move {
            let manager = ctx.manager.lock().await;
            Ok(manager.activity_states())
        })
        .await
    }

    /// Incremental session refresh triggered by the file watcher. Compares
    /// the on-disk state with the in-memory state and emits only the delta
    /// as [`UiEvent`]s; falls back to a full reload if that fails.
    pub async fn refresh_session(&self, session_id: String) -> Result<()> {
        let refreshed = self
            .call_session(session_id.clone(), {
                let session_id = session_id.clone();
                move |ctx| async move {
                    let ui_events = {
                        let mut manager = ctx.manager.lock().await;
                        manager.refresh_session_incremental(&session_id)?
                    };
                    for event in ui_events {
                        ctx.notify_session(&session_id, event);
                    }
                    Ok(())
                }
            })
            .await;
        match refreshed {
            Ok(()) => Ok(()),
            Err(e) => {
                warn!("Incremental refresh failed for {session_id}, falling back: {e}");
                self.load_session(session_id, None).await.map(|_| ())
            }
        }
    }

    /// Clear the Errored state on a session (user dismissed the error banner).
    pub async fn clear_session_error(&self, session_id: String) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            {
                let mut manager = ctx.manager.lock().await;
                if let Some(session) = manager.get_session_mut(&session_id) {
                    let current = session.get_activity_state();
                    if current.is_terminal() {
                        session.set_activity_state(
                            crate::session::instance::SessionActivityState::Idle,
                        );
                    }
                }
            }
            // Broadcast the state change so the sidebar updates
            ctx.notify_session(
                &session_id.clone(),
                UiEvent::UpdateSessionActivityState {
                    session_id,
                    activity_state: crate::session::instance::SessionActivityState::Idle,
                },
            );
            Ok(())
        })
        .await
    }

    /// Start over in a new session that inherits this session's settings:
    /// project, worktree, model, sandbox policy and permission tier. The
    /// current session keeps its history untouched. Returns the new id.
    pub async fn start_fresh_session(&self, session_id: String) -> Result<String> {
        self.call(move |ctx| async move {
            let mut manager = ctx.manager.lock().await;
            manager.ensure_session_loaded(&session_id)?;
            let (config, model) = {
                let instance = manager
                    .get_session(&session_id)
                    .ok_or_else(|| anyhow!("Session {session_id} not found"))?;
                (
                    instance.session.config.clone(),
                    instance.session.model_config.clone(),
                )
            };
            manager.create_session_with_config(None, Some(config), model)
        })
        .await
    }

    // ========================================================================
    // Agent operations
    // ========================================================================

    /// Add a user message to the session and start the agent for it.
    pub async fn send_user_message(
        &self,
        session_id: String,
        message: String,
        attachments: Vec<DraftAttachment>,
        edited_node_id: Option<NodeId>,
    ) -> Result<()> {
        ensure_not_a_transcript(&session_id)?;
        if let Some(command) = NewContextCommand::parse(&message) {
            return self
                .start_new_context(session_id, message, command, attachments, edited_node_id)
                .await;
        }
        self.call_session(session_id.clone(), move |ctx| async move {
            send_user_message_impl(
                &ctx,
                &session_id,
                &message,
                &attachments,
                edited_node_id,
                RunOptions::default(),
            )
            .await
        })
        .await
    }

    /// Like [`Self::send_user_message`], but the agent run is restricted to
    /// the tools carrying `tool_scope`'s capability tag. Per-run only; the
    /// session's next turn uses its normal scope again. For system-initiated
    /// turns such as a memory-only session wrap-up.
    pub async fn send_user_message_scoped(
        &self,
        session_id: String,
        message: String,
        attachments: Vec<DraftAttachment>,
        tool_scope: crate::tools::core::ToolScope,
    ) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            send_user_message_impl(
                &ctx,
                &session_id,
                &message,
                &attachments,
                None,
                RunOptions {
                    tool_scope_override: Some(tool_scope),
                    ..Default::default()
                },
            )
            .await
        })
        .await
    }

    /// Add a user message, starting the agent when the session is idle or
    /// queueing into the running turn — decided inside the service, where
    /// the actual activity state is visible. Channel adapters use this
    /// instead of a send-vs-queue decision on their side, which races agent
    /// start/completion (e.g. when dispatching a burst of messages that
    /// arrived while the process was down).
    pub async fn send_or_queue_user_message(
        &self,
        session_id: String,
        message: String,
        attachments: Vec<DraftAttachment>,
    ) -> Result<()> {
        // Not part of the running turn: they wait for it to end.
        if let Some(command) = NewContextCommand::parse(&message) {
            return self
                .queue_new_context(session_id, message, command, attachments)
                .await
                .map(|_| ());
        }
        self.call_session(session_id.clone(), move |ctx| async move {
            send_or_queue_user_message_impl(&ctx, &session_id, &message, &attachments).await
        })
        .await
    }

    /// Start a turn only when the session is idle, decided inside the service
    /// actor. Unlike [`Self::send_or_queue_user_message`], a busy session is
    /// neither appended to nor queued and returns `false`. This is the atomic
    /// claim used by autonomous controllers that must never mistake another
    /// turn's completion for their own.
    pub async fn try_send_user_message_if_idle(
        &self,
        session_id: String,
        message: String,
        attachments: Vec<DraftAttachment>,
    ) -> Result<bool> {
        self.call_session(session_id.clone(), move |ctx| async move {
            try_send_user_message_if_idle_impl(&ctx, &session_id, &message, &attachments).await
        })
        .await
    }

    /// The typed sibling of [`Self::try_send_user_message_if_idle`]: start a
    /// turn only when the session is idle (atomically, inside the actor) and
    /// return a [`crate::session::TurnHandle`] identifying exactly the turn
    /// that was started. The handle resolves once with a bounded
    /// [`crate::session::TurnOutcome`] — final narration, tool and resource
    /// evidence, usage, and whether user input was absorbed — collected
    /// synchronously at the publisher, so the caller never infers "its" turn
    /// from the lossy broadcast stream.
    ///
    /// This is the dispatch seam for autonomous controllers (goal passes,
    /// delegated child runs, work-graph workers) and for tests/automation
    /// that need an exact turn result.
    pub async fn start_turn_if_idle(
        &self,
        session_id: String,
        request: crate::session::TurnRequest,
    ) -> Result<crate::session::TurnDispatch> {
        self.call_session(session_id.clone(), move |ctx| async move {
            start_turn_if_idle_impl(&ctx, session_id, request).await
        })
        .await
    }

    /// Whether the session is currently running a turn, decided from the live
    /// in-memory activity state inside the service actor (authoritative). This
    /// is the same ground truth [`Self::try_send_user_message_if_idle`] gates
    /// on, exposed as a read-only probe.
    ///
    /// A frontend's event-derived activity mirror is a *lossy* substitute: a
    /// lagging broadcast receiver can drop the running transition and leave the
    /// mirror frozen at a stale terminal state. A caller that gates an
    /// autonomous action on "is the session free" (a controller pass) must read
    /// this rather than a mirror, or it will act on a session the atomic send
    /// then refuses. Loads the session on demand, like the send paths.
    pub async fn is_session_busy(&self, session_id: String) -> Result<bool> {
        self.call_session(session_id.clone(), move |ctx| async move {
            session_busy(&ctx, &session_id).await
        })
        .await
    }

    /// Queue a user message while the agent is running. Returns the updated
    /// pending-message summary.
    pub async fn queue_user_message(
        &self,
        session_id: String,
        message: String,
        attachments: Vec<DraftAttachment>,
    ) -> Result<Option<String>> {
        ensure_not_a_transcript(&session_id)?;
        if let Some(command) = NewContextCommand::parse(&message) {
            return self
                .queue_new_context(session_id, message, command, attachments)
                .await;
        }
        self.call_session(session_id.clone(), move |ctx| async move {
            let content_blocks =
                user_message_blocks(&ctx, &session_id, &message, &attachments).await?;
            {
                let manager = ctx.manager.lock().await;
                if manager.queue_user_message_while_running(&session_id, content_blocks)? {
                    return manager.get_pending_message(&session_id);
                }
            }
            // The run ended before the frontend learned of it: the message
            // starts a turn instead of waiting for one.
            send_user_message_impl(
                &ctx,
                &session_id,
                &message,
                &attachments,
                None,
                RunOptions::default(),
            )
            .await?;
            Ok(None)
        })
        .await
    }

    /// Answer the queued message now instead of after the run: stop the
    /// running agent, wait until its run has ended, then start the agent
    /// again, which takes the queued message first. A tool that does not
    /// stop is abandoned after a grace period, so a stuck tool does not keep
    /// the message waiting. Nothing is sent twice: a message the run
    /// answered before it stopped is no longer queued.
    ///
    /// A waiting `/new` or `/handoff` is taken out of its slot first, or the
    /// stopped run would give it back to the composer. Whatever happens
    /// here, it is then queued again: it waits for a run still going (the
    /// one answering the queued message, or one that did not stop in time)
    /// and starts in an idle session.
    pub async fn send_queued_message_now(&self, session_id: String) -> Result<()> {
        let id = session_id.clone();
        let command = self
            .call_session(session_id.clone(), move |ctx| async move {
                let manager = ctx.manager.lock().await;
                let instance = manager
                    .get_session(&id)
                    .ok_or_else(|| anyhow!("Session {id} not found"))?;
                let command = instance.waiting_command.lock().unwrap().take();
                if command.is_some() {
                    ctx.notify_session(
                        &id,
                        UiEvent::UpdatePendingMessage {
                            message: instance.pending_summary(),
                        },
                    );
                }
                Ok(command)
            })
            .await?;
        let sent = self.stop_and_send_queued_message(session_id.clone()).await;
        if let Some(command) = command {
            self.start_waiting_command(session_id, command.into_ended(true))
                .await;
        }
        sent
    }

    /// The stop, wait and restart of [`Self::send_queued_message_now`].
    async fn stop_and_send_queued_message(&self, session_id: String) -> Result<()> {
        self.request_stop(session_id.clone()).await?;
        // The wait runs on the backend runtime: the caller's executor (GPUI)
        // has no tokio timers. It stays off the session's lane, so commands
        // for this session are not held up while it waits.
        let waiting = session_id.clone();
        self.call_io(move |ctx| async move {
            let ended = tokio::time::timeout(SEND_NOW_WAIT, async {
                while session_busy(&ctx, &waiting).await? {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                anyhow::Ok(())
            })
            .await;
            match ended {
                Ok(result) => result,
                Err(_) => bail!("The agent did not stop in time. Your message stays queued."),
            }
        })
        .await?;
        self.call_session(session_id.clone(), move |ctx| async move {
            {
                let manager = ctx.manager.lock().await;
                let instance = manager
                    .get_session(&session_id)
                    .ok_or_else(|| anyhow!("Session {session_id} not found"))?;
                let queued = instance.pending_message.lock().unwrap().is_some();
                // Answered already, or a run started meanwhile takes it.
                if !queued || !instance.get_activity_state().is_terminal() {
                    return Ok(());
                }
            }
            resume_session_impl(&ctx, &session_id).await
        })
        .await
    }

    /// Take the pending message out of the queue for editing. Returns its
    /// text, or `None` if nothing was queued.
    pub async fn take_pending_message(&self, session_id: String) -> Result<Option<String>> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let mut manager = ctx.manager.lock().await;
            manager.request_pending_message_for_edit(&session_id)
        })
        .await
    }

    /// Resume a session that ended in a state where the agent should run
    /// against the existing message history (no new user message is added).
    pub async fn resume_session(&self, session_id: String) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            resume_session_impl(&ctx, &session_id).await
        })
        .await
    }

    /// Tell frontends which wakeups are still to fire in `session_id`.
    pub(crate) fn publish_armed_wakeups(
        &self,
        session_id: &str,
        wakeups: Vec<crate::session::wakeup::ArmedWakeupInfo>,
    ) {
        self.events.publish_ui(
            session_id,
            UiEvent::UpdateArmedWakeups {
                session_id: session_id.to_string(),
                wakeups,
            },
        );
    }

    /// Deliver a fired wakeup (see [`crate::session::wakeup`]): inject
    /// `message` into the session and make sure a turn runs for it — started
    /// immediately when the session is idle, queued as the pending message
    /// when an agent is currently running. A session that no longer exists
    /// swallows the wakeup silently. Before the message, the stored result
    /// of the `schedule_wakeup` call records that it fired.
    pub async fn inject_wakeup(
        &self,
        session_id: String,
        wakeup_id: u64,
        message: String,
    ) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            inject_wakeup_impl(&ctx, &session_id, wakeup_id, &message).await
        })
        .await
    }

    /// Tell frontends which monitors run in `session_id`.
    pub(crate) fn publish_active_monitors(
        &self,
        session_id: &str,
        monitors: Vec<crate::session::monitor::ActiveMonitorInfo>,
    ) {
        self.events.publish_ui(
            session_id,
            UiEvent::UpdateActiveMonitors {
                session_id: session_id.to_string(),
                monitors,
            },
        );
    }

    /// Deliver a background notification (see [`crate::session::monitor`]):
    /// like a wakeup, `message` starts a turn when the session is idle and
    /// is queued for the running agent's next step — apart from the user's
    /// pending message — while an agent runs. A session that
    /// no longer exists swallows it silently.
    pub async fn inject_notification(&self, session_id: String, message: String) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            if ctx.manager.lock().await.get_session(&session_id).is_none() {
                debug!("Notification for unknown session {session_id} dropped");
                return Ok(());
            }
            send_or_queue_notification_impl(&ctx, &session_id, &message).await?;
            Ok(())
        })
        .await
    }

    // ========================================================================
    // The user's terminal
    // ========================================================================

    /// Connect to the user's terminal of `session_id`, starting the shell in
    /// the session's project directory when none runs (or the last one
    /// exited). `size` is the grid's (`cols`, `rows`). Finished commands the
    /// agent suggested are delivered to the session as notifications. See
    /// [`crate::session::user_terminal`].
    pub async fn open_user_terminal(
        &self,
        session_id: String,
        size: Option<(u16, u16)>,
    ) -> Result<crate::session::user_terminal::UserTerminalConnection> {
        self.open_user_terminal_with(session_id, size, None, Vec::new())
            .await
    }

    /// [`Self::open_user_terminal`] with a given shell and extra environment
    /// (tests run a shell without the user's configuration).
    async fn open_user_terminal_with(
        &self,
        session_id: String,
        size: Option<(u16, u16)>,
        shell: Option<String>,
        env: Vec<(String, String)>,
    ) -> Result<crate::session::user_terminal::UserTerminalConnection> {
        use crate::session::user_terminal::{
            UserTerminal, UserTerminalOptions, suggestion_result_message,
        };
        let service = self.clone();
        self.call_session(session_id.clone(), move |ctx| async move {
            let mut manager = ctx.manager.lock().await;
            manager.ensure_session_loaded(&session_id)?;
            if let Some(terminal) = manager.user_terminal(&session_id) {
                return Ok(terminal.connect());
            }
            let working_dir = manager
                .get_session(&session_id)
                .and_then(|instance| instance.session.config.effective_project_path().cloned());
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let terminal = UserTerminal::spawn(
                UserTerminalOptions {
                    working_dir,
                    shell,
                    size,
                    env,
                },
                tx,
            )?;
            let connection = terminal.connect();
            manager.set_user_terminal(&session_id, terminal);
            drop(manager);
            // Ends with the terminal (its output sink holds the sender).
            let target = session_id.clone();
            tokio::spawn(async move {
                while let Some(result) = rx.recv().await {
                    debug!(
                        "Suggested command {} finished in session {target}",
                        result.tool_id
                    );
                    service.events.publish_ui(
                        &target,
                        UiEvent::SuggestedCommandFinished {
                            tool_id: result.tool_id.clone(),
                            exit_code: result.finished.exit_code,
                        },
                    );
                    crate::session::monitor::MonitorSink::deliver(
                        &service,
                        &target,
                        &suggestion_result_message(&result),
                    )
                    .await;
                }
            });
            Ok(connection)
        })
        .await
    }

    /// Run a command the agent suggested (tool call `tool_id`) in the
    /// session's terminal, which must be open, on the user's click; its
    /// result reaches the agent.
    pub async fn run_suggested_command(
        &self,
        session_id: String,
        tool_id: String,
        command: String,
    ) -> Result<()> {
        // On its own: it may wait for a starting shell's prompt.
        self.call_io(move |ctx| async move {
            let terminal = ctx
                .manager
                .lock()
                .await
                .user_terminal(&session_id)
                .ok_or_else(|| anyhow!("The terminal is not open"))?;
            // A shell that was just started may not show its prompt yet.
            terminal
                .wait_for_prompt(std::time::Duration::from_secs(5))
                .await;
            terminal.run_suggestion(&tool_id, &command)
        })
        .await
    }

    /// Whether commands the user runs on their own in the session's terminal
    /// reach the agent (with their next message).
    pub async fn set_user_terminal_sharing(&self, session_id: String, sharing: bool) -> Result<()> {
        self.call_control(move |ctx| async move {
            if let Some(terminal) = ctx.manager.lock().await.user_terminal(&session_id) {
                terminal.set_sharing(sharing);
            }
            Ok(())
        })
        .await
    }

    /// Stop the shell of the session's terminal.
    pub async fn close_user_terminal(&self, session_id: String) -> Result<()> {
        self.call_control(move |ctx| async move {
            ctx.manager.lock().await.close_user_terminal(&session_id);
            Ok(())
        })
        .await
    }

    /// Stop a monitor of `session_id` without a notification (the user's
    /// stop button). Returns whether it was still running.
    pub async fn stop_monitor(&self, session_id: String, monitor_id: u64) -> Result<bool> {
        self.call_control(move |ctx| async move {
            let manager = ctx.manager.lock().await;
            Ok(manager.stop_monitor(&session_id, monitor_id))
        })
        .await
    }

    /// The latest output lines (oldest first, at most
    /// [`crate::session::monitor::OUTPUT_HISTORY_LINES`]) of a running
    /// monitor of `session_id` — what it saw, including lines its messages
    /// left out. `None` when the monitor is not running.
    pub async fn monitor_output(
        &self,
        session_id: String,
        monitor_id: u64,
    ) -> Result<Option<Vec<crate::session::monitor::MonitorOutputLine>>> {
        self.call_io(move |ctx| async move {
            let manager = ctx.manager.lock().await;
            Ok(manager.monitor_output(&session_id, monitor_id))
        })
        .await
    }

    /// Deliver the result of a background sub-agent (see
    /// [`crate::agent::sub_agent::SubAgentSink`]): record it in the stored
    /// `spawn_agent` result, then hand it to the session as a message — a
    /// turn starts when the session is idle, otherwise it is queued for the
    /// running agent's next step. A session that no longer exists swallows
    /// it silently.
    ///
    /// The run that started the agent may not have stored the `spawn_agent`
    /// result yet (it does so after its current tool batch); then nothing is
    /// delivered and this returns `false`, to be retried.
    pub async fn deliver_sub_agent_result(
        &self,
        session_id: String,
        finished: crate::agent::sub_agent::FinishedSubAgent,
    ) -> Result<bool> {
        self.call_session(session_id.clone(), move |ctx| async move {
            deliver_sub_agent_result_impl(&ctx, &session_id, &finished).await
        })
        .await
    }

    /// Cancel a running sub-agent by its tool id. Returns `true` if a
    /// sub-agent was actually cancelled, `false` if it had already finished.
    pub async fn cancel_sub_agent(&self, session_id: String, tool_id: String) -> Result<bool> {
        self.call_control(move |ctx| async move {
            let manager = ctx.manager.lock().await;
            manager.cancel_sub_agent(&session_id, &tool_id)
        })
        .await
    }

    // ========================================================================
    // Skills
    // ========================================================================

    /// List the skills available to a session (across project / user /
    /// system scopes), for the input-area skill picker.
    pub async fn list_skills(&self, session_id: String) -> Result<Vec<SkillCatalogEntry>> {
        self.call_io(move |ctx| async move {
            let project_name = {
                let manager = ctx.manager.lock().await;
                manager
                    .get_session(&session_id)
                    .map(|s| s.session.config.initial_project.clone())
                    .ok_or_else(|| anyhow!("Session {session_id} not found"))?
            };
            let config = SkillsConfig::load();
            let pm = (ctx.runtime.project_manager_factory)();
            Ok(
                discover_session_catalog(pm.as_ref(), &project_name, &config)
                    .into_iter()
                    .map(|(skill, _)| SkillCatalogEntry {
                        name: skill.name,
                        description: skill.description,
                        scope_label: skill.scope.label().to_string(),
                    })
                    .collect(),
            )
        })
        .await
    }

    // ========================================================================
    // Model & sandbox
    // ========================================================================

    pub async fn switch_model(
        &self,
        session_id: String,
        model_name: String,
    ) -> Result<ModelSwitchResult> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let config_system =
                ConfigurationSystem::load().context("Failed to load model configuration")?;
            // Sessions refer to models by key; callers may pass a name.
            let Some(model_name) = config_system.resolve_key(&model_name) else {
                bail!("Model '{model_name}' not found in configuration.");
            };

            // The chosen effort carries over; the new model runs it at its
            // closest supported level.
            let (outcome, effort) = {
                let mut manager = ctx.manager.lock().await;
                let effort = manager
                    .get_session_model_config(&session_id)?
                    .and_then(|config| config.effort);
                let outcome = manager.set_session_model_config(
                    &session_id,
                    Some(SessionModelConfig::new(model_name.clone()).with_effort(effort)),
                )?;
                (outcome, effort)
            };
            if let Some(warning) = &outcome.warning {
                warn!("{}", warning);
            }
            let allowed_models = {
                let manager = ctx.manager.lock().await;
                manager
                    .allowed_models_for_session(&session_id)
                    .unwrap_or_default()
            };
            info!("Switched model for session {session_id} to {model_name}");

            // Fan out the change so every view of this session updates; the
            // warning stays caller-only (it belongs to the interaction).
            let choice = EffortChoice::for_model(&model_name, effort);
            ctx.notify_session(&session_id, UiEvent::UpdateCurrentModel { model_name });
            ctx.notify_session(&session_id, UiEvent::UpdateEffort { choice });
            ctx.notify_session(
                &session_id,
                UiEvent::UpdateAllowedModels {
                    models: allowed_models.clone(),
                },
            );

            Ok(ModelSwitchResult {
                warning: outcome.warning,
                allowed_models,
            })
        })
        .await
    }

    /// Choose the reasoning effort for the session's next runs (`None`: the
    /// model's default).
    pub async fn set_effort(&self, session_id: String, effort: Option<Effort>) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let model_config = {
                let mut manager = ctx.manager.lock().await;
                manager.set_session_effort(&session_id, effort)?
            };
            info!("Set effort for session {session_id} to {effort:?}");
            let choice = EffortChoice::for_model(&model_config.model_name, model_config.effort);
            ctx.notify_session(&session_id, UiEvent::UpdateEffort { choice });
            Ok(())
        })
        .await
    }

    /// Rename the session. The agent no longer names it afterwards; the new
    /// name arrives as `UpdateSessionMetadata`.
    pub async fn rename_session(&self, session_id: String, name: String) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            ctx.manager
                .lock()
                .await
                .rename_session(&session_id, &name)?;
            info!("User renamed session {session_id}");
            Ok(())
        })
        .await
    }

    pub async fn change_sandbox_policy(
        &self,
        session_id: String,
        policy: SandboxPolicy,
    ) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            {
                let mut manager = ctx.manager.lock().await;
                manager.set_session_sandbox_policy(&session_id, policy.clone())?;
            }
            // Fan out the change so every view of this session updates.
            ctx.notify_session(&session_id, UiEvent::UpdateSandboxPolicy { policy });
            Ok(())
        })
        .await
    }

    /// Change when the agent asks for permission before running tools.
    /// Takes effect on the next agent run.
    pub async fn change_permission_tier(
        &self,
        session_id: String,
        tier: tools_core::PermissionTier,
    ) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            {
                let mut manager = ctx.manager.lock().await;
                manager.set_session_permission_tier(&session_id, tier)?;
            }
            // Fan out the change so every view of this session updates.
            ctx.notify_session(&session_id, UiEvent::UpdatePermissionTier { tier });
            Ok(())
        })
        .await
    }

    /// Switch an MCP server (by config name) on or off for a session, which
    /// its project's next sessions follow, and fan out the refreshed list.
    /// Mirrors [`change_permission_tier`].
    ///
    /// [`change_permission_tier`]: Self::change_permission_tier
    pub async fn set_mcp_server_enabled(
        &self,
        session_id: String,
        name: String,
        enabled: bool,
    ) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let servers = {
                let mut manager = ctx.manager.lock().await;
                manager.set_session_mcp_server_enabled(&session_id, &name, enabled)?
            };
            ctx.notify_session(&session_id, UiEvent::UpdateMcpServers { servers });
            Ok(())
        })
        .await
    }

    /// Restart an MCP server (by config name) from a session's MCP menu:
    /// close its connection and connect again within the session's registry,
    /// which the session then holds. Works whatever state the server is in.
    /// Progress arrives as [`UiEvent::McpServerStatusChanged`]. Runs on its
    /// own, as connecting (or the trust prompt of a project's `.mcp.json`)
    /// may take a while; the next agent run of every session picks up the
    /// new connection.
    pub async fn restart_mcp_server(&self, session_id: String, name: String) -> Result<()> {
        self.call_io(move |ctx| async move {
            let (control, req) = Self::mcp_registry_request(&ctx, &session_id).await?;
            let registry = control.restart(&name, req).await;
            ctx.manager
                .lock()
                .await
                .adopt_tool_registry(&session_id, registry);
            Ok(())
        })
        .await
    }

    /// Log an HTTP MCP server (by config name) in through the browser from a
    /// session's MCP menu, then restart it so its tools join the session's
    /// registry. The server may come from the project's trusted `.mcp.json`.
    /// Resolves once the login finished (the user may take minutes in the
    /// browser) and the server reconnected; progress arrives as
    /// [`UiEvent::McpServerStatusChanged`].
    pub async fn login_mcp_server(&self, session_id: String, name: String) -> Result<()> {
        self.call_io(move |ctx| async move {
            let (control, req) = Self::mcp_registry_request(&ctx, &session_id).await?;
            let local_mcp_dir = req.project_dir.as_deref().filter(|_| req.include_local_mcp);
            let server = crate::tools::mcp::resolve_mcp_server(&name, local_mcp_dir)?;
            control.login(&name, &server).await?;
            let registry = control.restart(&name, req).await;
            ctx.manager
                .lock()
                .await
                .adopt_tool_registry(&session_id, registry);
            Ok(())
        })
        .await
    }

    /// Log an HTTP MCP server of the global configuration (by name) in
    /// through the browser, from the MCP settings. Takes the path of
    /// [`login_mcp_server`](Self::login_mcp_server) — answers a waiting
    /// question for the server, joins a login already running — but restarts
    /// nothing: no session asked, so the registries pick the server's tools
    /// up on their next run. Resolves once the login finished.
    pub async fn login_global_mcp_server(&self, name: String) -> Result<()> {
        self.call_io(move |ctx| async move {
            let control = ctx
                .manager
                .lock()
                .await
                .mcp_server_control()
                .ok_or_else(|| anyhow!("MCP servers cannot be managed here"))?;
            let server = crate::tools::mcp::resolve_mcp_server(&name, None)?;
            control.login(&name, &server).await
        })
        .await
    }

    /// Answer the question whether MCP server `name`'s expired login may
    /// open the browser now (see [`UiEvent::McpLoginsRequested`]). The
    /// remaining questions follow as another `McpLoginsRequested`.
    pub async fn answer_mcp_login(&self, name: String, ok: bool) -> Result<()> {
        self.call_io(move |ctx| async move {
            let control = ctx.manager.lock().await.mcp_server_control();
            if let Some(control) = control {
                control.answer_login(&name, ok);
            }
            Ok(())
        })
        .await
    }

    /// The MCP server control and the registry request of a session: its
    /// project, and whether that project's `.mcp.json` is trusted (which may
    /// prompt the user).
    async fn mcp_registry_request(
        ctx: &ServiceCtx,
        session_id: &str,
    ) -> Result<(
        Arc<dyn crate::session::manager::McpServerControl>,
        crate::session::manager::RegistryRequest,
    )> {
        let (control, config, mediator) = {
            let mut manager = ctx.manager.lock().await;
            let control = manager
                .mcp_server_control()
                .ok_or_else(|| anyhow!("MCP servers cannot be managed here"))?;
            manager.ensure_session_loaded(session_id)?;
            let config = manager
                .get_session(session_id)
                .map(|instance| instance.session.config.clone())
                .ok_or_else(|| anyhow!("Session not found: {session_id}"))?;
            let mediator = manager.permission_mediator(session_id)?;
            (control, config, mediator)
        };
        // The trust prompt waits for the user: not under the manager lock.
        let req =
            crate::session::manager::RegistryRequest::for_session(&config, Some(mediator.as_ref()))
                .await;
        Ok((control, req))
    }

    /// Publish the current state of every MCP server as an app-scoped
    /// [`UiEvent::McpServerStatusChanged`], e.g. when a frontend opens its
    /// MCP menu (a server's process may have exited meanwhile).
    pub async fn refresh_mcp_server_statuses(&self) -> Result<()> {
        self.call_io(move |ctx| async move {
            let control = ctx.manager.lock().await.mcp_server_control();
            if let Some(control) = control {
                ctx.events.publish_app(UiEvent::McpServerStatusChanged {
                    statuses: control.statuses(),
                });
                ctx.events.publish_app(UiEvent::McpLoginsRequested {
                    servers: control.login_requests(),
                });
            }
            Ok(())
        })
        .await
    }

    /// Switch a built-in tool group (by id) on or off for a session, which its
    /// project's next sessions follow, and fan out the refreshed list.
    /// Mirrors [`set_mcp_server_enabled`].
    ///
    /// [`set_mcp_server_enabled`]: Self::set_mcp_server_enabled
    pub async fn set_builtin_tool_enabled(
        &self,
        session_id: String,
        id: String,
        enabled: bool,
    ) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let groups = {
                let mut manager = ctx.manager.lock().await;
                manager.set_session_builtin_tool_enabled(&session_id, &id, enabled)?
            };
            ctx.notify_session(&session_id, UiEvent::UpdateBuiltinTools { groups });
            Ok(())
        })
        .await
    }

    /// Answer a pending tool permission request
    /// ([`UiEvent::RequestToolPermission`]). Unknown request ids are ignored
    /// (the request may have been settled by another view or a stop).
    pub async fn respond_permission(
        &self,
        session_id: String,
        request_id: String,
        decision: tools_core::PermissionDecision,
    ) -> Result<()> {
        self.call_control(move |ctx| async move {
            let manager = ctx.manager.lock().await;
            manager.resolve_permission_request(&session_id, &request_id, decision)?;
            Ok(())
        })
        .await
    }

    /// Answer a pending `ask_question` request
    /// ([`UiEvent::RequestUserQuestions`]): `Some` carries one answer per
    /// question, `None` declines. Unknown request ids are ignored.
    pub async fn answer_questions(
        &self,
        session_id: String,
        request_id: String,
        answers: Option<Vec<crate::session::questions::QuestionAnswer>>,
    ) -> Result<()> {
        use crate::session::questions::QuestionOutcome;
        let outcome = match answers {
            Some(answers) => QuestionOutcome::Answered(answers),
            None => QuestionOutcome::Declined,
        };
        self.call_control(move |ctx| async move {
            let manager = ctx.manager.lock().await;
            manager.resolve_question_request(&session_id, &request_id, outcome)?;
            Ok(())
        })
        .await
    }

    // ========================================================================
    // Session branching
    // ========================================================================

    /// Prepare editing a past message: returns its content plus the
    /// transcript truncated to the messages before it.
    pub async fn start_message_edit(
        &self,
        session_id: String,
        node_id: NodeId,
    ) -> Result<MessageEditContext> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let manager = ctx.manager.lock().await;
            let session_instance = manager
                .get_session(&session_id)
                .ok_or_else(|| anyhow!("Session {session_id} not found"))?;
            let node = session_instance
                .session
                .message_nodes
                .get(&node_id)
                .ok_or_else(|| anyhow!("Message node {node_id} not found"))?;

            let message = without_injections(&node.message);
            let content = match &message.content {
                llm::MessageContent::Text(text) => text.clone(),
                llm::MessageContent::Structured(blocks) => blocks
                    .iter()
                    .filter_map(|block| match block {
                        llm::ContentBlock::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            };
            let attachments = match &node.message.content {
                llm::MessageContent::Structured(blocks) => blocks
                    .iter()
                    .filter_map(|block| match block {
                        llm::ContentBlock::Image {
                            media_type, data, ..
                        } => Some(DraftAttachment::Image {
                            content: data.clone(),
                            mime_type: media_type.clone(),
                            width: None,
                            height: None,
                        }),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };

            let messages = session_instance
                .convert_messages_to_ui_data_before(
                    session_instance.session.config.tool_syntax,
                    Some(node_id),
                )
                .unwrap_or_default();
            let tool_results = manager
                .tool_results_ui_data(&session_id)
                .unwrap_or_default();

            Ok(MessageEditContext {
                content,
                attachments,
                edit: session_instance.session.message_edit(node_id),
                transcript: TranscriptData {
                    messages,
                    tool_results,
                },
            })
        })
        .await
    }

    /// Switch the active path to a sibling branch and return the new
    /// transcript.
    pub async fn switch_branch(
        &self,
        session_id: String,
        new_node_id: NodeId,
    ) -> Result<BranchSwitchData> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let mut manager = ctx.manager.lock().await;
            manager
                .switch_session_branch(&session_id, new_node_id)
                .context("Failed to switch branch")?;

            let session_instance = manager
                .get_session(&session_id)
                .ok_or_else(|| anyhow!("Session {session_id} not found after save"))?;
            let transcript = manager.transcript(&session_id)?;
            Ok(BranchSwitchData {
                transcript,
                plan: session_instance.session.plan.clone(),
            })
        })
        .await
    }

    /// Abort a message edit and return the full transcript of the active
    /// path.
    pub async fn cancel_message_edit(&self, session_id: String) -> Result<TranscriptData> {
        self.call_session(session_id.clone(), move |ctx| async move {
            ctx.manager.lock().await.transcript(&session_id)
        })
        .await
    }

    // ========================================================================
    // Git worktrees
    // ========================================================================

    pub async fn list_branches_and_worktrees(&self, session_id: String) -> Result<WorktreeListing> {
        self.call_io(move |ctx| async move {
            let project_root = {
                let manager = ctx.manager.lock().await;
                session_project_root(&manager, &session_id)?
            };

            if !git::GitRepository::is_repo(&project_root) {
                return Ok(WorktreeListing {
                    branches: Vec::new(),
                    worktrees: Vec::new(),
                    current_branch: None,
                    is_git_repo: false,
                });
            }

            let repo =
                git::GitRepository::open(&project_root).context("Failed to open git repository")?;
            let branches = repo.list_branches().context("Failed to list branches")?;
            let current_branch = repo.current_branch();
            let worktrees = match git::worktree::list_worktrees(&repo).await {
                Ok(w) => w,
                Err(e) => {
                    // Non-fatal: return branches without worktree info
                    error!("Failed to list worktrees: {}", e);
                    Vec::new()
                }
            };
            Ok(WorktreeListing {
                branches,
                worktrees,
                current_branch,
                is_git_repo: true,
            })
        })
        .await
    }

    /// Discover the git repositories to review for a session — fast, no
    /// per-repo scanning. Returns `(repo workdir, display label)` pairs.
    ///
    /// Resolves the session's on-disk directory with `effective_project_path`
    /// (worktree-aware). An empty result means "not a git project".
    pub async fn list_review_repos(&self, session_id: String) -> Result<Vec<(PathBuf, String)>> {
        self.call_io(move |ctx| async move {
            let project_root = {
                let manager = ctx.manager.lock().await;
                session_effective_path(&manager, &session_id)?
            };
            tokio::task::spawn_blocking(move || discover_review_repos(&project_root))
                .await
                .context("Review repo scan was aborted")
        })
        .await
    }

    /// Scan a single repo for the Review panel: changed files, diff stats, and
    /// the selector metadata. The ref compared with comes from [`review_base`].
    pub async fn scan_review_repo(
        &self,
        repo_root: PathBuf,
        label: String,
        mode: ReviewMode,
        base_override: Option<String>,
    ) -> Result<RepoReview> {
        self.call_io(move |_ctx| async move {
            let repo =
                git::GitRepository::open(&repo_root).context("Failed to open git repository")?;
            let current_branch = repo.current_branch();
            let base_candidates = repo.list_base_candidates().unwrap_or_default();

            let (files, stats, resolved_base) = match mode {
                ReviewMode::WorkingTree => {
                    let files = repo
                        .changed_files_working_tree()
                        .await
                        .context("Failed to list working-tree changes")?;
                    // Stats are best-effort (e.g. unborn HEAD has no diff base).
                    let stats = repo
                        .diff_stats_working_tree(&files)
                        .await
                        .unwrap_or_default();
                    (files, stats, None)
                }
                ReviewMode::BranchVsBase | ReviewMode::Unpushed => {
                    let resolved = review_base(&repo, mode, base_override, &base_candidates);
                    match &resolved {
                        Some(b) => {
                            let files = repo
                                .changed_files_vs_base(b)
                                .await
                                .with_context(|| format!("Failed to diff against {b}"))?;
                            let stats = repo.diff_stats_vs_base(b).await.unwrap_or_default();
                            (files, stats, resolved)
                        }
                        None => (Vec::new(), git::DiffStats::default(), None),
                    }
                }
            };

            Ok(RepoReview {
                repo_root,
                label,
                current_branch,
                base_candidates,
                base: resolved_base,
                files,
                stats,
                scan_state: ReviewScanState::Done,
            })
        })
        .await
    }

    /// Load both sides of the diff for a single file in the Review panel.
    pub async fn get_review_file_diff(
        &self,
        _session_id: String,
        repo_root: PathBuf,
        mode: ReviewMode,
        base: Option<String>,
        file: git::ChangedFile,
    ) -> Result<git::FileDiffContent> {
        self.call_io(move |_ctx| async move {
            let repo =
                git::GitRepository::open(&repo_root).context("Failed to open git repository")?;

            match mode {
                ReviewMode::WorkingTree => repo
                    .file_diff_working_tree(&file)
                    .await
                    .context("Failed to load working-tree diff"),
                ReviewMode::BranchVsBase | ReviewMode::Unpushed => {
                    let base_candidates = repo.list_base_candidates().unwrap_or_default();
                    let resolved = review_base(&repo, mode, base, &base_candidates)
                        .ok_or_else(|| anyhow!("No base branch available for comparison"))?;
                    repo.file_diff_vs_base(&resolved, &file)
                        .await
                        .context("Failed to load branch-vs-base diff")
                }
            }
        })
        .await
    }

    pub async fn switch_worktree(
        &self,
        session_id: String,
        worktree_path: Option<PathBuf>,
        branch: Option<String>,
    ) -> Result<()> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let mut manager = ctx.manager.lock().await;
            manager.set_session_worktree(&session_id, worktree_path, branch)
        })
        .await
    }

    /// Create (or reuse) a worktree for `branch_name` and switch the session
    /// to it.
    pub async fn create_worktree(
        &self,
        session_id: String,
        branch_name: String,
        base_branch: Option<String>,
    ) -> Result<CreatedWorktree> {
        self.call_session(session_id.clone(), move |ctx| async move {
            let project_root = {
                let manager = ctx.manager.lock().await;
                session_project_root(&manager, &session_id)?
            };
            let repo =
                git::GitRepository::open(&project_root).context("Failed to open git repository")?;

            // Reuse an existing worktree for this branch if there is one.
            let existing = match git::worktree::find_worktree_for_branch(&repo, &branch_name).await
            {
                Ok(existing) => existing,
                Err(e) => {
                    debug!("Could not check existing worktrees: {}", e);
                    None
                }
            };
            let path = match existing {
                Some(worktree) => {
                    info!(
                        "Reusing existing worktree for branch '{}' at {:?}",
                        branch_name, worktree.path
                    );
                    worktree.path
                }
                None => {
                    let worktree_path =
                        git::worktree::suggest_worktree_path(repo.workdir(), &branch_name);
                    git::worktree::create_worktree(
                        &repo.git,
                        repo.workdir(),
                        &worktree_path,
                        &branch_name,
                        base_branch.as_deref(),
                    )
                    .await
                    .context("Failed to create worktree")?
                }
            };

            let mut manager = ctx.manager.lock().await;
            manager
                .set_session_worktree(&session_id, Some(path.clone()), Some(branch_name.clone()))
                .context("Worktree created but failed to update session")?;
            Ok(CreatedWorktree {
                path,
                branch: branch_name,
            })
        })
        .await
    }

    // ========================================================================
    // Projects
    // ========================================================================

    /// Add a new project to projects.json and create an initial session for
    /// it.
    pub async fn add_project(&self, name: String, path: PathBuf) -> Result<AddProjectOutcome> {
        self.call(move |ctx| async move {
            // No-op if this project already exists with the same name & path.
            if let Ok(existing_projects) = crate::config::load_projects()
                && let Some(existing) = existing_projects.get(&name)
            {
                let existing_canonical = existing.path.canonicalize().ok();
                let new_canonical = path.canonicalize().ok();
                let paths_match = match (&existing_canonical, &new_canonical) {
                    (Some(a), Some(b)) => a == b,
                    _ => existing.path == path,
                };
                if paths_match {
                    info!(
                        "Project '{}' already exists with the same path — no-op",
                        name
                    );
                    return Ok(AddProjectOutcome::AlreadyExists);
                }
            }

            save_project(
                &name,
                &Project {
                    path: path.clone(),
                    format_on_save: None,
                },
            )
            .context("Failed to save project")?;

            let mut manager = ctx.manager.lock().await;
            let mut config = manager.new_session_config(Some(path));
            config.initial_project = name.clone();
            let session_id = manager
                .create_session_with_config(None, Some(config), None)
                .context("Project saved but failed to create session")?;
            info!("Created initial session {session_id} for project '{name}'");
            Ok(AddProjectOutcome::Added { session_id })
        })
        .await
    }

    /// Persist a temporary project to projects.json so it becomes a
    /// first-class project.
    pub async fn persist_project(&self, project_name: String) -> Result<()> {
        self.call(move |ctx| async move {
            let path = {
                let manager = ctx.manager.lock().await;
                manager.resolve_project_path(&project_name)
            }
            .ok_or_else(|| {
                anyhow!("Cannot persist project '{project_name}': unable to determine its path")
            })?;

            save_project(
                &project_name,
                &Project {
                    path,
                    format_on_save: None,
                },
            )
            .context("Failed to persist project")?;
            info!("Project '{project_name}' persisted to projects.json");
            Ok(())
        })
        .await
    }
}

/// Resolve the project root path for a session (init_path, not
/// worktree_path).
fn session_project_root(manager: &SessionManager, session_id: &str) -> Result<PathBuf> {
    let session = manager
        .get_session(session_id)
        .ok_or_else(|| anyhow!("Session {session_id} not found"))?;
    session
        .session
        .config
        .init_path
        .clone()
        .ok_or_else(|| anyhow!("Session has no project path configured"))
}

/// Resolve the session's effective on-disk directory (worktree if set, else
/// init_path). This is what the agent actually operates in, so it is the
/// correct root for reviewing changes.
fn session_effective_path(manager: &SessionManager, session_id: &str) -> Result<PathBuf> {
    let session = manager
        .get_session(session_id)
        .ok_or_else(|| anyhow!("Session {session_id} not found"))?;
    session
        .session
        .config
        .effective_project_path()
        .cloned()
        .ok_or_else(|| anyhow!("Session has no project path configured"))
}

/// The ref `mode` compares `HEAD` with. `Unpushed` only ever means the upstream:
/// falling back to another branch would present its diff as unpushed work.
fn review_base(
    repo: &git::GitRepository,
    mode: ReviewMode,
    base: Option<String>,
    candidates: &[String],
) -> Option<String> {
    match mode {
        ReviewMode::WorkingTree => None,
        ReviewMode::BranchVsBase => resolve_review_base(repo, base, candidates),
        ReviewMode::Unpushed => repo.head_upstream(),
    }
}

/// Choose the base ref for `BranchVsBase` mode. Prefers an explicit `base`
/// (validated against candidates), then the current branch's upstream, then
/// the first `origin/*` candidate, then any candidate that is not the current
/// branch.
fn resolve_review_base(
    repo: &git::GitRepository,
    base: Option<String>,
    candidates: &[String],
) -> Option<String> {
    if let Some(base) = base
        && candidates.iter().any(|c| c == &base)
    {
        return Some(base);
    }

    let current = repo.current_branch();

    if let Some(upstream) = repo.head_upstream() {
        return Some(upstream);
    }

    if let Some(origin) = candidates.iter().find(|c| c.starts_with("origin/")) {
        return Some(origin.clone());
    }

    candidates
        .iter()
        .find(|c| current.as_deref() != Some(c.as_str()))
        .cloned()
}

/// Discover the git repositories to review under `root`.
///
/// Returns `(repo workdir, display label)` pairs. If `root` is itself a repo
/// root, that single repo is returned (preserving single-repo behavior).
/// Otherwise `root`'s immediate subdirectories are scanned and each one that is
/// its own repo root is included — no deep recursion. Results are sorted by
/// label.
///
/// `GitRepository::open` discovers *upward*, so a plain child folder inside an
/// upward repo would resolve to that ancestor; the `workdir() == dir` check
/// (both canonicalized) is what pins each entry to an actual repo root.
fn discover_review_repos(root: &Path) -> Vec<(PathBuf, String)> {
    fn is_repo_root(dir: &Path) -> bool {
        let Ok(repo) = git::GitRepository::open(dir) else {
            return false;
        };
        let workdir = repo.workdir();
        match (workdir.canonicalize(), dir.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => workdir == dir,
        }
    }

    fn label_for(dir: &Path) -> String {
        dir.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir.display().to_string())
    }

    if is_repo_root(root) {
        return vec![(root.to_path_buf(), label_for(root))];
    }

    let mut repos: Vec<(PathBuf, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if is_repo_root(&path) {
                let label = label_for(&path);
                repos.push((path, label));
            }
        }
    }
    repos.sort_by_key(|(_, label)| label.to_lowercase());
    repos
}

#[cfg(test)]
mod review_base_tests {
    use super::{ReviewMode, review_base};

    fn git(dir: &std::path::Path, args: &[&str]) {
        let ok = process_env::std_command("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .status()
            .expect("run git")
            .success();
        assert!(ok, "git {args:?} failed");
    }

    #[test]
    fn unpushed_compares_with_the_upstream_or_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q", "-b", "main"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git(dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(dir, &["update-ref", "refs/remotes/origin/other", "HEAD"]);
        let repo = git::GitRepository::open(dir).unwrap();
        let candidates = repo.list_base_candidates().unwrap();
        let chosen = Some("origin/other".to_string());

        // Without upstream, other modes fall back; this one must not.
        assert_eq!(
            review_base(&repo, ReviewMode::Unpushed, chosen.clone(), &candidates),
            None
        );
        assert_eq!(
            review_base(&repo, ReviewMode::BranchVsBase, chosen.clone(), &candidates),
            chosen
        );

        git(
            dir,
            &["remote", "add", "origin", "https://example.com/r.git"],
        );
        git(dir, &["config", "branch.main.remote", "origin"]);
        git(dir, &["config", "branch.main.merge", "refs/heads/main"]);
        let repo = git::GitRepository::open(dir).unwrap();
        assert_eq!(
            review_base(&repo, ReviewMode::Unpushed, chosen, &candidates).as_deref(),
            Some("origin/main")
        );
    }
}

#[cfg(test)]
mod discover_tests {
    use super::discover_review_repos;

    fn git_init(dir: &std::path::Path) {
        let ok = process_env::std_command("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .expect("run git init")
            .success();
        assert!(ok, "git init failed in {}", dir.display());
    }

    #[test]
    fn root_is_repo_returns_single_entry() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let repos = discover_review_repos(tmp.path());
        assert_eq!(repos.len(), 1);
        assert_eq!(
            repos[0].0.canonicalize().unwrap(),
            tmp.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn plain_folder_with_two_child_repos() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("alpha");
        let b = tmp.path().join("beta");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::create_dir(tmp.path().join("plain")).unwrap();
        git_init(&a);
        git_init(&b);
        let repos = discover_review_repos(tmp.path());
        assert_eq!(repos.len(), 2);
        assert_eq!(repos[0].1, "alpha");
        assert_eq!(repos[1].1, "beta");
    }

    #[test]
    fn nested_non_root_child_is_ignored() {
        // A repo at root/outer, with root/outer/inner a plain subdir. Scanning
        // root sees only `outer`; `inner` is never a scanned top-level child,
        // and a plain folder with no repos yields nothing.
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        std::fs::create_dir(&outer).unwrap();
        git_init(&outer);
        std::fs::create_dir(outer.join("inner")).unwrap();

        // Scanning the repo root itself → single entry (the root).
        let repos = discover_review_repos(&outer);
        assert_eq!(repos.len(), 1);

        // A sibling plain folder with no git repos → empty.
        let empty = tmp.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(discover_review_repos(&empty).is_empty());
    }
}

/// The content blocks of a user message: the typed text and attachments, plus
/// the skill's instructions when the message starts with `/<skill-name>` (see
/// [`crate::skills::trigger`]). Invoking a skill records it as active so
/// compaction can remind the model if the injected body is summarised away.
async fn user_message_blocks(
    ctx: &ServiceCtx,
    session_id: &str,
    message: &str,
    attachments: &[DraftAttachment],
) -> Result<Vec<llm::ContentBlock>> {
    let (project_name, project_root) = {
        let mut manager = ctx.manager.lock().await;
        manager.ensure_session_loaded(session_id)?;
        let config = &manager
            .get_session(session_id)
            .ok_or_else(|| anyhow!("Session {session_id} not found"))?
            .session
            .config;
        (
            config.initial_project.clone(),
            config.effective_project_path().cloned(),
        )
    };
    let mut blocks = content_blocks_from(message, attachments, project_root.as_deref());
    // What the user ran in their own terminal meanwhile comes along.
    if let Some(activity) = ctx
        .manager
        .lock()
        .await
        .take_user_terminal_activity(session_id)
    {
        blocks.push(llm::ContentBlock::new_text(activity));
    }
    let pm = (ctx.runtime.project_manager_factory)();
    let Some(payload) =
        resolve_skill_trigger(pm.as_ref(), &project_name, &SkillsConfig::load(), message)
    else {
        return Ok(blocks);
    };
    let payload = payload.context("Failed to load the invoked skill")?;
    blocks.push(llm::ContentBlock::new_text(render_skill_injection(
        &payload,
    )));
    let mut manager = ctx.manager.lock().await;
    if let Err(e) = manager.activate_session_skill(session_id, &payload.name) {
        warn!("Failed to persist active_skills for {session_id}: {e}");
    }
    Ok(blocks)
}

async fn send_user_message_impl(
    ctx: &ServiceCtx,
    session_id: &str,
    message: &str,
    attachments: &[DraftAttachment],
    edited_node_id: Option<NodeId>,
    options: RunOptions,
) -> Result<()> {
    debug!(
        "User message for session {}: {} (with {} attachments, edited_node: {:?})",
        session_id,
        message,
        attachments.len(),
        edited_node_id
    );

    let content_blocks = user_message_blocks(ctx, session_id, message, attachments).await?;
    append_and_run(
        ctx,
        session_id,
        message,
        content_blocks,
        attachments,
        edited_node_id,
        options,
    )
    .await
}

/// Add a user message made of `content_blocks` (shown as `message` with
/// `attachments`) and start a run for it.
async fn append_and_run(
    ctx: &ServiceCtx,
    session_id: &str,
    message: &str,
    content_blocks: Vec<llm::ContentBlock>,
    attachments: &[DraftAttachment],
    edited_node_id: Option<NodeId>,
    options: RunOptions,
) -> Result<()> {
    // First, add the user message to the session and get the new node_id.
    let (new_node_id, branch_info_updates) = {
        let mut manager = ctx.manager.lock().await;
        // Headless dispatch (channel adapters, schedulers) reaches sessions
        // no frontend has opened since the restart — load on demand.
        manager.ensure_session_loaded(session_id)?;
        let cancellation = options.cancellation();
        // Claim the cross-process writer before touching the conversation.
        manager.reserve_agent_run(session_id, cancellation.clone())?;
        let prepared: Result<_> = (|| {
            let node_id = manager
                .add_user_message(session_id, content_blocks, edited_node_id)
                .context("Failed to add user message")?;
            let updates = if edited_node_id.is_some() {
                manager.get_sibling_branch_infos(session_id, node_id)
            } else {
                Vec::new()
            };
            schedule_agent_impl(ctx, &mut manager, session_id, options, cancellation.clone())?;
            Ok((node_id, updates))
        })();
        if let Err(error) = &prepared {
            manager.finish_failed_setup(session_id, &cancellation, format!("{error:#}"));
        }
        prepared?
    };

    // Now display the user message with the correct node_id.
    ctx.notify_session(
        session_id,
        UiEvent::DisplayUserInput {
            content: message.to_string(),
            attachments: attachments.to_vec(),
            node_id: Some(new_node_id),
        },
    );

    // Send branch info updates for all siblings (so they show the branch
    // switcher).
    for (sibling_node_id, branch_info) in branch_info_updates {
        ctx.notify_session(
            session_id,
            UiEvent::UpdateBranchInfo {
                node_id: sibling_node_id,
                branch_info,
            },
        );
    }

    Ok(())
}

/// Behind [`SessionService::send_or_queue_user_message`]: decide
/// send-vs-queue by the session's actual activity state.
async fn send_or_queue_user_message_impl(
    ctx: &ServiceCtx,
    session_id: &str,
    message: &str,
    attachments: &[DraftAttachment],
) -> Result<()> {
    let running = {
        let mut manager = ctx.manager.lock().await;
        // Headless dispatch (channel adapters, schedulers) reaches sessions
        // no frontend has opened since the restart — load on demand.
        manager.ensure_session_loaded(session_id)?;
        let instance = manager
            .get_session(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        !instance.get_activity_state().is_terminal()
    };

    if running {
        let content_blocks = user_message_blocks(ctx, session_id, message, attachments).await?;
        let manager = ctx.manager.lock().await;
        // Unless the run ended meanwhile; then the message starts a turn.
        if manager.queue_user_message_while_running(session_id, content_blocks)? {
            if let Some(summary) = manager.get_pending_message(session_id)? {
                ctx.notify_session(
                    session_id,
                    UiEvent::UpdatePendingMessage {
                        message: Some(summary),
                    },
                );
            }
            return Ok(());
        }
    }

    send_user_message_impl(
        ctx,
        session_id,
        message,
        attachments,
        None,
        RunOptions::default(),
    )
    .await
}

/// Like [`send_or_queue_user_message_impl`] for a background notification
/// (wakeup, monitor event, finished sub-agent): an idle session gets it as
/// the message starting a turn; a running agent finds it in its own queue,
/// so it never mixes with what the user queued. Returns whether it was
/// queued.
async fn send_or_queue_notification_impl(
    ctx: &ServiceCtx,
    session_id: &str,
    message: &str,
) -> Result<bool> {
    let queued = {
        let mut manager = ctx.manager.lock().await;
        manager.ensure_session_loaded(session_id)?;
        manager.queue_notification_while_running(session_id, message)?
    };
    if queued {
        return Ok(true);
    }

    send_user_message_impl(ctx, session_id, message, &[], None, RunOptions::default()).await?;
    Ok(false)
}

async fn try_send_user_message_if_idle_impl(
    ctx: &ServiceCtx,
    session_id: &str,
    message: &str,
    attachments: &[DraftAttachment],
) -> Result<bool> {
    let idle = {
        let mut manager = ctx.manager.lock().await;
        manager.ensure_session_loaded(session_id)?;
        let instance = manager
            .get_session(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        instance.get_activity_state().is_terminal()
    };
    if !idle {
        return Ok(false);
    }

    send_user_message_impl(
        ctx,
        session_id,
        message,
        attachments,
        None,
        RunOptions::default(),
    )
    .await?;
    Ok(true)
}

async fn start_turn_if_idle_impl(
    ctx: &ServiceCtx,
    session_id: String,
    request: crate::session::TurnRequest,
) -> Result<crate::session::TurnDispatch> {
    use crate::session::turn::TurnRecorder;
    use crate::session::{TurnDispatch, TurnHandle};

    // The idle check and the usage baseline for the outcome's token delta
    // come from the same lock scope; commands that start a turn in this
    // session all run in its lane, one after the other, so no other dispatch
    // can slip in before the send below.
    let baseline_usage = {
        let mut manager = ctx.manager.lock().await;
        manager.ensure_session_loaded(&session_id)?;
        let instance = manager
            .get_session(&session_id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {session_id}"))?;
        if !instance.get_activity_state().is_terminal() {
            return Ok(TurnDispatch::Busy);
        }
        instance.calculate_total_usage()
    };

    let (recorder, parts) = TurnRecorder::arm(baseline_usage);
    send_user_message_impl(
        ctx,
        &session_id,
        &request.message,
        &request.attachments,
        None,
        RunOptions {
            tool_scope_override: request.tool_scope,
            turn_recorder: Some(recorder),
            ..Default::default()
        },
    )
    .await?;
    Ok(TurnDispatch::Started(TurnHandle::new(
        session_id,
        parts.turn_id,
        parts.cancellation,
        parts.outcome,
    )))
}

async fn inject_wakeup_impl(
    ctx: &ServiceCtx,
    session_id: &str,
    wakeup_id: u64,
    message: &str,
) -> Result<()> {
    let fired = {
        let mut manager = ctx.manager.lock().await;
        // Session deleted since the wakeup was armed — drop silently.
        if manager.get_session(session_id).is_none() {
            debug!("Wakeup for unknown session {session_id} dropped");
            return Ok(());
        }
        manager.mark_wakeup_fired(session_id, wakeup_id)
    };
    match fired {
        Ok(Some(result)) => ctx.notify_session(
            session_id,
            UiEvent::UpdateToolStatus {
                tool_id: result.tool_id,
                status: result.status,
                message: result.message,
                output: result.output,
                styled_output: None,
                duration_seconds: None,
                images: Vec::new(),
            },
        ),
        Ok(None) => debug!("Wakeup {wakeup_id} has no result in session {session_id}"),
        // The wakeup is still delivered.
        Err(e) => warn!("Failed to record that wakeup {wakeup_id} fired: {e}"),
    }
    send_or_queue_notification_impl(ctx, session_id, message).await?;
    Ok(())
}

/// Sub-agent transcripts are written by their sub-agent only.
fn ensure_not_a_transcript(session_id: &str) -> Result<()> {
    ensure!(
        crate::persistence::layout::sub_agent_parent(session_id).is_none(),
        "This is a sub-agent's transcript; it is read-only"
    );
    Ok(())
}

/// How often, and how long apart, a background result is offered to a
/// session whose run has not stored the `spawn_agent` call yet (an hour).
const SUB_AGENT_DELIVERY_ATTEMPTS: usize = 18_000;
const SUB_AGENT_DELIVERY_RETRY: std::time::Duration = std::time::Duration::from_millis(200);

async fn deliver_sub_agent_result_impl(
    ctx: &ServiceCtx,
    session_id: &str,
    finished: &crate::agent::sub_agent::FinishedSubAgent,
) -> Result<bool> {
    let recorded = {
        let mut manager = ctx.manager.lock().await;
        let Some(instance) = manager.get_session(session_id) else {
            debug!("Sub-agent result for unknown session {session_id} dropped");
            return Ok(true);
        };
        let terminal = instance.get_activity_state().is_terminal();
        // A failed read counts as not stored yet: the next attempt reads again.
        let stored = manager
            .is_tool_call_stored(session_id, &finished.tool_id)
            .unwrap_or_else(|e| {
                warn!("Failed to read session {session_id}: {e}");
                false
            });
        if !stored && !terminal {
            return Ok(false);
        }
        manager.mark_sub_agent_finished(session_id, &finished.tool_id, &finished.ui_output)
    };
    match recorded {
        Ok(Some(result)) => ctx.notify_session(
            session_id,
            UiEvent::UpdateToolStatus {
                tool_id: result.tool_id,
                status: result.status,
                message: result.message,
                output: result.output,
                styled_output: None,
                duration_seconds: None,
                images: Vec::new(),
            },
        ),
        Ok(None) => debug!(
            "Sub-agent #{} has no stored result in session {session_id}",
            finished.agent_id
        ),
        // The result is still delivered.
        Err(e) => warn!(
            "Failed to record the result of sub-agent #{}: {e}",
            finished.agent_id
        ),
    }
    let queued = send_or_queue_notification_impl(ctx, session_id, &finished.message()).await?;
    // Started a turn: the result is in the history, its agent is done. A
    // queued one leaves the list when the running agent takes it.
    if !queued {
        let manager = ctx.manager.lock().await;
        if let Some(instance) = manager.get_session(session_id)
            && instance
                .running_sub_agents
                .remove_delivered(&[finished.agent_id])
        {
            ctx.notify_session(
                session_id,
                UiEvent::UpdateRunningSubAgents {
                    session_id: session_id.to_string(),
                    agents: instance.running_sub_agents.list(),
                },
            );
        }
    }
    Ok(true)
}

#[async_trait::async_trait]
impl crate::agent::sub_agent::SubAgentSink for SessionService {
    async fn finished(
        &self,
        session_id: &str,
        finished: crate::agent::sub_agent::FinishedSubAgent,
    ) {
        let agent_id = finished.agent_id;
        // Wait for the run that started the agent to store its result; it
        // does so at the latest when it ends.
        for _ in 0..SUB_AGENT_DELIVERY_ATTEMPTS {
            match self
                .deliver_sub_agent_result(session_id.to_string(), finished.clone())
                .await
            {
                Ok(true) => return,
                Ok(false) => tokio::time::sleep(SUB_AGENT_DELIVERY_RETRY).await,
                Err(e) => {
                    warn!("Failed to deliver sub-agent #{agent_id} to session {session_id}: {e}");
                    return;
                }
            }
        }
        warn!("Gave up delivering sub-agent #{agent_id} to session {session_id}");
    }
}

/// Whether an agent run is going on in `session_id` (loading the session if
/// needed).
async fn session_busy(ctx: &ServiceCtx, session_id: &str) -> Result<bool> {
    let mut manager = ctx.manager.lock().await;
    manager.ensure_session_loaded(session_id)?;
    let instance = manager
        .get_session(session_id)
        .ok_or_else(|| anyhow!("Session not found: {session_id}"))?;
    Ok(!instance.get_activity_state().is_terminal())
}

async fn resume_session_impl(ctx: &ServiceCtx, session_id: &str) -> Result<()> {
    debug!("ResumeSession requested for {}", session_id);

    // Refuse to resume if an agent is already running for this session, or
    // if it's locked by another instance. Clear a prior Errored state so the
    // UI doesn't keep the error banner.
    {
        let mut manager = ctx.manager.lock().await;
        if manager.is_agent_locked_externally(session_id) {
            bail!("Cannot resume: another instance is running this session.");
        }
        if let Some(instance) = manager.get_session(session_id)
            && !instance.get_activity_state().is_terminal()
        {
            bail!("Cannot resume: agent is already running for this session.");
        }
        if let Some(session) = manager.get_session_mut(session_id)
            && matches!(
                session.get_activity_state(),
                crate::session::instance::SessionActivityState::Errored { .. }
            )
        {
            session.set_activity_state(crate::session::instance::SessionActivityState::Idle);
        }
    }

    start_agent_impl(ctx, session_id, RunOptions::default()).await
}

/// The model config an agent run will use: the session's own, referring to
/// the model by key (sessions from before model keys name it by display
/// name) — unless it records a model the configuration no longer offers,
/// then the default model. Without
/// the fallback such a session is permanently undispatchable, which
/// headless channels (no model picker) cannot recover from. The caller
/// persists the result, so the session heals.
fn runnable_model_config(
    session_config: SessionModelConfig,
    default_model_name: &str,
    resolve_key: impl Fn(&str) -> Option<String>,
) -> SessionModelConfig {
    if let Some(key) = resolve_key(&session_config.model_name) {
        return SessionModelConfig::new(key).with_effort(session_config.effort);
    }
    warn!(
        "Session records unknown model '{}'; falling back to '{default_model_name}'",
        session_config.model_name
    );
    SessionModelConfig::new(default_model_name.to_string()).with_effort(session_config.effort)
}

/// Start the agent loop for a session against its current message history.
async fn start_agent_impl(ctx: &ServiceCtx, session_id: &str, options: RunOptions) -> Result<()> {
    let mut manager = ctx.manager.lock().await;
    let cancellation = options.cancellation();
    manager.reserve_agent_run(session_id, cancellation.clone())?;
    let result = schedule_agent_impl(ctx, &mut manager, session_id, options, cancellation.clone());
    if let Err(error) = &result {
        manager.finish_failed_setup(session_id, &cancellation, format!("{error:#}"));
    }
    result
}

/// How a run started by the service differs from an ordinary user turn.
#[derive(Default)]
struct RunOptions {
    /// Restrict the run to the tools carrying this scope's capability tag.
    tool_scope_override: Option<crate::tools::core::ToolScope>,
    /// The outcome tee of a controller-started turn.
    turn_recorder: Option<Arc<crate::session::turn::TurnRecorder>>,
    task: RunTask,
}

impl RunOptions {
    /// The run's cancellation token: the turn recorder's, when there is one.
    fn cancellation(&self) -> tools_core::RunCancellation {
        self.turn_recorder
            .as_ref()
            .map(|recorder| recorder.cancellation.clone())
            .unwrap_or_default()
    }
}

fn schedule_agent_impl(
    ctx: &ServiceCtx,
    manager: &mut SessionManager,
    session_id: &str,
    options: RunOptions,
    cancellation: tools_core::RunCancellation,
) -> Result<()> {
    let RunOptions {
        tool_scope_override,
        turn_recorder,
        task,
    } = options;
    // Caller owns the reservation and handles synchronous setup failures.
    let loader = manager.registry_loader();
    let session_config = manager.get_session_model_config(session_id)?;
    let default_model_name = manager.default_model_name();
    let instance = manager.get_session(session_id).unwrap();
    let run_session_config = instance.session.config.clone();
    let permission_handler = manager.permission_mediator(session_id)?;
    // The manager owns setup_task; the task must not own the manager back.
    let owner = Arc::downgrade(&ctx.manager);
    let runtime = ctx.runtime.clone();
    let events = ctx.events.clone();
    let github = ctx.pull_requests.client();
    let session_id = session_id.to_string();
    let task_session = session_id.clone();
    let task = tokio::spawn(async move {
        use futures::FutureExt;

        // Everything that may take long or wait for the user: the LLM
        // client, the MCP trust prompt, the tool registry. Abandoned the
        // moment the run is cancelled.
        let prepare = async {
            let mut session_config =
                session_config.ok_or_else(|| anyhow!("Session has no model configuration"))?;
            let original_model = session_config.model_name.clone();
            if let Ok(config) = ConfigurationSystem::load() {
                session_config =
                    runnable_model_config(session_config, &default_model_name, |model| {
                        config.resolve_key(model)
                    });
            }
            let llm_client = match &runtime.llm_client_factory {
                Some(factory) => {
                    let factory = factory.clone();
                    let model = session_config.model_name.clone();
                    // A synchronous injected constructor must not stall the backend.
                    tokio::task::spawn_blocking(move || factory(&model)).await??
                }
                None => {
                    create_llm_client_from_model(
                        &session_config.model_name,
                        session_config.effort,
                        runtime.playback_path.clone(),
                        runtime.fast_playback,
                        runtime.record_path.clone(),
                    )
                    .await?
                }
            };
            let registry = loader(
                crate::session::manager::RegistryRequest::for_session(
                    &run_session_config,
                    Some(permission_handler.as_ref()),
                )
                .await,
            )
            .await;
            Ok::<_, anyhow::Error>((llm_client, registry, session_config, original_model))
        };
        let prepared = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(tools_core::Cancelled.into()),
            result = std::panic::AssertUnwindSafe(prepare).catch_unwind() => {
                result.unwrap_or_else(|_| Err(anyhow!("Run preparation panicked")))
            }
        };

        // Committing the run mutates the manager and therefore runs to
        // completion once started; it checks for cancellation itself.
        let commit = |(llm_client, registry, session_config, original_model): (
            Box<dyn llm::LLMProvider>,
            Arc<crate::tools::core::ToolRegistry>,
            SessionModelConfig,
            String,
        )| {
            let owner = owner.clone();
            let cancellation = cancellation.clone();
            let turn_recorder = turn_recorder.clone();
            let task_session = task_session.clone();
            let events = events.clone();
            async move {
                let owner = owner
                    .upgrade()
                    .ok_or_else(|| anyhow!("Session service shut down"))?;
                let mut manager = owner.lock().await;
                // Stop/delete may have won while preparation was in flight.
                cancellation.check()?;
                // Persist a fallback only while the selection still matches the
                // one captured at reservation. A newer selection belongs to the next run.
                if session_config.model_name != original_model {
                    manager.persist_model_fallback(
                        &task_session,
                        &original_model,
                        &session_config,
                    )?;
                }
                events.publish_ui(
                    &task_session,
                    UiEvent::UpdateMcpServers {
                        servers: crate::tools::mcp_selection::session_mcp_servers(
                            &run_session_config,
                        ),
                    },
                );
                events.publish_ui(
                    &task_session,
                    UiEvent::UpdateBuiltinTools {
                        groups: crate::tools::builtin_selection::session_builtin_tools(
                            &run_session_config,
                        ),
                    },
                );
                manager
                    .start_reserved_agent_for_session(
                        &task_session,
                        llm_client,
                        (runtime.project_manager_factory)(),
                        (runtime.command_executor_factory)(&task_session),
                        Some(permission_handler.clone()),
                        tool_scope_override,
                        turn_recorder,
                        registry,
                        cancellation,
                        crate::session::manager::RunConfig {
                            session: run_session_config,
                            model: Some(session_config),
                            task,
                            sub_agent_llm: runtime.side_client_factory(),
                            github: Some(github),
                        },
                    )
                    .await
            }
        };
        let result = match prepared {
            Ok(prepared) => commit(prepared).await,
            Err(error) => Err(error),
        };

        if let Err(error) = result {
            let message = format!("Failed to start agent: {error:#}");
            if let Some(owner) = owner.upgrade() {
                owner.lock().await.finish_failed_setup(
                    &task_session,
                    &cancellation,
                    message.clone(),
                );
            }
            if let Some(recorder) = turn_recorder {
                recorder.finish(Some(message), None);
            }
        }
    });
    manager.get_session_mut(&session_id).unwrap().setup_task = Some(task);
    Ok(())
}

type LaneSender = tokio::sync::mpsc::UnboundedSender<(Command, tokio::sync::OwnedSemaphorePermit)>;

/// A lane: one task that runs its commands strictly in arrival order. Lives
/// until the worker shuts down; a lane per session id is cheap.
fn spawn_lane(ctx: ServiceCtx) -> LaneSender {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some((command, permit)) = rx.recv().await {
            run_command(ctx.clone(), command, permit).await;
        }
    });
    tx
}

/// Run one command, containing a panic so it fails only its own caller.
async fn run_command(ctx: ServiceCtx, command: Command, permit: tokio::sync::OwnedSemaphorePermit) {
    use futures::FutureExt;
    let _ = std::panic::AssertUnwindSafe(command(ctx))
        .catch_unwind()
        .await;
    drop(permit);
}

mod browsers;
mod files;
pub use files::{
    DirEntry, DirListing, EntryKind, FileContent, ProjectDir, ProjectFile, ProjectFiles,
    TreeWatcher,
};
mod lifecycle;
mod new_context;
mod pull_requests;

#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod stored_output_tests;
#[cfg(test)]
mod sub_agent_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The background notifications waiting for `session_id`'s next step,
    /// as the transcript would show them.
    pub(super) async fn queued_notifications(
        manager: &Arc<Mutex<SessionManager>>,
        session_id: &str,
    ) -> Option<String> {
        let manager = manager.lock().await;
        let instance = manager.get_session(session_id).unwrap();
        let pending = instance.pending_notifications.lock().unwrap();
        pending
            .as_deref()
            .map(crate::utils::content::text_summary_from_blocks)
    }
    use crate::mocks::{MockLLMProvider, PendingLLMProvider, create_test_response_text};
    use crate::persistence::FileSessionPersistence;
    use crate::session::SessionConfig;
    use crate::session::wakeup::wakeup_message;

    pub(super) fn test_service_with_manager(
        root: &std::path::Path,
    ) -> (SessionService, Arc<Mutex<SessionManager>>) {
        let events = EventStream::new();
        let persistence = FileSessionPersistence::new_with_root_dir(root.to_path_buf());
        let manager = Arc::new(Mutex::new(SessionManager::new(
            persistence,
            SessionConfig::default(),
            "test-model".to_string(),
            crate::tools::test_registry(),
            events.clone(),
        )));
        let runtime = Arc::new(AgentRuntimeOptions {
            record_path: None,
            playback_path: None,
            fast_playback: false,
            command_executor_factory: Arc::new(|_| {
                Box::new(crate::mocks::create_command_executor_mock())
            }),
            project_manager_factory: default_project_manager_factory(),
            llm_client_factory: None,
            pull_requests: None,
        });
        let (service, worker) = SessionService::new(manager.clone(), runtime, events);
        tokio::spawn(worker);
        (service, manager)
    }

    fn test_service(root: &std::path::Path) -> SessionService {
        test_service_with_manager(root).0
    }

    /// One scripted turn per run: the text is streamed like a real provider
    /// would, with a small token usage so outcomes can be checked.
    pub(super) fn scripted_turn(text: &'static str) -> LlmClientFactory {
        Arc::new(move |_| {
            let response = llm::LLMResponse {
                content: vec![llm::ContentBlock::new_text(text)],
                usage: llm::Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                },
                rate_limit_info: None,
                stop_reason: None,
            };
            Ok(Box::new(
                MockLLMProvider::new(vec![Ok(response)]).streaming(),
            ))
        })
    }

    /// Service whose agent runs use the injected LLM factory instead of the
    /// configured providers.
    pub(super) fn test_service_with_llm(
        root: &std::path::Path,
        factory: LlmClientFactory,
    ) -> (SessionService, Arc<Mutex<SessionManager>>) {
        let events = EventStream::new();
        let persistence = FileSessionPersistence::new_with_root_dir(root.to_path_buf());
        let manager = Arc::new(Mutex::new(SessionManager::new(
            persistence,
            SessionConfig::default(),
            "test-model".to_string(),
            crate::tools::test_registry(),
            events.clone(),
        )));
        let runtime = Arc::new(AgentRuntimeOptions {
            record_path: None,
            playback_path: None,
            fast_playback: false,
            command_executor_factory: Arc::new(|_| {
                Box::new(crate::mocks::create_command_executor_mock())
            }),
            project_manager_factory: default_project_manager_factory(),
            llm_client_factory: Some(factory),
            pull_requests: None,
        });
        let (service, worker) = SessionService::new(manager.clone(), runtime, events);
        tokio::spawn(worker);
        (service, manager)
    }

    /// Service whose pull request reads go through `source` (a scripted
    /// GitHub transport).
    pub(super) fn test_service_with_pull_requests(
        root: &std::path::Path,
        source: PullRequestSource,
    ) -> (SessionService, Arc<Mutex<SessionManager>>) {
        let events = EventStream::new();
        let persistence = FileSessionPersistence::new_with_root_dir(root.to_path_buf());
        let manager = Arc::new(Mutex::new(SessionManager::new(
            persistence,
            SessionConfig::default(),
            "test-model".to_string(),
            crate::tools::test_registry(),
            events.clone(),
        )));
        let runtime = Arc::new(AgentRuntimeOptions {
            record_path: None,
            playback_path: None,
            fast_playback: false,
            command_executor_factory: Arc::new(|_| {
                Box::new(crate::mocks::create_command_executor_mock())
            }),
            project_manager_factory: default_project_manager_factory(),
            llm_client_factory: None,
            pull_requests: Some(source),
        });
        let (service, worker) = SessionService::new(manager.clone(), runtime, events);
        tokio::spawn(worker);
        (service, manager)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setup_is_reserved_and_control_stays_responsive() {
        use crate::session::{TurnDispatch, TurnRequest, TurnStatus};
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_llm(tmp.path(), scripted_turn("done"));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        manager.lock().await.set_tool_registry_provider({
            let entered = entered.clone();
            let release = release.clone();
            Arc::new(move |_| {
                let entered = entered.clone();
                let release = release.clone();
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    crate::tools::test_registry()
                })
            })
        });
        let id = service.create_session(None, None).await.unwrap();
        let other = service.create_session(None, None).await.unwrap();
        let first = tokio::spawn({
            let service = service.clone();
            let id = id.clone();
            async move {
                service
                    .start_turn_if_idle(id, TurnRequest::text("first"))
                    .await
            }
        });
        entered.notified().await;
        // Every check is bounded; release the fixture even on RED so no task hangs.
        let second = tokio::time::timeout(
            Duration::from_millis(500),
            service.start_turn_if_idle(id.clone(), TurnRequest::text("second")),
        )
        .await;
        let unrelated = tokio::time::timeout(
            Duration::from_millis(500),
            service.queue_user_message(other, "unrelated".into(), vec![]),
        )
        .await;
        let stopped =
            tokio::time::timeout(Duration::from_millis(500), service.request_stop(id.clone()))
                .await;
        release.notify_waiters();
        assert!(
            matches!(second, Ok(Ok(TurnDispatch::Busy))),
            "pending setup must reserve the run, without blocking dispatch"
        );
        assert!(unrelated.is_ok(), "setup blocked another session");
        assert!(stopped.is_ok(), "setup blocked stop");
        let TurnDispatch::Started(handle) = first.await.unwrap().unwrap() else {
            panic!("first busy")
        };
        let outcome = tokio::time::timeout(Duration::from_secs(2), handle.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.status, TurnStatus::Cancelled);
        assert!(!service.is_session_busy(id).await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_interrupts_a_provider_without_chunks() {
        use crate::session::{TurnDispatch, TurnRequest, TurnStatus};
        let tmp = tempfile::tempdir().unwrap();
        let (service, _) =
            test_service_with_llm(tmp.path(), PendingLLMProvider::default().into_factory());
        let id = service.create_session(None, None).await.unwrap();
        let TurnDispatch::Started(handle) = service
            .start_turn_if_idle(id.clone(), TurnRequest::text("wait"))
            .await
            .unwrap()
        else {
            panic!("busy")
        };
        service.request_stop(id.clone()).await.unwrap();
        let outcome =
            tokio::time::timeout(std::time::Duration::from_millis(500), handle.wait()).await;
        service.terminate_agent(id).await.unwrap();
        assert_eq!(
            outcome
                .expect("stop must wake a pending provider")
                .unwrap()
                .status,
            TurnStatus::Cancelled
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn send_now_stops_the_run_and_answers_the_queued_message() {
        use crate::session::{TurnDispatch, TurnRequest};
        let tmp = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (service, manager) = test_service_with_llm(
            tmp.path(),
            Arc::new(move |_| {
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    // The first run never gets an answer: it is stuck.
                    Ok(Box::new(PendingLLMProvider::default()))
                } else {
                    Ok(Box::new(
                        MockLLMProvider::new(vec![Ok(create_test_response_text("answered"))])
                            .streaming(),
                    ))
                }
            }),
        );
        let id = service.create_session(None, None).await.unwrap();
        let TurnDispatch::Started(_stuck) = service
            .start_turn_if_idle(id.clone(), TurnRequest::text("first"))
            .await
            .unwrap()
        else {
            panic!("busy")
        };
        service
            .queue_user_message(id.clone(), "do this instead".into(), Vec::new())
            .await
            .unwrap();

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            service.send_queued_message_now(id.clone()),
        )
        .await
        .expect("send now must not wait for the stuck run")
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while service.is_session_busy(id.clone()).await.unwrap() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let manager = manager.lock().await;
        let instance = manager.get_session(&id).unwrap();
        assert!(instance.pending_message.lock().unwrap().is_none());
        let messages: Vec<String> = FileSessionPersistence::new_with_root_dir(tmp.path().into())
            .load_chat_session(&id)
            .unwrap()
            .unwrap()
            .get_active_messages_cloned()
            .iter()
            .map(|message| format!("{:?}", message.content))
            .collect();
        let queued = messages
            .iter()
            .position(|m| m.contains("do this instead"))
            .unwrap_or_else(|| panic!("the queued message is missing: {messages:#?}"));
        assert!(
            messages[queued..].iter().any(|m| m.contains("answered")),
            "{messages:#?}"
        );
    }

    /// GPUI calls send now from its own executor, which has no tokio timers:
    /// the wait for the stopped run must happen on the backend runtime.
    #[test]
    fn send_now_works_from_outside_the_tokio_runtime() {
        use crate::session::{TurnDispatch, TurnRequest};
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (service, manager) = runtime.block_on(async {
            test_service_with_llm(
                tmp.path(),
                Arc::new(move |_| {
                    if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        Ok(Box::new(PendingLLMProvider::default()))
                    } else {
                        Ok(Box::new(
                            MockLLMProvider::new(vec![Ok(create_test_response_text("answered"))])
                                .streaming(),
                        ))
                    }
                }),
            )
        });
        let (id, _stuck) = runtime.block_on(async {
            let id = service.create_session(None, None).await.unwrap();
            let TurnDispatch::Started(stuck) = service
                .start_turn_if_idle(id.clone(), TurnRequest::text("first"))
                .await
                .unwrap()
            else {
                panic!("busy")
            };
            service
                .queue_user_message(id.clone(), "do this instead".into(), Vec::new())
                .await
                .unwrap();
            (id, stuck)
        });

        futures::executor::block_on(service.send_queued_message_now(id.clone())).unwrap();

        runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while service.is_session_busy(id.clone()).await.unwrap() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let manager = manager.lock().await;
            let instance = manager.get_session(&id).unwrap();
            assert!(instance.pending_message.lock().unwrap().is_none());
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_old_turn_handle_does_not_stop_a_new_run() {
        use crate::session::{TurnDispatch, TurnRequest};
        let tmp = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (service, manager) = test_service_with_llm(
            tmp.path(),
            Arc::new(move |_| {
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    Ok(Box::new(
                        MockLLMProvider::new(vec![Ok(create_test_response_text("first done"))])
                            .streaming(),
                    ))
                } else {
                    Ok(Box::new(PendingLLMProvider::default()))
                }
            }),
        );
        let id = service.create_session(None, None).await.unwrap();
        let TurnDispatch::Started(old) = service
            .start_turn_if_idle(id.clone(), TurnRequest::text("first"))
            .await
            .unwrap()
        else {
            panic!("busy")
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while service.is_session_busy(id.clone()).await.unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let TurnDispatch::Started(_new) = service
            .start_turn_if_idle(id.clone(), TurnRequest::text("second"))
            .await
            .unwrap()
        else {
            panic!("busy")
        };
        old.cancel().await.unwrap();
        let stopped = manager
            .lock()
            .await
            .get_session(&id)
            .unwrap()
            .cancellation
            .is_cancelled();
        service.terminate_agent(id).await.unwrap();
        assert!(!stopped, "an old turn handle cancelled its successor");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn start_turn_if_idle_resolves_the_exact_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, _) =
            test_service_with_llm(tmp.path(), scripted_turn("Considered it carefully; done."));
        let id = service.create_session(None, None).await.unwrap();

        let dispatch = service
            .start_turn_if_idle(
                id.clone(),
                crate::session::TurnRequest::text("please do the thing"),
            )
            .await
            .unwrap();
        let handle = match dispatch {
            crate::session::TurnDispatch::Started(handle) => handle,
            crate::session::TurnDispatch::Busy => panic!("fresh session reported busy"),
        };
        assert_eq!(handle.session_id(), id);

        let outcome = handle.wait().await.unwrap();
        assert_eq!(outcome.status, crate::session::TurnStatus::Completed);
        assert_eq!(outcome.final_response, "Considered it carefully; done.");
        assert_eq!(outcome.usage.llm_requests, 1);
        assert!(!outcome.user_preempted);
        // The token delta comes from the persisted-state notifications.
        let tokens = outcome.usage.tokens.expect("usage recorded");
        assert_eq!(tokens.output_tokens, 5);

        // The turn is over: the session is idle again and a second turn gets
        // a distinct turn id.
        match service
            .start_turn_if_idle(id.clone(), crate::session::TurnRequest::text("again"))
            .await
            .unwrap()
        {
            crate::session::TurnDispatch::Started(second) => {
                assert_ne!(second.turn_id(), outcome.turn_id);
                let _ = second.wait().await.unwrap();
            }
            crate::session::TurnDispatch::Busy => panic!("session still busy after outcome"),
        }
    }

    #[tokio::test]
    async fn start_turn_if_idle_refuses_a_busy_session_without_queueing() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let id = service.create_session(None, None).await.unwrap();
        {
            let mut manager = manager.lock().await;
            manager
                .get_session_mut(&id)
                .unwrap()
                .set_activity_state(crate::session::instance::SessionActivityState::AgentRunning);
        }

        match service
            .start_turn_if_idle(id.clone(), crate::session::TurnRequest::text("nope"))
            .await
            .unwrap()
        {
            crate::session::TurnDispatch::Busy => {}
            crate::session::TurnDispatch::Started(_) => panic!("dispatched into a busy session"),
        }
        // Nothing was appended or queued.
        let snapshot = service.load_session(id.clone(), None).await.unwrap();
        assert!(snapshot.messages.is_empty());
        assert_eq!(service.take_pending_message(id).await.unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failing_turn_still_resolves_with_a_failed_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, _) = test_service_with_llm(
            tmp.path(),
            Arc::new(|_model| {
                Ok(Box::new(crate::mocks::MockLLMProvider::new(vec![Err(
                    anyhow::anyhow!("model exploded"),
                )])))
            }),
        );
        let id = service.create_session(None, None).await.unwrap();

        let handle = match service
            .start_turn_if_idle(id, crate::session::TurnRequest::text("try"))
            .await
            .unwrap()
        {
            crate::session::TurnDispatch::Started(handle) => handle,
            crate::session::TurnDispatch::Busy => panic!("fresh session reported busy"),
        };
        match handle.wait().await.unwrap().status {
            crate::session::TurnStatus::Failed { error } => {
                assert!(
                    error.contains("model exploded"),
                    "unexpected error: {error}"
                )
            }
            status => panic!("expected Failed, got {status:?}"),
        }
    }

    #[tokio::test]
    async fn create_list_delete_session_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());

        let id = service
            .create_session(Some("first".to_string()), None)
            .await
            .unwrap();

        let sessions = service.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, id);
        assert_eq!(sessions[0].name, "first");

        service.delete_session(id).await.unwrap();
        assert!(service.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn create_session_in_a_project_gets_the_default_model() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());

        let id = service
            .create_session(None, Some("project".to_string()))
            .await
            .unwrap();

        let model_config = manager.lock().await.get_session_model_config(&id).unwrap();
        assert_eq!(model_config.unwrap().model_name, "test-model");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn start_fresh_session_keeps_the_history_and_copies_the_settings() {
        use crate::session::{TurnDispatch, TurnRequest};
        let tmp = tempfile::tempdir().unwrap();
        let (service, _) = test_service_with_llm(tmp.path(), scripted_turn("done"));
        let id = service.create_session(None, None).await.unwrap();
        service
            .change_permission_tier(id.clone(), tools_core::PermissionTier::AllTools)
            .await
            .unwrap();
        service
            .change_sandbox_policy(id.clone(), SandboxPolicy::ReadOnly)
            .await
            .unwrap();
        let TurnDispatch::Started(handle) = service
            .start_turn_if_idle(id.clone(), TurnRequest::text("task"))
            .await
            .unwrap()
        else {
            panic!("busy")
        };
        handle.wait().await.unwrap();

        let fresh = service.start_fresh_session(id.clone()).await.unwrap();
        assert_ne!(fresh, id);

        let old = service.load_session(id, None).await.unwrap();
        assert_eq!(old.messages.len(), 2, "the old session keeps its history");
        let new = service.load_session(fresh, None).await.unwrap();
        assert!(new.messages.is_empty());
        assert_eq!(new.permission_tier, tools_core::PermissionTier::AllTools);
        assert_eq!(new.sandbox_policy, SandboxPolicy::ReadOnly);
        assert_eq!(new.current_model, old.current_model);
    }

    #[tokio::test]
    async fn set_effort_persists_for_the_next_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        service
            .set_effort(id.clone(), Some(llm::capabilities::Effort::Low))
            .await
            .unwrap();

        let config = manager
            .lock()
            .await
            .get_session_model_config(&id)
            .unwrap()
            .unwrap();
        assert_eq!(config.model_name, "test-model");
        assert_eq!(config.effort, Some(llm::capabilities::Effort::Low));
    }

    #[tokio::test]
    async fn load_session_returns_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());

        let id = service.create_session(None, None).await.unwrap();
        let snapshot = service.load_session(id.clone(), None).await.unwrap();

        assert_eq!(snapshot.session_id, id);
        assert_eq!(snapshot.current_model, "test-model");
        assert!(snapshot.messages.is_empty());
        // The canonical connect sequence renders the snapshot state.
        assert!(snapshot
            .connect_events()
            .iter()
            .any(|e| matches!(e, UiEvent::UpdateCurrentModel { model_name } if model_name == "test-model")));
    }

    #[tokio::test]
    async fn load_unknown_session_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());
        let err = service
            .load_session("does-not-exist".to_string(), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does-not-exist"));
    }

    #[tokio::test]
    async fn queue_and_take_pending_message() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let id = service.create_session(None, None).await.unwrap();
        manager
            .lock()
            .await
            .get_session_mut(&id)
            .unwrap()
            .set_activity_state(crate::session::instance::SessionActivityState::AgentRunning);

        let pending = service
            .queue_user_message(id.clone(), "hello".to_string(), Vec::new())
            .await
            .unwrap();
        assert_eq!(pending.as_deref(), Some("hello"));

        // Queueing again appends.
        let pending = service
            .queue_user_message(id.clone(), "world".to_string(), Vec::new())
            .await
            .unwrap();
        assert_eq!(pending.as_deref(), Some("hello\n\nworld"));

        // Taking it for edit clears the queue.
        let taken = service.take_pending_message(id.clone()).await.unwrap();
        assert_eq!(taken.as_deref(), Some("hello\n\nworld"));
        assert_eq!(service.take_pending_message(id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn inject_wakeup_into_unknown_session_is_dropped_silently() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());
        service
            .inject_wakeup("gone".to_string(), 1, wakeup_message(1, "x"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn inject_wakeup_queues_while_agent_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        {
            let mut manager = manager.lock().await;
            manager
                .get_session_mut(&id)
                .unwrap()
                .set_activity_state(crate::session::instance::SessionActivityState::AgentRunning);
        }

        service
            .inject_wakeup(id.clone(), 1, wakeup_message(1, "check"))
            .await
            .unwrap();

        assert_eq!(
            queued_notifications(&manager, &id).await.as_deref(),
            Some(wakeup_message(1, "check").as_str())
        );
        assert_eq!(service.take_pending_message(id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn notifications_stay_apart_from_the_users_pending_message() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let id = service.create_session(None, None).await.unwrap();
        manager
            .lock()
            .await
            .get_session_mut(&id)
            .unwrap()
            .set_activity_state(crate::session::instance::SessionActivityState::AgentRunning);

        service
            .queue_user_message(id.clone(), "One more thing".into(), vec![])
            .await
            .unwrap();
        let job = crate::session::monitor::job_exited_message(7, "make", Some(0));
        service
            .inject_notification(id.clone(), job.clone())
            .await
            .unwrap();

        assert_eq!(
            queued_notifications(&manager, &id).await.as_deref(),
            Some(job.as_str())
        );
        // Editing the pending message takes only what the user typed.
        assert_eq!(
            service.take_pending_message(id.clone()).await.unwrap(),
            Some("One more thing".to_string())
        );
        assert_eq!(
            queued_notifications(&manager, &id).await.as_deref(),
            Some(job.as_str())
        );
    }

    #[tokio::test]
    async fn notifications_queue_while_running_and_vanish_for_unknown_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        service
            .inject_notification("gone".to_string(), "[monitor #1] x\ny".to_string())
            .await
            .unwrap();

        let id = service.create_session(None, None).await.unwrap();
        manager
            .lock()
            .await
            .get_session_mut(&id)
            .unwrap()
            .set_activity_state(crate::session::instance::SessionActivityState::AgentRunning);
        let first = crate::session::monitor::monitor_event_message(1, "ci", &["red".into()], 0);
        let second = crate::session::monitor::job_exited_message(7, "make", Some(0));
        service
            .inject_notification(id.clone(), first.clone())
            .await
            .unwrap();
        service
            .inject_notification(id.clone(), second.clone())
            .await
            .unwrap();

        let pending = queued_notifications(&manager, &id).await.unwrap();
        assert!(
            pending.contains(&first) && pending.contains(&second),
            "{pending}"
        );
        assert_eq!(service.take_pending_message(id).await.unwrap(), None);
        let parsed = crate::session::monitor::parse_notification_messages(&pending).unwrap();
        assert_eq!(parsed.len(), 2);
    }

    #[tokio::test]
    async fn snapshot_lists_the_running_monitors() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let handle = crate::session::monitor::MonitorHandle::new(
            crate::mocks::RecordingMonitorSink::default(),
            None,
        );
        manager.lock().await.set_monitor_handle(handle.clone());
        let id = service.create_session(None, None).await.unwrap();

        let (output_sink, output) = crate::session::monitor::monitor_output();
        let mut config = pty_session::PtySpawnConfig::shell_command("echo ready; sleep 30");
        config.tty = false;
        config.output_sink = Some(output_sink);
        handle.start(
            id.clone(),
            0,
            crate::session::monitor::MonitorStart {
                description: "ci".into(),
                command_line: "echo ready; sleep 30".into(),
                timeout: std::time::Duration::from_secs(60),
                process: std::sync::Arc::new(pty_session::PtySession::spawn(config).unwrap()),
                output,
            },
        );

        let snapshot = service.load_session(id.clone(), None).await.unwrap();
        assert_eq!(snapshot.active_monitors.len(), 1);
        assert_eq!(snapshot.active_monitors[0].description, "ci");
        assert!(snapshot.connect_events().iter().any(|event| matches!(
            event,
            UiEvent::UpdateActiveMonitors { monitors, .. } if monitors.len() == 1
        )));

        // What it printed can be read back while it runs.
        let output = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let output = service.monitor_output(id.clone(), 1).await.unwrap();
                if output.as_ref().is_some_and(|lines| !lines.is_empty()) {
                    break output.unwrap();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the monitor's output");
        assert_eq!(output[0].text, "ready");
        assert_eq!(service.monitor_output(id.clone(), 2).await.unwrap(), None);

        assert!(service.stop_monitor(id.clone(), 1).await.unwrap());
        assert!(!service.stop_monitor(id.clone(), 1).await.unwrap());
        assert_eq!(service.monitor_output(id, 1).await.unwrap(), None);
    }

    /// A stored `schedule_wakeup` result for wakeup `wakeup_id`, armed by
    /// `armed_by`.
    fn store_wakeup_result(
        root: &std::path::Path,
        session_id: &str,
        wakeup_id: u64,
        armed_by: &str,
    ) {
        let output = crate::tools::impls::wakeup::ScheduleWakeupOutput {
            wakeup_id,
            delay_seconds: 60,
            fires_at: Some(chrono::Utc::now()),
            armed_by: Some(armed_by.to_string()),
            fired_at: None,
        };
        FileSessionPersistence::new_with_root_dir(root.to_path_buf())
            .update_entry(session_id, |session| {
                session
                    .tool_executions
                    .push(agent_core::SerializedToolExecution {
                        tool_request: agent_core::ToolRequest {
                            id: format!("wake-{wakeup_id}"),
                            name: "schedule_wakeup".into(),
                            input: serde_json::json!({}),
                            start_offset: None,
                            end_offset: None,
                        },
                        tool_name: "schedule_wakeup".into(),
                        result_json: serde_json::to_value(&output)?,
                        spilled: None,
                    });
                Ok(())
            })
            .unwrap();
    }

    fn stored_fired_at(root: &std::path::Path, session_id: &str, tool_id: &str) -> Option<String> {
        let session = FileSessionPersistence::new_with_root_dir(root.to_path_buf())
            .load_chat_session(session_id)
            .unwrap()
            .unwrap();
        let exec = session
            .tool_executions
            .iter()
            .find(|exec| exec.tool_request.id == tool_id)
            .unwrap();
        exec.result_json
            .get("fired_at")
            .map(|fired_at| fired_at.to_string())
    }

    #[tokio::test]
    async fn snapshot_lists_the_wakeups_still_to_fire() {
        struct NullSink;
        #[async_trait::async_trait]
        impl crate::session::wakeup::WakeupSink for NullSink {
            async fn fire(&self, _session_id: &str, _wakeup_id: u64, _message: &str) {}
        }
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let handle = crate::session::wakeup::spawn_wakeup_scheduler(NullSink, None);
        manager.lock().await.set_wakeup_handle(handle.clone());
        let id = service.create_session(None, None).await.unwrap();

        handle.arm(
            id.clone(),
            0,
            std::time::Duration::from_secs(600),
            "check".into(),
        );
        tokio::task::yield_now().await;
        let snapshot = service.load_session(id.clone(), None).await.unwrap();

        assert_eq!(snapshot.armed_wakeups.len(), 1);
        assert_eq!(snapshot.armed_wakeups[0].prompt, "check");
        assert!(snapshot.connect_events().iter().any(|event| matches!(
            event,
            UiEvent::UpdateArmedWakeups { wakeups, .. } if wakeups.len() == 1
        )));
    }

    #[tokio::test]
    async fn fired_wakeup_is_recorded_in_its_result_and_shown() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());
        let id = service.create_session(None, None).await.unwrap();
        let here = crate::session::wakeup::process_instance();
        store_wakeup_result(tmp.path(), &id, 1, here);
        // The same id, armed by a process before a restart.
        store_wakeup_result(tmp.path(), &id, 2, "earlier-process");

        let mut subscription = service.subscribe();
        let _ = service
            .inject_wakeup(id.clone(), 1, wakeup_message(1, "check"))
            .await;
        let _ = service
            .inject_wakeup(id.clone(), 2, wakeup_message(2, "check"))
            .await;

        assert!(stored_fired_at(tmp.path(), &id, "wake-1").is_some());
        assert_eq!(stored_fired_at(tmp.path(), &id, "wake-2"), None);
        loop {
            let event = subscription.recv().await.unwrap();
            if let crate::session::event_stream::EventPayload::Ui(UiEvent::UpdateToolStatus {
                tool_id,
                output,
                ..
            }) = event.payload
            {
                assert_eq!(tool_id, "wake-1");
                let output = crate::tools::impls::wakeup::ScheduleWakeupOutput::from_ui_output(
                    &output.unwrap(),
                )
                .unwrap();
                assert!(output.fired_at.is_some());
                break;
            }
        }
    }

    #[tokio::test]
    async fn inject_wakeup_into_idle_session_adds_the_message() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        // Starting the turn fails in this harness (no real LLM client), but
        // the injected message must land in the history either way — exactly
        // like a user message sent to an idle session.
        let _ = service
            .inject_wakeup(id.clone(), 1, wakeup_message(1, "check"))
            .await;

        let snapshot = service.load_session(id, None).await.unwrap();
        assert_eq!(snapshot.messages.len(), 1);
    }

    #[tokio::test]
    async fn sub_agent_numbers_continue_above_existing_transcripts() {
        let tmp = tempfile::tempdir().unwrap();
        let id = {
            let service = test_service(tmp.path());
            service.create_session(None, None).await.unwrap()
        };
        // Transcripts of agents the history never recorded.
        let store = FileSessionPersistence::new_with_root_dir(tmp.path().to_path_buf());
        for agent in [1, 4] {
            let transcript = crate::persistence::ChatSession::new_empty(
                crate::persistence::layout::sub_agent_session_id(&id, agent),
                format!("Sub-agent #{agent}"),
                Default::default(),
                None,
            );
            store.clone().create_chat_session(&transcript).unwrap();
        }

        // After a restart, the next agent is #5.
        let (service, manager) = test_service_with_manager(tmp.path());
        service.load_session(id.clone(), None).await.unwrap();
        let next = manager
            .lock()
            .await
            .get_session(&id)
            .unwrap()
            .running_sub_agents
            .register("t1", "look", true);
        assert_eq!(next, 5);
    }

    #[tokio::test]
    async fn send_or_queue_queues_while_agent_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        {
            let mut manager = manager.lock().await;
            manager
                .get_session_mut(&id)
                .unwrap()
                .set_activity_state(crate::session::instance::SessionActivityState::AgentRunning);
        }

        service
            .send_or_queue_user_message(id.clone(), "while busy".to_string(), Vec::new())
            .await
            .unwrap();

        let pending = service.take_pending_message(id).await.unwrap();
        assert_eq!(pending.as_deref(), Some("while busy"));
    }

    #[tokio::test]
    async fn try_send_if_idle_refuses_busy_session_without_queueing_or_appending() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let id = service.create_session(None, None).await.unwrap();
        {
            let mut manager = manager.lock().await;
            manager
                .get_session_mut(&id)
                .unwrap()
                .set_activity_state(crate::session::instance::SessionActivityState::AgentRunning);
        }

        let started = service
            .try_send_user_message_if_idle(id.clone(), "controller turn".to_string(), Vec::new())
            .await
            .unwrap();

        assert!(!started);
        assert_eq!(
            service.take_pending_message(id.clone()).await.unwrap(),
            None
        );
        let snapshot = service.load_session(id, None).await.unwrap();
        assert!(snapshot.messages.is_empty());
    }

    #[tokio::test]
    async fn is_session_busy_reads_the_authoritative_activity_state() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        // A freshly created session is idle.
        assert!(!service.is_session_busy(id.clone()).await.unwrap());

        // Flip the live state to running; the probe reflects it even though no
        // activity event was published to any mirror.
        {
            let mut manager = manager.lock().await;
            manager
                .get_session_mut(&id)
                .unwrap()
                .set_activity_state(crate::session::instance::SessionActivityState::AgentRunning);
        }
        assert!(service.is_session_busy(id.clone()).await.unwrap());
    }

    #[tokio::test]
    async fn send_or_queue_sends_to_an_idle_session() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        // Starting the turn fails in this harness (no real LLM client), but
        // the message must land in the history — exactly like a plain send.
        let _ = service
            .send_or_queue_user_message(id.clone(), "while idle".to_string(), Vec::new())
            .await;

        let snapshot = service.load_session(id.clone(), None).await.unwrap();
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(
            service.take_pending_message(id).await.unwrap(),
            None,
            "nothing may sit in the queue when the session was idle"
        );
    }

    /// The restart case for headless dispatch: the session exists on disk
    /// but no frontend has loaded it into the manager. A message arriving
    /// for it (channel adapter, scheduler) must load it on demand instead
    /// of failing with "Session not found".
    #[tokio::test]
    async fn dispatch_loads_a_persisted_session_after_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let id = {
            let service = test_service(tmp.path());
            let id = service.create_session(None, None).await.unwrap();
            // Give the session a message so the next startup's
            // empty-session cleanup does not remove it.
            let _ = service
                .send_or_queue_user_message(id.clone(), "first".to_string(), Vec::new())
                .await;
            id
        };

        // A fresh service over the same store — nothing is resident.
        let service = test_service(tmp.path());
        let _ = service
            .send_or_queue_user_message(id.clone(), "after restart".to_string(), Vec::new())
            .await;
        let snapshot = service.load_session(id, None).await.unwrap();
        assert_eq!(snapshot.messages.len(), 2);

        // Same restart case for the plain send path (the scheduler's).
        let tmp = tempfile::tempdir().unwrap();
        let id = {
            let service = test_service(tmp.path());
            let id = service.create_session(None, None).await.unwrap();
            let _ = service
                .send_user_message(id.clone(), "first".to_string(), Vec::new(), None)
                .await;
            id
        };
        let service = test_service(tmp.path());
        let _ = service
            .send_user_message(id.clone(), "after restart".to_string(), Vec::new(), None)
            .await;
        let snapshot = service.load_session(id, None).await.unwrap();
        assert_eq!(snapshot.messages.len(), 2);
    }

    #[test]
    fn runnable_model_config_falls_back_when_the_model_vanished() {
        let kept = runnable_model_config(
            SessionModelConfig::new("provider/known".to_string()),
            "default",
            |model| (model == "provider/known").then(|| model.to_string()),
        );
        assert_eq!(kept.model_name, "provider/known");

        let by_name = runnable_model_config(
            SessionModelConfig::new("Known Model".to_string()),
            "default",
            |model| (model == "Known Model").then(|| "provider/known".to_string()),
        );
        assert_eq!(
            by_name.model_name, "provider/known",
            "named models heal to their key"
        );

        let replaced = runnable_model_config(
            SessionModelConfig::new("vanished".to_string()).with_effort(Some(Effort::Max)),
            "default",
            |_| None,
        );
        assert_eq!(replaced.model_name, "default");
        assert_eq!(
            replaced.effort,
            Some(Effort::Max),
            "the effort carries over"
        );
    }

    #[tokio::test]
    async fn send_or_queue_to_unknown_session_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());
        // Unlike a wakeup (fire-and-forget), a channel adapter must learn
        // that its dispatch target is gone.
        assert!(
            service
                .send_or_queue_user_message("gone".to_string(), "hi".to_string(), Vec::new())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn command_notifications_reach_stream_subscribers() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        let mut subscription = service.subscribe();
        service.clear_session_error(id.clone()).await.unwrap();

        // The notification arrives session-tagged on the broadcast stream.
        loop {
            let event = subscription.recv().await.unwrap();
            if matches!(
                event.payload,
                crate::session::event_stream::EventPayload::Ui(
                    UiEvent::UpdateSessionActivityState { .. }
                )
            ) {
                assert_eq!(event.session_id.as_deref(), Some(id.as_str()));
                break;
            }
        }
    }

    #[tokio::test]
    async fn request_stop_sets_session_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        // Unknown session errors.
        assert!(service.request_stop("nope".to_string()).await.is_err());

        service.request_stop(id).await.unwrap();
    }

    #[tokio::test]
    async fn start_message_edit_unknown_session_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());
        let err = service
            .start_message_edit("nope".to_string(), 1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[tokio::test]
    async fn service_reports_stopped_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let events = EventStream::new();
        let persistence = FileSessionPersistence::new_with_root_dir(tmp.path().to_path_buf());
        let manager = Arc::new(Mutex::new(SessionManager::new(
            persistence,
            SessionConfig::default(),
            "test-model".to_string(),
            crate::tools::test_registry(),
            events.clone(),
        )));
        let runtime = Arc::new(AgentRuntimeOptions {
            record_path: None,
            playback_path: None,
            fast_playback: false,
            command_executor_factory: Arc::new(|_| {
                Box::new(crate::mocks::create_command_executor_mock())
            }),
            project_manager_factory: default_project_manager_factory(),
            llm_client_factory: None,
            pull_requests: None,
        });
        let (service, worker) = SessionService::new(manager, runtime, events);
        drop(worker); // never spawned

        let err = service.list_sessions().await.unwrap_err();
        assert!(err.to_string().contains("not running"));
    }

    #[tokio::test]
    async fn commands_execute_in_submission_order() {
        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());

        // Fire several creates concurrently and make sure each gets its own
        // typed reply (no cross-talk between concurrent callers).
        let mut handles = Vec::new();
        for i in 0..5 {
            let service = service.clone();
            handles.push(tokio::spawn(async move {
                service.create_session(Some(format!("s{i}")), None).await
            }));
        }
        let mut ids = std::collections::HashSet::new();
        for handle in handles {
            ids.insert(handle.await.unwrap().unwrap());
        }
        assert_eq!(ids.len(), 5);
        assert_eq!(service.list_sessions().await.unwrap().len(), 5);
    }

    #[tokio::test]
    async fn change_permission_tier_persists_and_notifies() {
        use tools_core::PermissionTier;

        let tmp = tempfile::tempdir().unwrap();
        let service = test_service(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        let mut subscription = service.subscribe();
        service
            .change_permission_tier(id.clone(), PermissionTier::AllTools)
            .await
            .unwrap();

        // The change is fanned out to stream subscribers...
        loop {
            let event = subscription.recv().await.unwrap();
            if let crate::session::event_stream::EventPayload::Ui(UiEvent::UpdatePermissionTier {
                tier,
            }) = event.payload
            {
                assert_eq!(tier, PermissionTier::AllTools);
                assert_eq!(event.session_id.as_deref(), Some(id.as_str()));
                break;
            }
        }

        // ...and lands in the snapshot (persisted config).
        let snapshot = service.load_session(id.clone(), None).await.unwrap();
        assert_eq!(snapshot.permission_tier, PermissionTier::AllTools);
        assert!(snapshot.connect_events().iter().any(|e| matches!(
            e,
            UiEvent::UpdatePermissionTier {
                tier: PermissionTier::AllTools
            }
        )));

        // Unknown session errors.
        assert!(
            service
                .change_permission_tier("nope".to_string(), PermissionTier::BypassAll)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn respond_permission_resolves_pending_request() {
        use tools_core::permissions::PermissionDecision;

        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        // Build the same mediator the agent would get and fire a request.
        let mediator = manager.lock().await.permission_mediator(&id).unwrap();

        let mut subscription = service.subscribe();
        let request_task = tokio::spawn(async move {
            let params = serde_json::json!({"paths": ["a.txt"]});
            mediator
                .request_permission(tools_core::PermissionRequest {
                    tool_id: Some("tool-1"),
                    tool_name: "delete_files",
                    reason: tools_core::PermissionRequestReason::ToolInvocation { params: &params },
                })
                .await
        });

        // The prompt arrives on the stream; answer it via the service.
        let request_id = loop {
            let event = subscription.recv().await.unwrap();
            if let crate::session::event_stream::EventPayload::Ui(
                UiEvent::RequestToolPermission { request },
            ) = event.payload
            {
                assert_eq!(request.tool_name, "delete_files");
                break request.request_id;
            }
        };

        service
            .respond_permission(
                id.clone(),
                request_id.clone(),
                PermissionDecision::GrantedOnce,
            )
            .await
            .unwrap();

        assert_eq!(
            request_task.await.unwrap().unwrap(),
            PermissionDecision::GrantedOnce
        );

        // Every view is told the request settled.
        loop {
            let event = subscription.recv().await.unwrap();
            if let crate::session::event_stream::EventPayload::Ui(
                UiEvent::ToolPermissionRequestResolved { request_id: rid },
            ) = event.payload
            {
                assert_eq!(rid, request_id);
                break;
            }
        }
    }

    #[tokio::test]
    async fn answer_questions_resolves_pending_request() {
        use crate::session::questions::{
            QuestionAnswer, QuestionOption, QuestionOutcome, UserQuestion, UserQuestionRequest,
        };

        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_manager(tmp.path());
        let id = service.create_session(None, None).await.unwrap();

        // Build the same publisher the agent would talk to and ask.
        let publisher = {
            let manager = manager.lock().await;
            manager
                .get_session(&id)
                .unwrap()
                .create_publisher(manager.event_stream().clone(), None)
        };
        let mut subscription = service.subscribe();
        let question = UserQuestion {
            question: "Which database?".to_string(),
            header: "Database".to_string(),
            options: ["Postgres", "SQLite"]
                .into_iter()
                .map(|label| QuestionOption {
                    label: label.to_string(),
                    description: String::new(),
                })
                .collect(),
            multi_select: false,
        };
        let ask_task = tokio::spawn(async move {
            publisher
                .ask_questions(UserQuestionRequest::new(
                    Some("tool-1".to_string()),
                    vec![question],
                ))
                .await
        });

        let request_id = loop {
            let event = subscription.recv().await.unwrap();
            if let crate::session::event_stream::EventPayload::Ui(UiEvent::RequestUserQuestions {
                request,
            }) = event.payload
            {
                assert_eq!(request.tool_id.as_deref(), Some("tool-1"));
                break request.request_id;
            }
        };
        // Open requests are part of the snapshot for late-connecting views.
        let snapshot = service.load_session(id.clone(), None).await.unwrap();
        assert_eq!(snapshot.pending_questions.len(), 1);

        let answers = vec![QuestionAnswer {
            selected: vec!["SQLite".to_string()],
            comment: "keep it embedded".to_string(),
        }];
        service
            .answer_questions(id.clone(), request_id.clone(), Some(answers.clone()))
            .await
            .unwrap();
        assert_eq!(
            ask_task.await.unwrap().unwrap(),
            QuestionOutcome::Answered(answers)
        );

        loop {
            let event = subscription.recv().await.unwrap();
            if let crate::session::event_stream::EventPayload::Ui(
                UiEvent::UserQuestionsResolved { request_id: rid },
            ) = event.payload
            {
                assert_eq!(rid, request_id);
                break;
            }
        }
    }

    // ------------------------------------------------------------------
    // Explicit skill invocation: `/<skill-name> <request>`
    // ------------------------------------------------------------------

    /// A service whose sessions live in project `proj` at `project_root`,
    /// which defines the skill `demo`.
    fn test_service_with_skill(
        root: &std::path::Path,
        project_root: &std::path::Path,
        factory: LlmClientFactory,
    ) -> (SessionService, Arc<Mutex<SessionManager>>) {
        let skill_dir = project_root.join(".agents/skills/demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo skill.\n---\nFollow the demo steps.",
        )
        .unwrap();
        let events = EventStream::new();
        let persistence = FileSessionPersistence::new_with_root_dir(root.to_path_buf());
        let manager = Arc::new(Mutex::new(SessionManager::new(
            persistence,
            SessionConfig::default(),
            "test-model".to_string(),
            crate::tools::test_registry(),
            events.clone(),
        )));
        let project_root = project_root.to_path_buf();
        let runtime = Arc::new(AgentRuntimeOptions {
            record_path: None,
            playback_path: None,
            fast_playback: false,
            command_executor_factory: Arc::new(|_| {
                Box::new(crate::mocks::create_command_executor_mock())
            }),
            project_manager_factory: Arc::new(move || {
                let explorer = crate::mocks::MockExplorer::new(Default::default(), None)
                    .with_root(project_root.clone());
                Box::new(
                    crate::mocks::MockProjectManager::default().with_project_path(
                        "proj",
                        project_root.clone(),
                        Box::new(explorer),
                    ),
                )
            }),
            llm_client_factory: Some(factory),
            pull_requests: None,
        });
        let (service, worker) = SessionService::new(manager.clone(), runtime, events);
        tokio::spawn(worker);
        (service, manager)
    }

    async fn create_proj_session(service: &SessionService) -> String {
        let mut config = service.session_config_template().await.unwrap();
        config.initial_project = "proj".to_string();
        service
            .create_session_with_config(None, config, None)
            .await
            .unwrap()
    }

    /// The texts of the first user message on the session's active path.
    async fn first_user_texts(manager: &Arc<Mutex<SessionManager>>, id: &str) -> Vec<String> {
        let manager = manager.lock().await;
        let session = &manager.get_session(id).unwrap().session;
        let node = session
            .active_path
            .iter()
            .map(|node_id| &session.message_nodes[node_id])
            .find(|node| node.message.role == llm::MessageRole::User)
            .expect("a user message");
        match &node.message.content {
            llm::MessageContent::Text(text) => vec![text.clone()],
            llm::MessageContent::Structured(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    llm::ContentBlock::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect(),
        }
    }

    /// The user's terminal end to end, with a bash that reads no user
    /// configuration: what the user runs on their own comes along with the
    /// next message; a suggested command's result starts a turn.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn user_terminal_reports_commands_to_the_agent() {
        use std::time::Duration;
        if !std::path::Path::new("/bin/bash").exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_llm(tmp.path(), scripted_turn("done"));
        let id = service.create_session(None, None).await.unwrap();
        let connection = service
            .open_user_terminal_with(
                id.clone(),
                Some((80, 24)),
                Some("/bin/bash".into()),
                vec![("HOME".into(), home.path().to_string_lossy().into_owned())],
            )
            .await
            .unwrap();
        let terminal = manager.lock().await.user_terminal(&id).unwrap();
        terminal.wait_for_prompt(Duration::from_secs(10)).await;

        // A command of the user's own: nothing starts, it waits for the next
        // message.
        connection.handle.write(b"echo on-my-own\r");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !terminal.has_unseen_commands() {
            assert!(std::time::Instant::now() < deadline, "command not seen");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        service
            .send_user_message(id.clone(), "what did I do?".into(), vec![], None)
            .await
            .unwrap();
        let texts = first_user_texts(&manager, &id).await;
        assert_eq!(texts[0], "what did I do?");
        assert!(crate::injection::is_injection(&texts[1]), "{texts:?}");
        assert!(
            texts[1].contains("$ echo on-my-own\n(exit code 0"),
            "{texts:?}"
        );
        // The turn the message started ends.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !manager
            .lock()
            .await
            .get_session(&id)
            .unwrap()
            .get_activity_state()
            .is_terminal()
        {
            assert!(std::time::Instant::now() < deadline, "the turn did not end");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // A suggested command, run by the user: its result is a message.
        let mut subscription = service.subscribe();
        service
            .run_suggested_command(id.clone(), "tool-7".into(), "echo suggested".into())
            .await
            .unwrap();
        let finished = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = subscription.recv().await.unwrap();
                if let crate::session::event_stream::EventPayload::Ui(
                    UiEvent::SuggestedCommandFinished { tool_id, exit_code },
                ) = event.payload
                {
                    break (tool_id, exit_code);
                }
            }
        })
        .await
        .expect("no SuggestedCommandFinished");
        assert_eq!(finished, ("tool-7".to_string(), Some(0)));
        let message = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = subscription.recv().await.unwrap();
                if let crate::session::event_stream::EventPayload::Ui(UiEvent::DisplayUserInput {
                    content,
                    ..
                }) = event.payload
                {
                    break content;
                }
            }
        })
        .await
        .expect("no notification message");
        assert!(
            message
                .starts_with("[terminal] echo suggested\nThe user ran the command you suggested"),
            "{message}"
        );
        assert!(message.ends_with("\nsuggested"), "{message}");

        drop(terminal);
        service.close_user_terminal(id.clone()).await.unwrap();
        assert!(manager.lock().await.user_terminal(&id).is_none());
        assert!(!connection.handle.is_open());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn skill_trigger_with_request_injects_the_skill_body() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let (service, manager) =
            test_service_with_skill(tmp.path(), project.path(), scripted_turn("done"));
        let id = create_proj_session(&service).await;
        let mut subscription = service.subscribe();

        service
            .send_user_message(id.clone(), "/demo tidy up foo.rs".into(), vec![], None)
            .await
            .unwrap();

        // The transcript shows what the user typed, not the skill body.
        loop {
            let event = subscription.recv().await.unwrap();
            if let crate::session::event_stream::EventPayload::Ui(UiEvent::DisplayUserInput {
                content,
                ..
            }) = event.payload
            {
                assert_eq!(content, "/demo tidy up foo.rs");
                break;
            }
        }

        // The model gets the request plus the skill in the same user message.
        let texts = first_user_texts(&manager, &id).await;
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert_eq!(texts[0], "/demo tidy up foo.rs");
        assert!(crate::injection::is_injection(&texts[1]));
        assert!(texts[1].contains("Follow the demo steps."));

        let active = manager
            .lock()
            .await
            .get_session(&id)
            .unwrap()
            .session
            .active_skills
            .clone();
        assert_eq!(active, vec!["demo".to_string()]);
        service.terminate_agent(id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_slash_token_is_sent_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let (service, manager) =
            test_service_with_skill(tmp.path(), project.path(), scripted_turn("done"));
        let id = create_proj_session(&service).await;

        service
            .send_user_message(id.clone(), "/nope tidy up".into(), vec![], None)
            .await
            .unwrap();

        assert_eq!(first_user_texts(&manager, &id).await, ["/nope tidy up"]);
        service.terminate_agent(id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_skill_trigger_injects_but_shows_only_the_request() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let provider = PendingLLMProvider::default();
        let entered = provider.entered.clone();
        let (service, manager) =
            test_service_with_skill(tmp.path(), project.path(), provider.into_factory());
        let id = create_proj_session(&service).await;
        service
            .send_user_message(id.clone(), "first".into(), vec![], None)
            .await
            .unwrap();
        // Queue only once the run waits on the model; before that, its loop
        // would take the queued message itself.
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .unwrap();

        let summary = service
            .queue_user_message(id.clone(), "/demo then this".into(), vec![])
            .await
            .unwrap();
        assert_eq!(summary.as_deref(), Some("/demo then this"));

        let pending = {
            let manager = manager.lock().await;
            let instance = manager.get_session(&id).unwrap();
            instance.pending_message.lock().unwrap().clone().unwrap()
        };
        assert!(pending.iter().any(|block| matches!(
            block,
            llm::ContentBlock::Text { text, .. } if crate::injection::is_injection(text)
        )));

        // Taking the message back for editing yields the typed text only.
        let taken = service.take_pending_message(id.clone()).await.unwrap();
        assert_eq!(taken.as_deref(), Some("/demo then this"));
        service.request_stop(id.clone()).await.unwrap();
        service.terminate_agent(id).await.unwrap();
    }

    /// Runs whose first model request fails (like a content filter
    /// rejecting the message), the ones after it answer.
    fn failing_then_answering() -> LlmClientFactory {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Arc::new(move |_| {
            let response = if runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Err(anyhow!("blocked by the content filter"))
            } else {
                Ok(crate::mocks::create_test_response_text("done"))
            };
            Ok(Box::new(MockLLMProvider::new(vec![response]).streaming()))
        })
    }

    async fn wait_until_idle(service: &SessionService, id: &str) {
        for _ in 0..200 {
            let snapshot = service.load_session(id.to_string(), None).await.unwrap();
            if snapshot.activity_state.is_terminal() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("session {id} did not become idle");
    }

    fn user_text(node: &crate::persistence::MessageNode) -> String {
        match &node.message.content {
            llm::MessageContent::Text(text) => text.clone(),
            llm::MessageContent::Structured(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    llm::ContentBlock::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect(),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn editing_the_unanswered_last_message_replaces_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_llm(tmp.path(), failing_then_answering());
        let id = service.create_session(None, None).await.unwrap();
        service
            .send_user_message(id.clone(), "rejected".into(), vec![], None)
            .await
            .unwrap();
        wait_until_idle(&service, &id).await;
        let node_id = {
            let manager = manager.lock().await;
            *manager
                .get_session(&id)
                .unwrap()
                .session
                .active_path
                .last()
                .unwrap()
        };

        let edit = service
            .start_message_edit(id.clone(), node_id)
            .await
            .unwrap();
        assert_eq!(edit.content, "rejected");
        assert_eq!(
            edit.edit,
            MessageEdit {
                node_id,
                in_place: true
            }
        );
        assert!(edit.transcript.messages.is_empty());

        service
            .send_user_message(id.clone(), "rephrased".into(), vec![], Some(node_id))
            .await
            .unwrap();
        wait_until_idle(&service, &id).await;

        let manager = manager.lock().await;
        let session = &manager.get_session(&id).unwrap().session;
        assert_eq!(session.active_path[0], node_id);
        assert_eq!(user_text(&session.message_nodes[&node_id]), "rephrased");
        assert!(
            session
                .message_nodes
                .values()
                .all(|node| user_text(node) != "rejected"),
            "the rejected message is gone, not kept as a branch"
        );
        assert_eq!(session.get_branch_info(node_id), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn editing_an_answered_first_message_branches_from_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_llm(tmp.path(), scripted_turn("done"));
        let id = service.create_session(None, None).await.unwrap();
        service
            .send_user_message(id.clone(), "first".into(), vec![], None)
            .await
            .unwrap();
        wait_until_idle(&service, &id).await;
        let first = {
            let manager = manager.lock().await;
            manager.get_session(&id).unwrap().session.active_path[0]
        };

        let edit = service.start_message_edit(id.clone(), first).await.unwrap();
        assert_eq!(
            edit.edit,
            MessageEdit {
                node_id: first,
                in_place: false
            }
        );
        assert!(edit.transcript.messages.is_empty());

        service
            .send_user_message(id.clone(), "second try".into(), vec![], Some(first))
            .await
            .unwrap();
        wait_until_idle(&service, &id).await;

        let manager = manager.lock().await;
        let session = &manager.get_session(&id).unwrap().session;
        let edited = session.active_path[0];
        assert_ne!(edited, first);
        assert_eq!(user_text(&session.message_nodes[&edited]), "second try");
        assert_eq!(session.message_nodes[&edited].parent_id, None);
        let branches = session.get_branch_info(edited).unwrap();
        assert_eq!(branches.sibling_ids, vec![first, edited]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn editing_a_skill_message_restores_the_typed_text() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let (service, manager) =
            test_service_with_skill(tmp.path(), project.path(), scripted_turn("done"));
        let id = create_proj_session(&service).await;
        service
            .send_user_message(id.clone(), "/demo tidy up foo.rs".into(), vec![], None)
            .await
            .unwrap();

        let node_id = {
            let manager = manager.lock().await;
            let session = &manager.get_session(&id).unwrap().session;
            *session
                .active_path
                .iter()
                .find(|n| session.message_nodes[n].message.role == llm::MessageRole::User)
                .unwrap()
        };
        let edit = service
            .start_message_edit(id.clone(), node_id)
            .await
            .unwrap();
        assert_eq!(edit.content, "/demo tidy up foo.rs");

        // The transcript up to (excluding) the edited node is unaffected; the
        // snapshot of the whole session shows the typed text only.
        let snapshot = service.load_session(id.clone(), None).await.unwrap();
        let user_texts: Vec<String> = snapshot
            .messages
            .iter()
            .filter(|m| m.role == crate::ui::ui_events::MessageRole::User)
            .flat_map(|m| m.fragments.iter())
            .filter_map(|f| match f {
                crate::ui::DisplayFragment::PlainText(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            user_texts
                .iter()
                .all(|t| !t.contains("Follow the demo steps.")),
            "{user_texts:?}"
        );
        assert!(
            user_texts
                .iter()
                .any(|t| t.contains("/demo tidy up foo.rs"))
        );
        service.terminate_agent(id).await.unwrap();
    }
}
