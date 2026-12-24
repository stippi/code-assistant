//! Starting the core for a frontend.
//!
//! Every frontend builds its [`SessionManager`] with [`session_manager`].
//! Frontends that drive sessions through a [`SessionService`] (GPUI, the
//! terminal) then build a [`SessionBackend`] and [`start`](SessionBackend::start)
//! it on the tokio runtime the backend lives on; that installs what lets
//! sessions start turns on their own (wakeups, monitors, background
//! sub-agents, idle handoffs) and the background work that keeps sessions
//! current (lifecycle sweep, goal controller). ACP starts turns only on its
//! client's prompt and runs agents without a service, so it uses the manager
//! alone.
//!
//! What only one frontend does (voice, self-update, warming the registry in
//! the background, the filesystem watcher and its sink) stays in that
//! frontend.

use crate::config::AgentRunConfig;
use crate::persistence::FileSessionPersistence;
use crate::session::service::{AgentRuntimeOptions, CommandExecutorFactory, SessionService};
use crate::session::{SessionConfig, SessionManager, event_stream::EventStream};
use crate::tools::ConfigToolRegistry;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tools_core::ToolRegistry;
use tracing::warn;

/// How often the goal controller looks at the sessions' goals.
const GOAL_CONTROLLER_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// The session manager every frontend starts from: sessions in
/// `persistence`, new ones shaped by `session_template`, tools rebuilt by
/// `registry_provider` at the start of every agent run (so settings edits
/// apply without a restart) and `initial_registry` until then. Sessions
/// follow the configured default model unless the run pinned one.
pub fn session_manager(
    config: &AgentRunConfig,
    persistence: FileSessionPersistence,
    session_template: SessionConfig,
    registry_provider: &Arc<ConfigToolRegistry>,
    initial_registry: Arc<ToolRegistry>,
    events: EventStream,
) -> SessionManager {
    let mut manager = SessionManager::new(
        persistence,
        session_template,
        config.model.clone(),
        initial_registry,
        events,
    );
    manager.set_tool_registry_provider(registry_provider.as_provider());
    if !config.model_pinned {
        manager.follow_configured_default_model();
    }
    manager
}

impl AgentRuntimeOptions {
    /// The options for the agent runs of `config`: its recording and
    /// playback, commands through `command_executor_factory`, everything
    /// else as configured.
    pub fn for_run(
        config: &AgentRunConfig,
        command_executor_factory: CommandExecutorFactory,
    ) -> Self {
        Self {
            record_path: config.record.clone(),
            playback_path: config.playback.clone(),
            fast_playback: config.fast_playback,
            command_executor_factory,
            project_manager_factory: crate::session::service::default_project_manager_factory(),
            llm_client_factory: None,
            pull_requests: None,
        }
    }
}

type ServiceWorker = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A [`SessionService`] over a session manager, not yet running.
///
/// [`new`](Self::new) needs no runtime, so a frontend can hand the service
/// to its UI before the backend runtime exists; [`start`](Self::start) runs
/// on that runtime.
pub struct SessionBackend {
    pub service: SessionService,
    pub manager: Arc<Mutex<SessionManager>>,
    worker: ServiceWorker,
    goal_model: String,
    playback: bool,
}

impl SessionBackend {
    /// The service over `manager`, publishing to `events` (the stream the
    /// manager publishes to). Goals are judged on `goal_model`.
    pub fn new(
        manager: SessionManager,
        events: EventStream,
        runtime: AgentRuntimeOptions,
        goal_model: impl Into<String>,
    ) -> Self {
        let playback = runtime.is_playback();
        let manager = Arc::new(Mutex::new(manager));
        let (service, worker) = SessionService::new(manager.clone(), Arc::new(runtime), events);
        Self {
            service,
            manager,
            worker: Box::pin(worker),
            goal_model: goal_model.into(),
            playback,
        }
    }

    /// Install the handles and start the service and its background work on
    /// the current tokio runtime. Returns the service worker's task, which
    /// runs as long as the service is used.
    ///
    /// The handles are installed and long-unused sessions settled before
    /// the worker runs, so no command (a first listing, a first turn) sees
    /// the manager without them.
    pub async fn start(self) -> JoinHandle<()> {
        let Self {
            service,
            manager,
            worker,
            goal_model,
            playback,
        } = self;
        {
            let mut manager = manager.lock().await;
            let sleep_inhibitor = manager.sleep_inhibitor();
            // Where the manager records what to continue after a restart,
            // wakeups and monitors record themselves too.
            let restore = manager.session_restore();
            // Agents arm timed continuations of their session
            // (schedule_wakeup).
            manager.set_wakeup_handle(crate::session::spawn_restoring_wakeup_scheduler(
                service.clone(),
                Some(sleep_inhibitor.clone()),
                restore.clone(),
            ));
            // Monitors and background jobs tell their agent when they have
            // news.
            manager.set_monitor_handle(
                crate::session::MonitorHandle::new(service.clone(), Some(sleep_inhibitor))
                    .with_restore(restore),
            );
            // Background sub-agents report their results to the service.
            manager.set_sub_agent_sink(Arc::new(service.clone()));
            // Long sessions left idle get a prepared `/new <prompt>` while
            // the prompt cache is warm.
            manager.set_idle_handoff(crate::session::idle_handoff::spawn_idle_handoff(
                service.clone(),
            ));
            // Long-unused sessions settle in one write, so a first listing
            // does not paint them only to sweep them one by one.
            if let Err(e) = manager.settle_inactive(
                &crate::session::lifecycle::LifecycleConfig::load(),
                std::time::SystemTime::now(),
            ) {
                warn!("Startup settlement failed: {e:#}");
            }
        }
        let worker = tokio::spawn(worker);

        // Pull requests stay current and finished sessions leave the inbox
        // on their own (inactivity, merged branch).
        tokio::spawn(crate::session::lifecycle::run_lifecycle_sweeper(
            service.clone(),
        ));

        // While the frontend is open, the sessions' user-set goals (/goal)
        // are driven one bounded turn at a time, judged by an evaluator on
        // the configured model; without a usable provider the goals stay
        // parked. Built in the background: nothing at startup waits for it.
        tokio::spawn(async move {
            match crate::session::playback::goal_evaluator_client(&goal_model, playback).await {
                Ok(provider) => {
                    crate::goals::spawn_goal_controller(
                        crate::goals::GoalController::with_stores(
                            service,
                            crate::goals::default_goals_path(),
                            crate::goals::default_waits_path(),
                            Arc::new(crate::goals::LlmGoalEvaluator::new(provider)),
                        ),
                        GOAL_CONTROLLER_INTERVAL,
                    );
                }
                Err(e) => warn!("goal controller disabled (no evaluator provider): {e:#}"),
            }
        });

        worker
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mocks::{MockLLMProvider, create_test_response, create_test_response_text};
    use crate::session::{TurnDispatch, TurnRequest, TurnStatus};

    fn run_config() -> AgentRunConfig {
        AgentRunConfig {
            path: std::path::PathBuf::from("."),
            task: None,
            continue_task: false,
            model: "test-model".into(),
            model_pinned: true,
            tool_syntax: crate::types::ToolSyntax::Native,
            use_diff_format: false,
            record: None,
            // Refuses the goal evaluator, which would ask a real provider;
            // the runs use the injected client below.
            playback: Some(std::path::PathBuf::from("unused-recording.json")),
            fast_playback: false,
            sandbox_policy: sandbox::SandboxPolicy::DangerFullAccess,
        }
    }

    /// One turn that calls `cancel_wakeup` and `stop_monitor` for ids that
    /// do not exist: both succeed when their handle is installed and report
    /// themselves unavailable otherwise.
    fn handle_probing_turn() -> MockLLMProvider {
        MockLLMProvider::new(vec![
            Ok(create_test_response_text("done")),
            Ok(create_test_response(
                "stop",
                "stop_monitor",
                serde_json::json!({ "monitor_id": 99 }),
                "",
            )),
            Ok(create_test_response(
                "cancel",
                "cancel_wakeup",
                serde_json::json!({ "wakeup_id": 99 }),
                "",
            )),
        ])
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_started_backend_runs_turns_with_every_handle_installed() {
        let config_dir = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        temp_env::async_with_vars(
            [
                ("CODE_ASSISTANT_CONFIG_DIR", Some(config_dir.path())),
                ("CODE_ASSISTANT_DATA_DIR", Some(data_dir.path())),
            ],
            async {
                let config = run_config();
                let events = EventStream::new();
                let registry_provider = ConfigToolRegistry::new();
                let manager = session_manager(
                    &config,
                    FileSessionPersistence::new_with_root_dir(data_dir.path().to_path_buf()),
                    SessionConfig::default(),
                    &registry_provider,
                    crate::tools::test_registry(),
                    events.clone(),
                );
                let mut runtime = AgentRuntimeOptions::for_run(
                    &config,
                    Arc::new(|_| Box::new(crate::mocks::create_command_executor_mock())),
                );
                let mock = handle_probing_turn();
                runtime.llm_client_factory = Some(mock.clone().into_factory());
                let backend = SessionBackend::new(manager, events, runtime, &config.model);
                let (service, manager) = (backend.service.clone(), backend.manager.clone());
                let _worker = backend.start().await;

                assert!(manager.lock().await.idle_handoff().is_some());

                let id = service.create_session(None, None).await.unwrap();
                let TurnDispatch::Started(turn) = service
                    .start_turn_if_idle(id, TurnRequest::text("probe"))
                    .await
                    .unwrap()
                else {
                    panic!("the new session was busy");
                };
                let outcome = turn.wait().await.unwrap();
                assert_eq!(outcome.status, TurnStatus::Completed);

                // The last request carries the results of both calls.
                let requests = mock.get_requests();
                let results: Vec<_> = requests
                    .last()
                    .unwrap()
                    .messages
                    .iter()
                    .filter_map(|message| match &message.content {
                        llm::MessageContent::Structured(blocks) => Some(blocks),
                        llm::MessageContent::Text(_) => None,
                    })
                    .flatten()
                    .filter_map(|block| match block {
                        llm::ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            ..
                        } => Some((tool_use_id.clone(), format!("{content:?}"), *is_error)),
                        _ => None,
                    })
                    .collect();
                for id in ["cancel", "stop"] {
                    let (_, content, is_error) = results
                        .iter()
                        .find(|(tool_use_id, ..)| tool_use_id == id)
                        .unwrap_or_else(|| panic!("no result for {id}: {results:?}"));
                    assert_ne!(*is_error, Some(true), "{id}: {content}");
                }
            },
        )
        .await;
    }
}
