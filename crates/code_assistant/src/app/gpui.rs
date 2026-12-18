use super::AgentRunConfig;
use crate::session::watcher::SessionWatcher;
use crate::session::{SessionConfig, SessionManager};
use anyhow::Result;
use code_assistant_core::session::event_stream::EventStream;
use code_assistant_core::session::service::{AgentRuntimeOptions, SessionService};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

pub fn run(config: AgentRunConfig) -> Result<()> {
    // Create shared state between GUI and backend
    let gui = ui_gpui::Gpui::new(ui_gpui::stores::Stores::on_disk());

    // Setup dynamic types for MultiSessionManager
    let persistence = crate::persistence::FileSessionPersistence::new();

    // Sessions in the old format are migrated first, on the backend thread,
    // while the GUI shows the progress instead of the main window.
    let (migration_tx, migration_rx) = if persistence.has_legacy_sessions() {
        let (tx, rx) = async_channel::unbounded();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // In GPUI mode, don't use the current directory as default session path.
    // Sessions are project-based and get their path from the sidebar/projects.json.
    let session_config_template = SessionConfig {
        init_path: None,
        initial_project: String::new(),
        tool_syntax: config.tool_syntax,
        use_diff_blocks: config.use_diff_format,
        sandbox_policy: config.sandbox_policy.clone(),
        ..SessionConfig::default()
    };

    // Clone persistence before it is moved into SessionManager so the
    // filesystem watcher can use it to resolve the sessions directory.
    let persistence_for_watcher = persistence.clone();
    // What runs in the background of the sessions is recorded, so the next
    // start of the app can continue it (docs/session-restore.md).
    let session_restore =
        code_assistant_core::session::SessionRestore::open(persistence.restore_dir());

    let events = EventStream::new();
    // Rebuilds the tool registry from the current configuration at the start
    // of every agent run (connecting configured MCP servers), so settings
    // edits apply on the next run without restarting the app.
    // GPUI renders `ask_question` prompts, so it offers the interactive tools.
    let registry_provider = code_assistant_core::tools::ConfigToolRegistry::new_interactive();
    let mut session_manager = SessionManager::new(
        persistence,
        session_config_template,
        config.model.clone(),
        code_assistant_core::tools::default_registry_for(true),
        events.clone(),
    );
    session_manager.set_tool_registry_provider(registry_provider.as_provider());
    session_manager.set_session_restore(session_restore.clone());
    registry_provider.set_event_stream(events.clone());
    session_manager.set_mcp_server_control(registry_provider.as_mcp_server_control());
    if !config.model_pinned {
        session_manager.follow_configured_default_model();
    }
    let multi_session_manager = Arc::new(Mutex::new(session_manager));
    // Connecting configured MCP servers is async; it happens in the
    // background on the backend runtime below, so neither the GUI nor the
    // session service waits for it.
    let manager_for_mcp = multi_session_manager.clone();
    let registry_provider_for_warm = registry_provider.clone();

    // Create the session command service. The GUI gets the handle; the
    // worker runs on the backend tokio runtime below. The GUI consumes the
    // broadcast stream (see ui_gpui's event bridge).
    #[cfg(feature = "voice")]
    let voice_events = events.clone();
    let update_events = events.clone();
    let (service, service_worker) = SessionService::new(
        multi_session_manager,
        Arc::new(AgentRuntimeOptions {
            record_path: config.record.clone(),
            playback_path: config.playback.clone(),
            fast_playback: config.fast_playback,
            command_executor_factory: super::session_command_executor_factory(),
            project_manager_factory:
                code_assistant_core::session::service::default_project_manager_factory(),
            llm_client_factory: None,
            pull_requests: None,
        }),
        events,
    );
    gui.set_session_service(service.clone());

    // Voice mode: a global voice agent over all sessions. Its worker runs
    // on the backend runtime next to the session service's.
    #[cfg(feature = "voice")]
    let voice_worker = {
        let (voice, worker) = code_assistant_core::voice::VoiceService::new(
            service.clone(),
            voice_events,
            super::voice::audio_factory(),
            code_assistant_core::voice::default_connector_factory(),
        );
        gui.set_voice_service(voice);
        worker
    };

    // Self-update: checks for newer releases on the backend runtime. Only
    // release builds carry a feed (docs/self-update.md).
    let update_worker = match code_assistant_core::updates::UpdateConfig::from_environment() {
        Ok(config) => {
            let (updates, worker) =
                code_assistant_core::updates::UpdateService::new(config, update_events);
            gui.set_update_service(updates);
            Some(worker)
        }
        Err(e) => {
            warn!("Self-update unavailable: {e:#}");
            None
        }
    };

    let gui_for_thread = gui.clone();
    let task = config.task.clone();

    // Start the backend thread: runs the service worker and the startup
    // session connection on its own tokio runtime.
    std::thread::spawn(move || {
        if let Some(progress) = migration_tx {
            super::migrate_session_store(&|update| {
                let _ = progress.try_send(update);
            });
            // Dropping the sender tells the GUI the migration is done.
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(async {
            // Wakeup scheduler: lets agents arm timed continuations of their
            // session (schedule_wakeup tool).
            let wakeup_handle = code_assistant_core::session::spawn_restoring_wakeup_scheduler(
                service.clone(),
                Some(manager_for_mcp.lock().await.sleep_inhibitor()),
                Some(session_restore.clone()),
            );
            manager_for_mcp
                .lock()
                .await
                .set_wakeup_handle(wakeup_handle);
            // Background sub-agents report their results to the service.
            manager_for_mcp
                .lock()
                .await
                .set_sub_agent_sink(Arc::new(service.clone()));

            // Monitors and background-job notifications: agents are told
            // when something they started in the background has news.
            let monitor_handle = code_assistant_core::session::MonitorHandle::new(
                service.clone(),
                Some(manager_for_mcp.lock().await.sleep_inhibitor()),
            )
            .with_restore(Some(session_restore.clone()));
            manager_for_mcp
                .lock()
                .await
                .set_monitor_handle(monitor_handle);

            // Idle handoff: long sessions left idle get a prepared
            // `/new <prompt>` while the prompt cache is warm.
            manager_for_mcp.lock().await.set_idle_handoff(
                code_assistant_core::session::idle_handoff::spawn_idle_handoff(service.clone()),
            );

            // Lifecycle: pull requests stay current and finished sessions
            // leave the inbox on their own (inactivity, merged branch).
            tokio::spawn(
                code_assistant_core::session::lifecycle::run_lifecycle_sweeper(service.clone()),
            );

            // Long-unused sessions settle before the first listing, in one
            // write, so the sidebar does not paint them only to sweep them.
            if let Err(e) = manager_for_mcp.lock().await.settle_inactive(
                &code_assistant_core::session::lifecycle::LifecycleConfig::load(),
                std::time::SystemTime::now(),
            ) {
                tracing::warn!("Startup settlement failed: {e:#}");
            }
            let worker = tokio::spawn(service_worker);
            #[cfg(feature = "voice")]
            tokio::spawn(voice_worker);
            if let Some(update_worker) = update_worker {
                tokio::spawn(update_worker);
            }

            // Pre-warm the registry (connects configured MCP servers) in the
            // background: remote servers take seconds, and the sidebar's
            // first listing must not wait for them. An agent run starting
            // meanwhile asks the same provider, which finishes this build
            // and hands out the same registry; later runs re-consult it, so
            // settings edits apply without restarting the app.
            {
                let manager = manager_for_mcp.clone();
                tokio::spawn(async move {
                    let warmed = registry_provider_for_warm.current().await;
                    manager.lock().await.set_tool_registry(warmed);
                });
            }

            // Goal controller: while the app is open, drives the sessions'
            // user-set durable goals (/goal) one bounded turn at a time. The
            // verdicts come from an LLM evaluator on the configured model;
            // without a usable provider the goals simply stay parked. Built
            // in the background, like the registry: the first listing does
            // not need it.
            let goal_service = service.clone();
            let goal_model = config.model.clone();
            tokio::spawn(async move {
                match llm::factory::create_llm_client_from_model(
                    &goal_model,
                    None,
                    None,
                    false,
                    None,
                )
                .await
                {
                    Ok(provider) => {
                        code_assistant_core::goals::spawn_goal_controller(
                            code_assistant_core::goals::GoalController::with_stores(
                                goal_service,
                                code_assistant_core::goals::default_goals_path(),
                                code_assistant_core::goals::default_waits_path(),
                                Arc::new(code_assistant_core::goals::LlmGoalEvaluator::new(
                                    provider,
                                )),
                            ),
                            std::time::Duration::from_secs(30),
                        );
                    }
                    Err(e) => {
                        warn!("goal controller disabled (no evaluator provider): {e:#}");
                    }
                }
            });

            startup(&service, &gui_for_thread, task).await;

            // Continue what the previous run of the app left in the
            // background of its sessions: wakeups, monitors, interrupted
            // turns, and tell the agents what the restart stopped.
            code_assistant_core::session::restore::spawn_restore(service.clone(), &session_restore);

            // Start the filesystem watcher for cross-instance awareness.
            // The watcher runs in the background and emits UI events when
            // other code-assistant instances modify session files.
            let _session_watcher = match SessionWatcher::start(
                &persistence_for_watcher,
                gui_for_thread.event_sender(),
                gui_for_thread.current_session_id_ref(),
            ) {
                Ok(watcher) => {
                    info!("Filesystem session watcher started");
                    Some(watcher)
                }
                Err(e) => {
                    warn!("Failed to start filesystem session watcher: {e}");
                    None
                }
            };

            // Keep the runtime alive for the lifetime of the app.
            let _ = worker.await;
        });
    });

    // Run the GUI in the main thread
    gui.run_app(migration_rx);

    Ok(())
}

/// Connect the initial session: either create one for a provided task and
/// start the agent, or connect to the latest existing session.
async fn startup(service: &SessionService, gui: &ui_gpui::Gpui, task: Option<String>) {
    let session_id = if let Some(initial_task) = task {
        // Task provided - create a new session and start the agent for it
        debug!("Creating initial session with task");
        let session_id = match service.create_session(None, None).await {
            Ok(id) => id,
            Err(e) => {
                error!("Failed to create initial session: {e:#}");
                return;
            }
        };
        match service.load_session(session_id.clone(), None).await {
            Ok(snapshot) => gui.apply_snapshot(&snapshot),
            Err(e) => {
                error!("Failed to connect initial session: {e:#}");
                return;
            }
        }
        if let Err(e) = service
            .send_user_message(session_id.clone(), initial_task, Vec::new(), None)
            .await
        {
            error!("Failed to start agent with initial task: {e:#}");
        }
        Some(session_id)
    } else {
        // No task - connect to the latest existing session, if any
        info!("No task provided, connecting to latest session");
        let latest = service
            .list_sessions()
            .await
            .ok()
            .and_then(|sessions| sessions.first().map(|s| s.id.clone()));

        match latest {
            Some(session_id) => {
                debug!("Connecting to existing session: {}", session_id);
                // If the session's draft is in edit mode, connect with the
                // transcript already truncated to the edited message so the
                // edit view is restored directly on startup.
                let edited_node_id = gui
                    .load_draft_for_session(&session_id)
                    .and_then(|draft| draft.editing)
                    .map(|edit| edit.node_id);
                match service
                    .load_session(session_id.clone(), edited_node_id)
                    .await
                {
                    Ok(snapshot) => gui.apply_snapshot(&snapshot),
                    Err(e) => {
                        error!("Failed to connect to session {session_id}: {e:#}");
                        return;
                    }
                }
                Some(session_id)
            }
            None => {
                info!("No existing sessions found - showing empty state (no session view)");
                // In GPUI mode, don't auto-create a session. The user can
                // create one from the sidebar. The MessagesView will render
                // the "no session" hint since no session is connected.
                None
            }
        }
    };

    // Populate the skill catalog for the `/skill` input-area popup.
    if let Some(session_id) = session_id {
        match service.list_skills(session_id).await {
            Ok(skills) => gui.set_skills(skills),
            Err(e) => debug!("Failed to list skills at startup: {e:#}"),
        }
    }
}
