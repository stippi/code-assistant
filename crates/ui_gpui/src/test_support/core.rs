//! [`TestCore`]: the real session core for end-to-end tests.

use code_assistant_core::persistence::FileSessionPersistence;
use code_assistant_core::pull_requests::PullRequestSource;
use code_assistant_core::session::event_stream::EventStream;
use code_assistant_core::session::monitor::{self, MonitorHandle};
use code_assistant_core::session::service::{
    AgentRuntimeOptions, LlmClientFactory, SessionService, default_project_manager_factory,
};
use code_assistant_core::session::{SessionConfig, SessionManager};
use code_assistant_core::usage::UsageLedger;
use github::fake::FakeTransport;
use std::future::Future;
use std::sync::Arc;
use tempfile::TempDir;

/// A [`SessionService`] with its worker on a tokio runtime of its own, as in
/// the app. Sessions live in a temp dir; agents answer from the injected LLM
/// and run commands against a mock executor.
pub struct TestCore {
    pub service: SessionService,
    runtime: tokio::runtime::Runtime,
    sessions_dir: TempDir,
    monitors: Option<MonitorHandle>,
    usage: Arc<UsageLedger>,
}

impl TestCore {
    pub fn new(llm: LlmClientFactory) -> Self {
        Self::build(llm, None, false)
    }

    /// A core whose GitHub answers come from `github` (scripted); its
    /// snapshots stay in the temp dir.
    pub fn with_github(llm: LlmClientFactory, github: &Arc<FakeTransport>) -> Self {
        Self::build(llm, Some(github.client()), false)
    }

    /// A core that runs monitors, as the app does; start them with
    /// [`Self::start_monitor`].
    pub fn with_monitors(llm: LlmClientFactory) -> Self {
        Self::build(llm, None, true)
    }

    fn build(llm: LlmClientFactory, github: Option<github::Client>, monitors: bool) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let sessions_dir = TempDir::new().expect("sessions dir");
        let events = EventStream::new();
        let persistence =
            FileSessionPersistence::new_with_root_dir(sessions_dir.path().to_path_buf());
        let mut manager = SessionManager::new(
            persistence.clone(),
            SessionConfig::default(),
            "test-model".to_string(),
            code_assistant_core::tools::test_registry(),
            events.clone(),
        );
        // `test/model` has configured prices: $1 per million input and $10
        // per million output tokens. Other models have none.
        let usage = UsageLedger::with_prices(
            persistence,
            Arc::new(|model| {
                (model == "test/model").then(|| llm::capabilities::Pricing::flat(1.0, 10.0))
            }),
        );
        manager.set_usage_ledger(usage.clone());
        let manager = Arc::new(tokio::sync::Mutex::new(manager));
        let options = AgentRuntimeOptions {
            record_path: None,
            playback_path: None,
            fast_playback: false,
            command_executor_factory: Arc::new(|_| {
                Box::new(code_assistant_core::mocks::create_command_executor_mock())
            }),
            project_manager_factory: default_project_manager_factory(),
            llm_client_factory: Some(llm),
            pull_requests: github.map(|client| PullRequestSource {
                client,
                snapshot_dir: sessions_dir.path().join("pull-requests"),
            }),
        };
        let (service, worker) = SessionService::new(manager.clone(), Arc::new(options), events);
        runtime.spawn(worker);
        let monitors = monitors.then(|| {
            let handle = MonitorHandle::new(service.clone(), None);
            runtime
                .block_on(manager.lock())
                .set_monitor_handle(handle.clone());
            handle
        });
        Self {
            service,
            runtime,
            sessions_dir,
            monitors,
            usage,
        }
    }

    /// Where the core records usage; `test/model` is priced at $1 per
    /// million input and $10 per million output tokens.
    pub fn usage(&self) -> &Arc<UsageLedger> {
        &self.usage
    }

    /// Start a monitor running `command_line` in `session_id`, as the
    /// `monitor` tool does. Needs [`Self::with_monitors`].
    pub fn start_monitor(&self, session_id: &str, description: &str, command_line: &str) -> u64 {
        let handle = self
            .monitors
            .as_ref()
            .expect("a core made with TestCore::with_monitors");
        // Spawning and supervising need the core's runtime.
        let _guard = self.runtime.enter();
        let (sink, output) = monitor::monitor_output();
        let mut config = pty_session::PtySpawnConfig::shell_command(command_line);
        config.tty = false;
        config.output_sink = Some(sink);
        let start = monitor::MonitorStart {
            description: description.to_string(),
            command_line: command_line.to_string(),
            timeout: std::time::Duration::from_secs(600),
            process: Arc::new(pty_session::PtySession::spawn(config).expect("monitor spawned")),
            output,
        };
        handle.start(session_id.to_string(), 0, start)
    }

    /// Run a service call to completion, for setting up what a test starts
    /// from (the UI's own calls go through its commands).
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    /// The core's session store, as another process sees it.
    pub fn store(&self) -> FileSessionPersistence {
        FileSessionPersistence::new_with_root_dir(self.sessions_dir.path().to_path_buf())
    }

    /// A new, empty session.
    pub fn create_session(&self) -> String {
        self.block_on(self.service.create_session(None, None))
            .expect("session created")
    }
}
