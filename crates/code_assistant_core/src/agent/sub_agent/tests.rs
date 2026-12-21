use super::*;
use crate::config::ProjectManager;
use crate::mocks::{MockLLMProvider, MockProjectManager, MockUI, PendingLLMProvider};
use crate::session::service::LlmClientFactory;
use std::time::Duration;

fn runner(factory: LlmClientFactory) -> (Arc<DefaultSubAgentRunner>, Arc<MockUI>) {
    let ui = Arc::new(MockUI::default());
    let runner = DefaultSubAgentRunner::new(
        SessionModelConfig::new("test-sub-agent".into()),
        SessionConfig::default(),
        Arc::default(),
        Arc::default(),
        ui.clone(),
        None,
        ToolPermissions::default(),
        crate::tools::test_registry(),
        None,
        None,
    )
    .with_llm_client_factory(factory)
    .with_project_manager_factory(Arc::new(|| Box::new(MockProjectManager::new())));
    (Arc::new(runner), ui)
}

fn failing_provider() -> LlmClientFactory {
    Arc::new(|_| {
        Ok(Box::new(MockLLMProvider::new(vec![Err(anyhow::anyhow!(
            "fatal provider failure"
        ))])))
    })
}

/// Start the child on its own task and wait until it is parked inside the
/// provider.
async fn parked_child(
    runner: &Arc<DefaultSubAgentRunner>,
    entered: &tokio::sync::Notify,
) -> tokio::task::JoinHandle<Result<SubAgentResult>> {
    let task = tokio::spawn({
        let runner = runner.clone();
        async move {
            runner
                .run("child", "inspect".into(), SubAgentOptions::default())
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    task
}

/// The child must end with an error within a short while, without a
/// provider chunk ever arriving.
async fn assert_ends_cancelled(mut task: tokio::task::JoinHandle<Result<SubAgentResult>>) {
    let ended = tokio::time::timeout(Duration::from_millis(250), &mut task).await;
    if ended.is_err() {
        task.abort();
        let _ = task.await;
    }
    assert!(
        matches!(ended, Ok(Ok(Err(_)))),
        "cancellation waited for another provider chunk"
    );
}

#[tokio::test]
async fn sub_agent_failure_unregisters_and_publishes_terminal_output() {
    let (runner, ui) = runner(failing_provider());
    let result = runner
        .run("child", "inspect".into(), SubAgentOptions::default())
        .await;
    assert!(result.is_err());
    assert!(
        !runner.cancellation_registry.cancel("child"),
        "failed child remained registered as busy"
    );

    let events = ui.events();
    let last = events.iter().rev().find_map(|event| match event {
        UiEvent::UpdateToolStatus { status, output, .. } => Some((status, output)),
        _ => None,
    });
    let Some((ToolStatus::Error, Some(json))) = last else {
        panic!("failed child did not publish terminal structured output")
    };
    let output = SubAgentOutput::from_json(json).unwrap();
    assert_eq!(output.activity, Some(SubAgentActivity::Failed));
    assert!(output.error.unwrap().contains("fatal provider failure"));
}

#[tokio::test]
async fn sub_agent_construction_failure_unregisters() {
    let (runner, _) = runner(Arc::new(|_| anyhow::bail!("constructor failed")));
    assert!(
        runner
            .run("child", "inspect".into(), SubAgentOptions::default())
            .await
            .is_err()
    );
    assert!(!runner.cancellation_registry.cancel("child"));
}

#[tokio::test]
async fn sub_agent_drop_unregisters_even_without_a_return_value() {
    let provider = PendingLLMProvider::default();
    let entered = provider.entered.clone();
    let (runner, _) = runner(provider.into_factory());
    let task = parked_child(&runner, &entered).await;
    task.abort();
    let _ = task.await;
    assert!(
        !runner.cancellation_registry.cancel("child"),
        "aborted child leaked its registration"
    );
}

#[tokio::test]
async fn sub_agent_cancel_wakes_a_provider_without_chunks() {
    let provider = PendingLLMProvider::default();
    let entered = provider.entered.clone();
    let (runner, _) = runner(provider.into_factory());
    let task = parked_child(&runner, &entered).await;
    assert!(runner.cancellation_registry.cancel("child"));
    assert_ends_cancelled(task).await;
    assert!(!runner.cancellation_registry.cancel("child"));
}

#[tokio::test]
async fn sub_agent_parent_cancel_wakes_a_provider_without_chunks() {
    let provider = PendingLLMProvider::default();
    let entered = provider.entered.clone();
    let (runner, _) = runner(provider.into_factory());
    let parent = runner.parent_cancellation.clone();
    let task = parked_child(&runner, &entered).await;
    parent.cancel();
    assert_ends_cancelled(task).await;
    assert!(!runner.cancellation_registry.cancel("child"));
}

#[tokio::test]
async fn sub_agent_tool_retains_structured_failure_output() {
    use crate::tools::impls::spawn_agent::{SpawnAgentInput, SpawnAgentTool};
    use tools_core::Tool;

    let (runner, ui) = runner(failing_provider());
    let mut services = crate::tools::ToolServices {
        ui: Some(ui),
        sub_agent_runner: Some(runner),
        ..crate::tools::ToolServices::new(Arc::new(MockProjectManager::new()))
    };
    let executor = command_executor::DefaultCommandExecutor;
    let mut context = tools_core::ToolContext {
        command_executor: &executor,
        tool_id: Some("child".into()),
        session_id: None,
        permission_handler: None,
        permissions: None,
        extensions: Some(&mut services),
        cancellation: None,
    };
    let mut input = SpawnAgentInput {
        instructions: "inspect".into(),
        require_file_references: false,
        background: false,
        workspace: SubAgentWorkspace::Shared,
        model: None,
        effort: None,
    };
    let output = SpawnAgentTool
        .execute(&mut context, &mut input)
        .await
        .unwrap();
    assert!(output.error.is_some());
    let json = output
        .ui_output
        .expect("persist the structured failed child, not just its error text");
    assert_eq!(
        SubAgentOutput::from_json(&json).unwrap().activity,
        Some(SubAgentActivity::Failed)
    );
}

/// A read-only probe tool whose success the sub-agent's UI must remember.
struct Probe;

#[derive(serde::Serialize, serde::Deserialize)]
struct Written;

impl tools_core::ToolResult for Written {
    fn is_success(&self) -> bool {
        true
    }
}

impl tools_core::Render for Written {
    fn status(&self) -> String {
        "written".into()
    }

    fn render(&self, _: &mut tools_core::ResourcesTracker) -> String {
        "changed test resource".into()
    }
}

#[async_trait::async_trait]
impl tools_core::Tool for Probe {
    type Input = serde_json::Value;
    type Output = Written;

    fn spec(&self) -> tools_core::ToolSpec {
        tools_core::ToolSpec {
            name: "probe".into(),
            description: "test".into(),
            parameters_schema: serde_json::json!({"type":"object"}),
            annotations: None,
            capabilities: tools_core::ToolSpec::capabilities(&[ToolScope::SubAgentDefault.tag()]),
            multiline_params: &[],
            hidden: false,
            title_template: None,
        }
    }

    async fn execute<'a>(
        &self,
        _: &mut tools_core::ToolContext<'a>,
        _: &mut Self::Input,
    ) -> Result<Written> {
        Ok(Written)
    }
}

#[tokio::test]
async fn sub_agent_keeps_completed_child_evidence_when_later_request_fails() {
    // Served in reverse: first a tool call, then a fatal failure.
    let provider = MockLLMProvider::new(vec![
        Err(anyhow::anyhow!("fatal provider failure after tool")),
        Ok(llm::LLMResponse {
            content: vec![llm::ContentBlock::new_tool_use(
                "inner",
                "probe",
                serde_json::json!({}),
            )],
            usage: llm::Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
            },
            rate_limit_info: None,
            stop_reason: None,
        }),
    ])
    .streaming();
    let (mut runner, _) = runner(provider.into_factory());
    let mut registry = tools_core::ToolRegistry::new();
    registry.register(Box::new(Probe));
    Arc::get_mut(&mut runner).unwrap().tool_registry = Arc::new(registry);

    let error = runner
        .run("child", "inspect".into(), SubAgentOptions::default())
        .await
        .unwrap_err();
    let failure = error.downcast_ref::<SubAgentFailure>().unwrap();
    let output = SubAgentOutput::from_json(&failure.ui_output).unwrap();
    assert_eq!(output.activity, Some(SubAgentActivity::Failed));
    assert_eq!(output.tools.len(), 1);
    assert_eq!(output.tools[0].name, "probe");
    assert_eq!(output.tools[0].status, SubAgentToolStatus::Success);
    assert_eq!(
        output
            .usage
            .expect("usage before failure must survive")
            .output_tokens,
        5
    );
}

#[tokio::test]
async fn sub_agent_factory_panic_is_a_terminal_failure() {
    let (runner, ui) = runner(Arc::new(|_| panic!("factory panicked")));
    let error = runner
        .run("child", "inspect".into(), SubAgentOptions::default())
        .await
        .unwrap_err();
    assert!(error.downcast_ref::<SubAgentFailure>().is_some());
    assert!(!runner.cancellation_registry.cancel("child"));
    assert!(ui.events().iter().any(|event| matches!(
        event,
        UiEvent::UpdateToolStatus {
            status: ToolStatus::Error,
            ..
        }
    )));
}

#[test]
fn sub_agent_success_clears_a_recovered_stream_error() {
    let ui = SubAgentUiAdapter::new(
        Arc::new(MockUI::default()),
        "child".into(),
        tools_core::RunCancellation::default(),
        crate::tools::test_registry(),
        None,
    );
    ui.set_error("temporary stream error".into());
    ui.set_response("recovered".into());
    let output = SubAgentOutput::from_json(&ui.get_final_output()).unwrap();
    assert_eq!(output.activity, Some(SubAgentActivity::Completed));
    assert!(
        output.error.is_none(),
        "successful retry retained an error banner"
    );
}

#[test]
fn sub_agent_old_registration_cannot_remove_its_replacement() {
    let registry = SubAgentCancellationRegistry::default();
    let parent = tools_core::RunCancellation::default();
    let old = registry.register_run("child", &parent);
    let new = registry.register_run("child", &parent);
    assert!(old.token.is_cancelled());
    drop(old);
    assert!(registry.cancel("child"));
    assert!(new.token.is_cancelled());
    drop(new);
    assert!(!registry.cancel("child"));
}

/// Records delivered background results.
#[derive(Default)]
struct RecordingSink {
    finished: Mutex<Vec<(String, FinishedSubAgent)>>,
    delivered: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl SubAgentSink for RecordingSink {
    async fn finished(&self, session_id: &str, finished: FinishedSubAgent) {
        self.finished
            .lock()
            .unwrap()
            .push((session_id.to_string(), finished));
        self.delivered.notify_one();
    }
}

impl RecordingSink {
    async fn next(&self) -> (String, FinishedSubAgent) {
        loop {
            if let Some(first) = {
                let mut finished = self.finished.lock().unwrap();
                (!finished.is_empty()).then(|| finished.remove(0))
            } {
                return first;
            }
            tokio::time::timeout(Duration::from_secs(5), self.delivered.notified())
                .await
                .expect("background result was not delivered");
        }
    }
}

struct Background {
    runner: Arc<DefaultSubAgentRunner>,
    ui: Arc<MockUI>,
    sink: Arc<RecordingSink>,
    running: Arc<RunningSubAgents>,
    session_cancellation: tools_core::RunCancellation,
}

fn background_runner(factory: LlmClientFactory) -> Background {
    let (runner, ui) = runner(factory);
    let sink = Arc::new(RecordingSink::default());
    let running = Arc::new(RunningSubAgents::default());
    let session_cancellation = tools_core::RunCancellation::default();
    let runner = Arc::new(
        Arc::unwrap_or_clone(runner)
            .with_running("session".into(), running.clone())
            .with_background(Some(BackgroundSupport {
                session_id: "session".into(),
                ui: ui.clone(),
                cancellation: session_cancellation.clone(),
                sink: sink.clone(),
            })),
    );
    Background {
        runner,
        ui,
        sink,
        running,
        session_cancellation,
    }
}

fn answering_provider(answer: &'static str) -> LlmClientFactory {
    Arc::new(move |_| {
        Ok(Box::new(MockLLMProvider::new(vec![Ok(
            crate::mocks::create_test_response_text(answer),
        )])))
    })
}

/// Answers every request, recording the model each client was made for.
fn recording_provider(models: Arc<Mutex<Vec<String>>>) -> LlmClientFactory {
    Arc::new(move |model| {
        models.lock().unwrap().push(model.to_string());
        Ok(Box::new(MockLLMProvider::new(vec![Ok(
            crate::mocks::create_test_response_text("done"),
        )])))
    })
}

#[tokio::test]
async fn sub_agents_run_with_the_parents_model_unless_asked_for_another() {
    let models = Arc::new(Mutex::new(Vec::new()));
    let (runner, _) = runner(recording_provider(models.clone()));
    assert_eq!(runner.default_model().as_deref(), Some("test-sub-agent"));

    runner
        .run("first", "inspect".into(), SubAgentOptions::default())
        .await
        .unwrap();
    let other = SubAgentOptions {
        model: Some("other/model".into()),
        ..SubAgentOptions::default()
    };
    runner.run("second", "inspect".into(), other).await.unwrap();

    assert_eq!(*models.lock().unwrap(), ["test-sub-agent", "other/model"]);
}

#[test]
fn another_model_keeps_the_parents_effort() {
    let (runner, _) = runner(failing_provider());
    let mut runner = Arc::into_inner(runner).unwrap();
    runner.model = runner
        .model
        .clone()
        .with_effort(Some(llm::capabilities::Effort::Low));
    let other = SubAgentOptions {
        model: Some("other/model".into()),
        ..SubAgentOptions::default()
    };
    let (model, _) = runner.child_model(&other);
    assert_eq!(model.model_name, "other/model");
    assert_eq!(model.effort, Some(llm::capabilities::Effort::Low));
    let (same, _) = runner.child_model(&SubAgentOptions::default());
    assert_eq!(same.model_name, "test-sub-agent");
    assert_eq!(same.effort, Some(llm::capabilities::Effort::Low));
}

#[test]
fn a_sub_agent_can_run_at_another_effort() {
    use llm::capabilities::Effort;
    let (runner, _) = runner(failing_provider());
    let high = SubAgentOptions {
        effort: Some(Effort::High),
        ..SubAgentOptions::default()
    };
    let (model, _) = runner.child_model(&high);
    assert_eq!(model.model_name, "test-sub-agent");
    assert_eq!(model.effort, Some(Effort::High));
    let other = SubAgentOptions {
        model: Some("other/model".into()),
        ..high
    };
    let (model, _) = runner.child_model(&other);
    assert_eq!(model.model_name, "other/model");
    assert_eq!(model.effort, Some(Effort::High));
}

fn running_events(ui: &MockUI) -> Vec<Vec<RunningSubAgentInfo>> {
    ui.events()
        .into_iter()
        .filter_map(|event| match event {
            UiEvent::UpdateRunningSubAgents { agents, .. } => Some(agents),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn background_sub_agent_delivers_its_answer_later() {
    let bg = background_runner(answering_provider("Found it in parser.rs"));
    let started = bg
        .runner
        .start_background(
            "tool-1",
            "Find the parser".into(),
            SubAgentOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(started.agent_id, 1);
    let card = SubAgentOutput::from_json(&started.ui_output).unwrap();
    assert_eq!(card.agent_id, Some(1));
    assert!(card.background);

    let (session_id, finished) = bg.sink.next().await;
    assert_eq!(session_id, "session");
    assert_eq!(finished.agent_id, 1);
    assert_eq!(finished.tool_id, "tool-1");
    assert_eq!(
        finished.outcome,
        FinishedOutcome::Completed {
            answer: "Found it in parser.rs".into()
        }
    );
    assert!(finished.message().starts_with("[sub-agent #1] finished:"));
    let card = SubAgentOutput::from_json(&finished.ui_output).unwrap();
    assert_eq!(card.activity, Some(SubAgentActivity::Completed));
    assert!(card.background);

    // Listed while running, and still when done: its result is queued
    // until the session takes it.
    let listed = running_events(&bg.ui);
    assert!(listed.first().is_some_and(|agents| agents.len() == 1
        && agents[0].background
        && agents[0].title == "Find the parser"
        && agents[0].result_queued_at.is_none()));
    assert!(
        listed
            .last()
            .is_some_and(|agents| agents.len() == 1 && agents[0].result_queued_at.is_some())
    );
    assert!(all_queued(&bg.running));
}

fn all_queued(running: &RunningSubAgents) -> bool {
    running
        .list()
        .iter()
        .all(|agent| agent.result_queued_at.is_some())
}

#[tokio::test]
async fn background_sub_agent_outlives_the_parent_run() {
    let provider = PendingLLMProvider::default();
    let entered = provider.entered.clone();
    let bg = background_runner(provider.into_factory());
    bg.runner
        .start_background("tool-1", "inspect".into(), SubAgentOptions::default())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();

    // Stopping the parent's turn leaves the background agent running.
    bg.runner.parent_cancellation.cancel();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(bg.running.list().len(), 1);
    assert!(bg.sink.finished.lock().unwrap().is_empty());

    // Its own cancel ends it, reported as cancelled.
    assert!(bg.runner.cancellation_registry.cancel("tool-1"));
    let (_, finished) = bg.sink.next().await;
    assert!(matches!(
        finished.outcome,
        FinishedOutcome::Cancelled { .. }
    ));
    assert!(finished.message().starts_with("[sub-agent #1] cancelled:"));
    assert!(all_queued(&bg.running));
}

#[tokio::test]
async fn background_sub_agents_end_with_the_session() {
    let provider = PendingLLMProvider::default();
    let entered = provider.entered.clone();
    let bg = background_runner(provider.into_factory());
    for tool_id in ["tool-1", "tool-2"] {
        bg.runner
            .start_background(tool_id, "inspect".into(), SubAgentOptions::default())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
    }
    let ids: Vec<u64> = bg.running.list().iter().map(|a| a.id).collect();
    assert_eq!(ids, vec![1, 2]);

    bg.session_cancellation.cancel();
    for _ in 0..2 {
        let (_, finished) = bg.sink.next().await;
        assert!(matches!(
            finished.outcome,
            FinishedOutcome::Cancelled { .. }
        ));
    }
    assert!(all_queued(&bg.running));
}

#[tokio::test]
async fn background_failure_is_delivered_as_failed() {
    let bg = background_runner(failing_provider());
    bg.runner
        .start_background("tool-1", "inspect".into(), SubAgentOptions::default())
        .await
        .unwrap();
    let (_, finished) = bg.sink.next().await;
    let FinishedOutcome::Failed { error } = &finished.outcome else {
        panic!("expected a failure, got {:?}", finished.outcome);
    };
    assert!(error.contains("fatal provider failure"));
    assert!(finished.message().starts_with("[sub-agent #1] failed:"));
}

#[tokio::test]
async fn background_needs_a_session_to_report_to() {
    let (runner, _) = runner(answering_provider("done"));
    assert!(
        runner
            .start_background("tool-1", "inspect".into(), SubAgentOptions::default())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn foreground_sub_agents_are_listed_while_they_run() {
    let bg = background_runner(answering_provider("done"));
    let result = bg
        .runner
        .run("tool-1", "inspect".into(), SubAgentOptions::default())
        .await
        .unwrap();
    assert_eq!(result.answer, "done");
    let card = SubAgentOutput::from_json(&result.ui_output).unwrap();
    assert_eq!(card.agent_id, Some(1));
    assert!(!card.background);
    let listed = running_events(&bg.ui);
    assert!(
        listed
            .first()
            .is_some_and(|agents| agents.len() == 1 && !agents[0].background)
    );
    assert!(listed.last().is_some_and(Vec::is_empty));
}

#[test]
fn delivered_messages_parse_back() {
    let finished = |outcome| FinishedSubAgent {
        agent_id: 12,
        tool_id: "t".into(),
        outcome,
        ui_output: String::new(),
    };
    let message = finished(FinishedOutcome::Completed {
        answer: "It is in a.rs: see below".into(),
    })
    .message();
    let parsed = parse_sub_agent_message(&message).unwrap();
    assert_eq!(parsed.agent_id, 12);
    assert_eq!(parsed.outcome, "finished");
    assert_eq!(parsed.body, "It is in a.rs: see below");

    let message = finished(FinishedOutcome::Failed {
        error: "boom".into(),
    })
    .message();
    let parsed = parse_sub_agent_message(&message).unwrap();
    assert_eq!((parsed.outcome, parsed.body), ("failed", "boom"));

    let both = format!(
        "{}\n\n{message}",
        finished(FinishedOutcome::Completed {
            answer: "first\n\nsecond paragraph".into(),
        })
        .message()
    );
    let parsed = parse_sub_agent_messages(&both).unwrap();
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].body, "first\n\nsecond paragraph");
    assert_eq!((parsed[1].outcome, parsed[1].body), ("failed", "boom"));
    assert!(parse_sub_agent_messages(&format!("hi\n\n{message}")).is_none());
    // Among other notifications, the delivered agents are still found.
    let mixed = format!("[monitor #1] ci\nred\n\n{message}");
    assert_eq!(delivered_sub_agent_ids(&mixed), vec![12]);
    assert_eq!(delivered_sub_agent_ids(&both), vec![12, 12]);
    assert!(delivered_sub_agent_ids("hello").is_empty());

    assert!(parse_sub_agent_message("[sub-agent #x] finished: no").is_none());
    assert!(parse_sub_agent_message("[sub-agent #1] other: no").is_none());
    assert!(parse_sub_agent_message("hello").is_none());
}

/// A git repository with one commit, inside a temp dir that also holds the
/// `.worktrees` folder sub-agent worktrees are created in.
fn git_project() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t@t"],
        &["config", "user.name", "t"],
        &["config", "commit.gpgsign", "false"],
        &["commit", "-q", "--allow-empty", "-m", "init"],
    ] {
        let status = process_env::std_command("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    (dir, repo)
}

/// Run a sub-agent in `repo` and report whether it worked in a worktree.
async fn ran_in_worktree(repo: &std::path::Path, options: SubAgentOptions) -> bool {
    let worktrees = repo.parent().unwrap().join(".worktrees");
    let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let factory: LlmClientFactory = Arc::new({
        let seen = seen.clone();
        move |_| {
            // The client is built once the workspace is set up.
            seen.store(
                std::fs::read_dir(&worktrees).is_ok_and(|mut d| d.next().is_some()),
                std::sync::atomic::Ordering::SeqCst,
            );
            Ok(Box::new(MockLLMProvider::new(vec![Ok(
                crate::mocks::create_test_response_text("done"),
            )])))
        }
    });
    let config = SessionConfig {
        init_path: Some(repo.to_path_buf()),
        ..SessionConfig::default()
    };
    let runner = DefaultSubAgentRunner::new(
        SessionModelConfig::new("test-sub-agent".into()),
        config,
        Arc::default(),
        Arc::default(),
        Arc::new(MockUI::default()),
        None,
        ToolPermissions::default(),
        crate::tools::test_registry(),
        None,
        None,
    )
    .with_llm_client_factory(factory)
    .with_project_manager_factory(Arc::new(|| Box::new(MockProjectManager::new())));
    let result = runner
        .run("tool-1", "inspect".into(), options)
        .await
        .unwrap();
    assert_eq!(result.answer, "done");
    seen.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test]
async fn sub_agents_share_the_tree_unless_a_worktree_is_asked_for() {
    let (_dir, repo) = git_project();
    assert!(!ran_in_worktree(&repo, SubAgentOptions::default()).await);

    let isolated = SubAgentOptions {
        workspace: SubAgentWorkspace::Checkout,
        ..SubAgentOptions::default()
    };
    assert!(ran_in_worktree(&repo, isolated).await);
}

/// A project manager the test can still look into after the sub-agent ran.
#[derive(Clone, Default)]
struct SharedProjects(Arc<MockProjectManager>);

impl ProjectManager for SharedProjects {
    fn add_temporary_project(&self, path: std::path::PathBuf) -> Result<String> {
        self.0.add_temporary_project(path)
    }

    fn get_projects(&self) -> Result<std::collections::HashMap<String, crate::types::Project>> {
        self.0.get_projects()
    }

    fn get_project(&self, name: &str) -> Result<Option<crate::types::Project>> {
        self.0.get_project(name)
    }

    fn get_explorer_for_project(&self, name: &str) -> Result<Box<dyn fs_explorer::CodeExplorer>> {
        self.0.get_explorer_for_project(name)
    }
}

/// Run a sub-agent of a session in `parent` and return the directory its
/// project (the one its system prompt names) points at.
async fn project_of(parent: &std::path::Path, options: SubAgentOptions) -> std::path::PathBuf {
    let projects = SharedProjects::default();
    let config = SessionConfig {
        init_path: Some(parent.to_path_buf()),
        ..SessionConfig::default()
    };
    let runner = DefaultSubAgentRunner::new(
        SessionModelConfig::new("test-sub-agent".into()),
        config,
        Arc::default(),
        Arc::default(),
        Arc::new(MockUI::default()),
        None,
        ToolPermissions::default(),
        crate::tools::test_registry(),
        None,
        None,
    )
    .with_llm_client_factory(answering_provider("done"))
    .with_project_manager_factory(Arc::new({
        let projects = projects.clone();
        move || Box::new(projects.clone())
    }));
    runner
        .run("tool-1", "change something".into(), options)
        .await
        .unwrap();
    // The mock manager names every temporary project alike, so a later
    // registration of the parent's tree would have replaced the sub-agent's.
    projects
        .0
        .get_project("temp_project")
        .unwrap()
        .expect("the sub-agent registered its project")
        .path
}

#[tokio::test]
async fn sub_agent_works_in_its_worktree_not_the_parents_tree() {
    let (dir, repo) = git_project();
    let options = SubAgentOptions {
        workspace: SubAgentWorkspace::Copy,
        ..SubAgentOptions::default()
    };
    let project = project_of(&repo, options).await;
    assert!(
        project.starts_with(dir.path().canonicalize().unwrap().join(".worktrees")),
        "{} is not in the worktrees folder",
        project.display()
    );
}

/// Parks in the provider until released, then streams its answer.
#[derive(Clone, Default)]
struct GatedProvider {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl llm::LLMProvider for GatedProvider {
    async fn send_message(
        &mut self,
        _request: llm::LLMRequest,
        streaming_callback: Option<&llm::StreamingCallback>,
    ) -> Result<llm::LLMResponse> {
        self.entered.notify_one();
        self.release.notified().await;
        if let Some(callback) = streaming_callback {
            callback(&llm::StreamingChunk::Text("done".into()))?;
            callback(&llm::StreamingChunk::StreamingComplete)?;
        }
        Ok(crate::mocks::create_test_response_text("done"))
    }
}

/// A session instance whose publisher the sub-agents talk to, as in the app.
fn session_instance() -> crate::session::instance::SessionInstance {
    crate::session::instance::SessionInstance::new(
        crate::persistence::ChatSession::new_empty(
            "session".into(),
            String::new(),
            SessionConfig::default(),
            Some(SessionModelConfig::new("test".into())),
        ),
        crate::tools::test_registry(),
    )
}

#[tokio::test]
async fn background_sub_agent_keeps_streaming_after_the_parent_is_stopped() {
    let provider = GatedProvider::default();
    let (entered, release) = (provider.entered.clone(), provider.release.clone());
    let factory: LlmClientFactory = Arc::new(move |_| Ok(Box::new(provider.clone())));
    let mut bg = background_runner(factory);
    let instance = session_instance();
    let publisher =
        instance.create_publisher(crate::session::event_stream::EventStream::new(), None);
    let runner = Arc::get_mut(&mut bg.runner).unwrap();
    runner.background.as_mut().unwrap().ui = publisher;
    bg.runner
        .start_background("tool-1", "inspect".into(), SubAgentOptions::default())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();

    // The user stops the turn that started it; the agent streams on.
    instance.request_stop();
    release.notify_one();

    let (_, finished) = bg.sink.next().await;
    assert_eq!(
        finished.outcome,
        FinishedOutcome::Completed {
            answer: "done".into()
        }
    );
}

#[tokio::test]
async fn foreground_sub_agent_stops_with_the_parent_run() {
    let provider = GatedProvider::default();
    let (entered, release) = (provider.entered.clone(), provider.release.clone());
    let factory: LlmClientFactory = Arc::new(move |_| Ok(Box::new(provider.clone())));
    let (runner, _) = runner(factory);
    let instance = session_instance();
    let runner = Arc::new(
        Arc::unwrap_or_clone(runner).with_parent_cancellation(instance.cancellation.clone()),
    );
    let task = parked_child(&runner, &entered).await;

    instance.request_stop();
    release.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("the foreground sub-agent kept running")
        .unwrap();
    let failure = result.expect_err("a stopped sub-agent has no answer");
    let output = failure
        .downcast_ref::<SubAgentFailure>()
        .and_then(|failure| SubAgentOutput::from_json(&failure.ui_output))
        .expect("structured output");
    assert_eq!(output.activity, Some(SubAgentActivity::Cancelled));
}

/// A sub-agent whose final answer was cut off at the output limit tells its
/// parent, which would otherwise take the fragment for the whole answer.
#[tokio::test]
async fn a_sub_agent_answer_cut_off_at_the_limit_says_so() {
    let factory: LlmClientFactory = Arc::new(|_| {
        Ok(Box::new(MockLLMProvider::new(vec![Ok(llm::LLMResponse {
            stop_reason: Some(llm::StopReason::OutputLimit),
            ..crate::mocks::create_test_response_text("The parser lives in")
        })])))
    });
    let (runner, _) = runner(factory);
    let result = runner
        .run(
            "tool-1",
            "Find the parser".into(),
            SubAgentOptions::default(),
        )
        .await
        .unwrap();
    assert!(
        result.answer.starts_with("The parser lives in"),
        "{}",
        result.answer
    );
    assert!(result.answer.contains("output limit"), "{}", result.answer);
}
