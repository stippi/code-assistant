//! Picking up after a restart of the app: what the previous run recorded in
//! its sessions' background (see [`crate::session::restore`]) is restored
//! here, one session at a time in its own lane.

use std::collections::BTreeMap;
use std::time::Duration;

use futures::StreamExt;

use super::*;
use crate::agent::sub_agent::{
    FinishedOutcome, FinishedSubAgent, SubAgentActivity, SubAgentOutput,
};
use crate::session::monitor::{
    MonitorStart, job_killed_message, monitor_not_restarted_message, monitor_restarted_message,
};
use crate::session::restore::{
    RecordedMonitor, RecordedSubAgent, RecordedWakeup, RestorePlan, SessionRecord,
    sub_agent_interrupted_error, turn_interrupted_message,
};

/// Sessions restored at the same time. A session whose turn was resumed
/// keeps its slot until that turn ends, so a restart does not start dozens
/// of turns at once.
const PARALLEL_RESTORES: usize = 3;
/// A resumed turn keeps its slot at most this long.
const RESUMED_TURN_SLOT: Duration = Duration::from_secs(10 * 60);
/// How often a resumed turn is checked for its end.
const RESUMED_TURN_POLL: Duration = Duration::from_millis(500);

impl SessionService {
    /// Restore what an earlier run of the app left in the background of
    /// `records`' sessions ([`crate::session::restore::SessionRestore::claim_stale`]):
    /// arm wakeups again, start monitors again, continue interrupted turns,
    /// and tell the agents what the restart stopped. Sessions that no longer
    /// exist are skipped. Returns once every session is restored and the
    /// turns it started ended (or had their time).
    pub async fn restore_after_restart(&self, records: BTreeMap<String, SessionRecord>) {
        let mut sessions: Vec<(String, SessionRecord)> = records.into_iter().collect();
        // Wakeups first, in every session: one that came due while the app
        // was closed fires now, not once the turns resumed before it ended,
        // and all of them are in this run's record at once — a second
        // restart soon after does not lose them.
        for (session_id, record) in &mut sessions {
            let wakeups = record.take_wakeups();
            if wakeups.is_empty() {
                continue;
            }
            let rearmed = self
                .call_session(session_id.clone(), {
                    let session_id = session_id.clone();
                    move |ctx| async move { rearm_wakeups_impl(&ctx, &session_id, wakeups).await }
                })
                .await;
            if let Err(e) = rearmed {
                warn!("Failed to arm the wakeups of session {session_id} again: {e:#}");
            }
        }
        // The sessions worked in last come first.
        sessions.sort_by_key(|(_, record)| std::cmp::Reverse(record.turn_started_at));
        futures::stream::iter(sessions)
            .for_each_concurrent(PARALLEL_RESTORES, |(session_id, record)| async move {
                let started = self
                    .call_session(session_id.clone(), {
                        let session_id = session_id.clone();
                        move |ctx| async move { restore_session_impl(&ctx, &session_id, record).await }
                    })
                    .await;
                match started {
                    Ok(true) => self.wait_for_turn_end(&session_id).await,
                    Ok(false) => {}
                    Err(e) => warn!("Failed to restore session {session_id}: {e:#}"),
                }
            })
            .await;
    }

    async fn wait_for_turn_end(&self, session_id: &str) {
        let _ = tokio::time::timeout(RESUMED_TURN_SLOT, async {
            while self
                .is_session_busy(session_id.to_string())
                .await
                .unwrap_or(false)
            {
                tokio::time::sleep(RESUMED_TURN_POLL).await;
            }
        })
        .await;
    }
}

/// Restore one session; returns whether that gave it something to answer.
async fn restore_session_impl(
    ctx: &ServiceCtx,
    session_id: &str,
    record: SessionRecord,
) -> Result<bool> {
    let (running_elsewhere, project) = {
        let mut manager = ctx.manager.lock().await;
        if let Err(e) = manager.ensure_session_loaded(session_id) {
            info!("Not restoring session {session_id}: {e:#}");
            return Ok(false);
        }
        let project = manager
            .get_session(session_id)
            .and_then(|instance| instance.session.config.effective_project_path().cloned());
        (manager.is_agent_locked_externally(session_id), project)
    };
    let plan = RestorePlan::new(record, chrono::Utc::now(), running_elsewhere);
    if plan.is_empty() {
        return Ok(false);
    }
    info!(
        "Restoring session {session_id}: turn resumed: {}, {} monitor(s), {} job(s), {} sub-agent(s)",
        plan.resume_turn,
        plan.restart_monitors.len() + plan.expired_monitors.len(),
        plan.killed_jobs.len(),
        plan.interrupted_sub_agents.len()
    );

    // Everything the agent has to hear about goes into one message.
    let mut notes = Vec::new();
    if plan.resume_turn {
        notes.push(turn_interrupted_message());
    }
    for (monitor, left) in &plan.restart_monitors {
        match restart_monitor(ctx, session_id, monitor, *left).await {
            Ok(()) => notes.push(monitor_restarted_message(monitor.id, &monitor.description)),
            Err(e) => {
                warn!(
                    "Failed to start monitor {} of session {session_id} again: {e:#}",
                    monitor.id
                );
                notes.push(monitor_not_restarted_message(
                    monitor.id,
                    &monitor.description,
                    &format!("starting its command failed ({e:#})"),
                ));
            }
        }
    }
    for monitor in &plan.expired_monitors {
        notes.push(monitor_not_restarted_message(
            monitor.id,
            &monitor.description,
            "its timeout passed while the app was closed",
        ));
    }
    for job in &plan.killed_jobs {
        notes.push(job_killed_message(job.id, &job.command_line));
    }
    let mut delivered = false;
    if !notes.is_empty() {
        match send_or_queue_notification_impl(ctx, session_id, &notes.join("\n\n")).await {
            Ok(_) => delivered = true,
            Err(e) => warn!("Failed to continue session {session_id}: {e:#}"),
        }
    }

    if !plan.interrupted_sub_agents.is_empty() {
        // Their worktrees, if any: what they changed goes to their branches.
        if let Some(project) = &project {
            crate::agent::sub_agent::remove_orphaned_workspaces(project).await;
        }
        for agent in &plan.interrupted_sub_agents {
            let finished = interrupted_sub_agent(ctx, session_id, agent).await;
            match deliver_sub_agent_result_impl(ctx, session_id, &finished).await {
                Ok(_) => delivered = true,
                Err(e) => warn!(
                    "Failed to report sub-agent #{} to session {session_id}: {e:#}",
                    agent.id
                ),
            }
        }
    }

    Ok(delivered)
}

/// Arm the wakeups an earlier run of the app left in `session_id` again;
/// those due already fire right away.
async fn rearm_wakeups_impl(
    ctx: &ServiceCtx,
    session_id: &str,
    wakeups: Vec<RecordedWakeup>,
) -> Result<()> {
    let ids: Vec<u64> = wakeups.iter().map(|w| w.id).collect();
    let (handle, adopted) = {
        let mut manager = ctx.manager.lock().await;
        if let Err(e) = manager.ensure_session_loaded(session_id) {
            info!("Not arming the wakeups of session {session_id} again: {e:#}");
            return Ok(());
        }
        (
            manager.wakeup_handle().cloned(),
            manager.adopt_restored_wakeups(session_id, &ids),
        )
    };
    info!(
        "Arming {} wakeup(s) of session {session_id} again",
        wakeups.len()
    );
    match adopted {
        Ok(results) => {
            for result in results {
                ctx.notify_session(session_id, tool_status_event(result));
            }
        }
        Err(e) => warn!("Failed to take over the wakeups of session {session_id}: {e:#}"),
    }
    match handle {
        Some(handle) => {
            for wakeup in wakeups {
                handle.rearm(
                    session_id.to_string(),
                    wakeup.id,
                    wakeup.fires_at,
                    wakeup.prompt,
                );
            }
        }
        None => debug!("No wakeup scheduler: the wakeups of {session_id} stay lost"),
    }
    Ok(())
}

/// Start monitor `monitor` of `session_id` again with the time it had left.
async fn restart_monitor(
    ctx: &ServiceCtx,
    session_id: &str,
    monitor: &RecordedMonitor,
    left: Duration,
) -> Result<()> {
    let (handle, executor) = {
        let manager = ctx.manager.lock().await;
        let handle = manager
            .monitor_handle()
            .cloned()
            .ok_or_else(|| anyhow!("monitors are unavailable"))?;
        let executor = manager.session_command_executor(
            session_id,
            (ctx.runtime.command_executor_factory)(session_id),
        )?;
        (handle, executor)
    };
    let (process, output) = crate::tools::impls::monitor::spawn_monitor_process(
        executor.as_ref(),
        &monitor.command_line,
        &monitor.launch,
    )?;
    handle.restart(
        session_id.to_string(),
        monitor.id,
        MonitorStart {
            description: monitor.description.clone(),
            command_line: monitor.command_line.clone(),
            timeout: left,
            process,
            output,
            launch: Some(monitor.launch.clone()),
        },
    );
    Ok(())
}

/// The result of a background sub-agent the restart stopped: its card as
/// stored when it started, failed.
async fn interrupted_sub_agent(
    ctx: &ServiceCtx,
    session_id: &str,
    agent: &RecordedSubAgent,
) -> FinishedSubAgent {
    let (stored, transcript) = {
        let manager = ctx.manager.lock().await;
        let stored = manager.get_session(session_id).and_then(|instance| {
            let exec = instance
                .session
                .tool_executions
                .iter()
                .find(|exec| exec.tool_request.id == agent.tool_id)?;
            let output: crate::tools::impls::spawn_agent::SpawnAgentOutput =
                serde_json::from_value(exec.result_json.clone()).ok()?;
            SubAgentOutput::from_json(output.ui_output.as_deref()?)
        });
        let transcript = crate::persistence::layout::sub_agent_session_id(session_id, agent.id);
        let transcript = manager.session_exists(&transcript).then_some(transcript);
        (stored, transcript)
    };
    let error = sub_agent_interrupted_error(transcript.as_deref());
    let mut output = stored.unwrap_or_default();
    output.agent_id = Some(agent.id);
    output.background = true;
    output.activity = Some(SubAgentActivity::Failed);
    output.error = Some(error.clone());
    if transcript.is_some() {
        output.session_id = transcript;
    }
    FinishedSubAgent {
        agent_id: agent.id,
        tool_id: agent.tool_id.clone(),
        outcome: FinishedOutcome::Failed { error },
        ui_output: output.to_json(),
    }
}

fn tool_status_event(result: ToolResultData) -> UiEvent {
    UiEvent::UpdateToolStatus {
        tool_id: result.tool_id,
        status: result.status,
        message: result.message,
        output: result.output,
        styled_output: None,
        duration_seconds: None,
        images: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{scripted_turn, test_service_with_llm};
    use super::*;
    use crate::persistence::FileSessionPersistence;
    use crate::session::restore::{RecordedJob, RecordedWakeup, SessionRestore};
    use crate::session::wakeup::{WakeupSink, process_instance, wakeup_message};

    /// The texts of the session's messages on its active path.
    fn texts(root: &std::path::Path, session_id: &str) -> Vec<(llm::MessageRole, String)> {
        let session = FileSessionPersistence::new_with_root_dir(root.to_path_buf())
            .load_chat_session(session_id)
            .unwrap()
            .unwrap();
        session
            .get_active_messages_cloned()
            .into_iter()
            .map(|message| {
                let text = match &message.content {
                    llm::MessageContent::Text(text) => text.clone(),
                    llm::MessageContent::Structured(blocks) => {
                        crate::utils::content::text_summary_from_blocks(blocks)
                    }
                };
                (message.role, text)
            })
            .collect()
    }

    fn stored_tool_result(
        root: &std::path::Path,
        session_id: &str,
        tool_id: &str,
    ) -> serde_json::Value {
        let session = FileSessionPersistence::new_with_root_dir(root.to_path_buf())
            .load_chat_session(session_id)
            .unwrap()
            .unwrap();
        session
            .tool_executions
            .iter()
            .find(|exec| exec.tool_request.id == tool_id)
            .unwrap()
            .result_json
            .clone()
    }

    fn store_tool_result(
        root: &std::path::Path,
        session_id: &str,
        tool_id: &str,
        tool_name: &str,
        result: serde_json::Value,
    ) {
        FileSessionPersistence::new_with_root_dir(root.to_path_buf())
            .update_entry(session_id, |session| {
                session
                    .tool_executions
                    .push(agent_core::SerializedToolExecution {
                        tool_request: agent_core::ToolRequest {
                            id: tool_id.to_string(),
                            name: tool_name.to_string(),
                            input: serde_json::json!({}),
                            start_offset: None,
                            end_offset: None,
                        },
                        tool_name: tool_name.to_string(),
                        result_json: result,
                        spilled: None,
                    });
                Ok(())
            })
            .unwrap();
    }

    async fn wait_until_idle(service: &SessionService, id: &str) {
        for _ in 0..500 {
            if !service.is_session_busy(id.to_string()).await.unwrap() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("session {id} did not become idle");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_interrupted_turn_continues_with_a_note() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, _manager) = test_service_with_llm(tmp.path(), scripted_turn("continued"));
        let id = service.create_session(None, None).await.unwrap();

        let records = BTreeMap::from([(
            id.clone(),
            SessionRecord {
                turn_started_at: Some(chrono::Utc::now()),
                ..SessionRecord::default()
            },
        )]);
        service.restore_after_restart(records).await;
        wait_until_idle(&service, &id).await;

        let texts = texts(tmp.path(), &id);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert_eq!(texts[0].0, llm::MessageRole::User);
        assert_eq!(texts[0].1, turn_interrupted_message());
        assert_eq!(texts[1].1, "continued");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_that_are_gone_or_idle_are_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, _manager) = test_service_with_llm(tmp.path(), scripted_turn("x"));
        let id = service.create_session(None, None).await.unwrap();
        let records = BTreeMap::from([
            (
                "gone/2026-01-01-001".to_string(),
                SessionRecord {
                    turn_started_at: Some(chrono::Utc::now()),
                    ..SessionRecord::default()
                },
            ),
            (id.clone(), SessionRecord::default()),
        ]);
        service.restore_after_restart(records).await;
        assert!(texts(tmp.path(), &id).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_or_stopped_turn_leaves_nothing_to_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_llm(tmp.path(), scripted_turn("done"));
        let restore = SessionRestore::open(tmp.path().join("restore"));
        manager.lock().await.set_session_restore(restore.clone());
        let id = service.create_session(None, None).await.unwrap();

        service
            .send_user_message(id.clone(), "hi".into(), vec![], None)
            .await
            .unwrap();
        wait_until_idle(&service, &id).await;
        assert!(restore.record(&id).is_empty());

        // A turn that waits for the model is recorded until the user stops
        // it.
        let (service, manager) = test_service_with_llm(
            tmp.path(),
            crate::mocks::PendingLLMProvider::default().into_factory(),
        );
        manager.lock().await.set_session_restore(restore.clone());
        service
            .send_user_message(id.clone(), "wait".into(), vec![], None)
            .await
            .unwrap();
        assert!(restore.record(&id).turn_started_at.is_some());
        service.request_stop(id.clone()).await.unwrap();
        wait_until_idle(&service, &id).await;
        assert!(restore.record(&id).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn monitors_are_started_again_with_their_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_llm(tmp.path(), scripted_turn("ok"));
        let handle = crate::session::monitor::MonitorHandle::new(
            crate::mocks::RecordingMonitorSink::default(),
            None,
        );
        manager.lock().await.set_monitor_handle(handle.clone());
        let id = service.create_session(None, None).await.unwrap();
        let now = chrono::Utc::now();
        let monitor = |id: u64, ends_in: i64, working_dir: std::path::PathBuf| RecordedMonitor {
            id,
            description: format!("monitor {id}"),
            command_line: "sleep 30".into(),
            ends_at: now + chrono::TimeDelta::seconds(ends_in),
            launch: crate::session::restore::MonitorLaunch {
                working_dir,
                ..Default::default()
            },
        };
        let records = BTreeMap::from([(
            id.clone(),
            SessionRecord {
                monitors: vec![
                    monitor(4, 600, tmp.path().to_path_buf()),
                    // Its working directory is gone.
                    monitor(5, 600, tmp.path().join("missing")),
                    monitor(6, -10, tmp.path().to_path_buf()),
                ],
                ..SessionRecord::default()
            },
        )]);
        service.restore_after_restart(records).await;
        wait_until_idle(&service, &id).await;

        let active: Vec<u64> = handle.active(&id).iter().map(|m| m.id).collect();
        assert_eq!(active, vec![4]);
        let note = &texts(tmp.path(), &id)[0].1;
        let parsed = crate::session::monitor::parse_notification_messages(note).unwrap();
        let kinds: Vec<_> = parsed.iter().map(|n| n.kind).collect();
        use crate::session::monitor::NotificationKind;
        assert_eq!(
            kinds,
            vec![
                NotificationKind::MonitorRestarted { id: 4 },
                NotificationKind::MonitorEnded { id: 5 },
                NotificationKind::MonitorEnded { id: 6 },
            ]
        );
        assert!(parsed[2].body.contains("timeout passed"), "{note}");
        handle.stop_session(&id);
    }

    #[derive(Default)]
    struct RecordingWakeups {
        fired: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl WakeupSink for Arc<RecordingWakeups> {
        async fn fire(&self, session_id: &str, _wakeup_id: u64, message: &str) {
            self.fired
                .lock()
                .unwrap()
                .push((session_id.to_string(), message.to_string()));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn background_work_is_restored_or_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, manager) = test_service_with_llm(tmp.path(), scripted_turn("noted"));
        let wakeups = Arc::new(RecordingWakeups::default());
        let handle = crate::session::wakeup::spawn_wakeup_scheduler(wakeups.clone(), None);
        manager.lock().await.set_wakeup_handle(handle.clone());
        let id = service.create_session(None, None).await.unwrap();

        // What the earlier process stored: two armed wakeups and a
        // background sub-agent still running.
        let now = chrono::Utc::now();
        for (wakeup_id, fires_at) in [
            (1, now - chrono::TimeDelta::seconds(30)),
            (2, now + chrono::TimeDelta::seconds(3600)),
        ] {
            let output = crate::tools::impls::wakeup::ScheduleWakeupOutput {
                wakeup_id,
                delay_seconds: 60,
                fires_at: Some(fires_at),
                armed_by: Some("earlier-process".into()),
                fired_at: None,
            };
            store_tool_result(
                tmp.path(),
                &id,
                &format!("wake-{wakeup_id}"),
                "schedule_wakeup",
                serde_json::to_value(output).unwrap(),
            );
        }
        let started = crate::tools::impls::spawn_agent::SpawnAgentOutput {
            answer: "started".into(),
            error: None,
            ui_output: Some(
                SubAgentOutput {
                    agent_id: Some(3),
                    background: true,
                    ..SubAgentOutput::new()
                }
                .to_json(),
            ),
            agent_id: Some(3),
            running_in: Some("earlier-process".into()),
        };
        store_tool_result(
            tmp.path(),
            &id,
            "spawn-3",
            "spawn_agent",
            serde_json::to_value(started).unwrap(),
        );

        let records = BTreeMap::from([(
            id.clone(),
            SessionRecord {
                wakeups: vec![
                    RecordedWakeup {
                        id: 1,
                        fires_at: now - chrono::TimeDelta::seconds(30),
                        prompt: "overdue".into(),
                    },
                    RecordedWakeup {
                        id: 2,
                        fires_at: now + chrono::TimeDelta::seconds(3600),
                        prompt: "later".into(),
                    },
                ],
                jobs: vec![RecordedJob {
                    id: 41,
                    command_line: "npm run dev".into(),
                }],
                sub_agents: vec![RecordedSubAgent {
                    id: 3,
                    tool_id: "spawn-3".into(),
                    title: "Review".into(),
                }],
                ..SessionRecord::default()
            },
        )]);
        service.restore_after_restart(records).await;
        wait_until_idle(&service, &id).await;

        // The killed job starts the turn; the sub-agent's report joins it.
        let texts = texts(tmp.path(), &id);
        assert_eq!(
            texts[0].1,
            job_killed_message(41, "npm run dev"),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|(_, text)| text.starts_with("[sub-agent #3] failed: The app restarted")),
            "{texts:?}"
        );
        // Its card shows the failure, and it is no longer running.
        let spawn = stored_tool_result(tmp.path(), &id, "spawn-3");
        assert!(spawn.get("running_in").is_none(), "{spawn}");
        let card = SubAgentOutput::from_json(spawn["ui_output"].as_str().unwrap()).unwrap();
        assert_eq!(card.activity, Some(SubAgentActivity::Failed));

        // The overdue wakeup fired at once, the other one waits; both are
        // this process' now.
        for _ in 0..100 {
            if !wakeups.fired.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            wakeups.fired.lock().unwrap().clone(),
            vec![(id.clone(), wakeup_message(1, "overdue"))]
        );
        let armed: Vec<u64> = handle.armed(&id).iter().map(|w| w.id).collect();
        assert_eq!(armed, vec![2]);
        for tool_id in ["wake-1", "wake-2"] {
            let stored = stored_tool_result(tmp.path(), &id, tool_id);
            assert_eq!(stored["armed_by"], process_instance(), "{stored}");
        }
    }
}
