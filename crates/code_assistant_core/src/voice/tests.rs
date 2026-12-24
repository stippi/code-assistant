//! End-to-end tests of the voice agent: a scripted realtime server, fake
//! audio devices, and a real session service whose agents answer from a
//! mock LLM.

use super::*;
use crate::mocks::{MockLLMProvider, create_test_response_text};
use crate::persistence::FileSessionPersistence;
use crate::session::event_stream::EventStream;
use crate::session::service::{AgentRuntimeOptions, default_project_manager_factory};
use crate::session::{SessionConfig, SessionManager, SessionService};
use crate::ui::UiEvent;
use llm::realtime::{
    ClientEvent, ConversationItem, Incoming, RealtimeConnection, RealtimeConnector, ResponseInfo,
    ServerEvent, encode_pcm16,
};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(5);

/// The server side of one scripted realtime connection.
struct Server {
    from_client: mpsc::UnboundedReceiver<ClientEvent>,
    to_client: mpsc::UnboundedSender<Incoming>,
}

impl Server {
    fn send(&self, event: ServerEvent) {
        self.to_client.send(Incoming::Event(event)).unwrap();
    }

    /// Read client events until one matches; audio appends are skipped.
    async fn expect(&mut self, what: &str, pred: impl Fn(&ClientEvent) -> bool) -> ClientEvent {
        tokio::time::timeout(WAIT, async {
            loop {
                let event = self.from_client.recv().await.expect("client hung up");
                if pred(&event) {
                    return event;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// Assert that nothing but audio arrives for `duration`.
    async fn expect_quiet(&mut self, duration: Duration) {
        let deadline = tokio::time::Instant::now() + duration;
        while let Ok(Some(event)) = tokio::time::timeout_at(deadline, self.from_client.recv()).await
        {
            assert!(
                matches!(event, ClientEvent::AppendAudio(_)),
                "expected no client events, got {event:?}"
            );
        }
    }
}

struct ScriptedConnector {
    connections: Mutex<Vec<RealtimeConnection>>,
}

#[async_trait::async_trait]
impl RealtimeConnector for ScriptedConnector {
    async fn connect(&self) -> anyhow::Result<RealtimeConnection> {
        self.connections
            .lock()
            .unwrap()
            .pop()
            .ok_or_else(|| anyhow::anyhow!("no more scripted connections"))
    }
}

fn scripted_connection() -> (RealtimeConnection, Server) {
    let (outgoing, from_client) = mpsc::unbounded_channel();
    let (to_client, incoming) = mpsc::unbounded_channel();
    (
        RealtimeConnection { outgoing, incoming },
        Server {
            from_client,
            to_client,
        },
    )
}

#[derive(Default)]
struct AudioState {
    queued: u64,
    played: u64,
    clears: usize,
    events: Option<mpsc::UnboundedSender<AudioEvent>>,
}

#[derive(Clone, Default)]
struct FakeAudio(Arc<Mutex<AudioState>>);

impl FakeAudio {
    fn factory(&self) -> AudioFactory {
        let audio = self.clone();
        Arc::new(move |events| {
            audio.0.lock().unwrap().events = Some(events);
            Ok(Box::new(audio.clone()) as Box<dyn VoiceAudio>)
        })
    }

    /// Wait until the voice agent, on its own task, brought the devices
    /// into the state `pred` expects.
    async fn wait_for(&self, what: &str, pred: impl Fn(&AudioState) -> bool) {
        tokio::time::timeout(WAIT, async {
            while !pred(&self.0.lock().unwrap()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    /// The speakers played this many samples, and drained if that was all.
    fn play(&self, samples: u64) {
        let mut state = self.0.lock().unwrap();
        state.played = (state.played + samples).min(state.queued);
        if state.played == state.queued {
            let _ = state.events.as_ref().unwrap().send(AudioEvent::Drained);
        }
    }
}

impl VoiceAudio for FakeAudio {
    fn play(&mut self, samples: Vec<i16>) {
        self.0.lock().unwrap().queued += samples.len() as u64;
    }
    fn clear_playback(&mut self) {
        let mut state = self.0.lock().unwrap();
        state.clears += 1;
        state.queued = state.played;
    }
    fn played_samples(&self) -> u64 {
        self.0.lock().unwrap().played
    }
    fn set_capture_muted(&mut self, _muted: bool) {}
}

struct Harness {
    sessions: SessionService,
    voice: VoiceService,
    server: Server,
    /// The servers of the connections that renew the first one, in order.
    renewals: Vec<Server>,
    audio: FakeAudio,
    _dir: tempfile::TempDir,
}

/// Like OpenAI, the server announces the session before the client speaks
/// and then accepts its `session.update` (queued up front: the client reads
/// them in order).
fn confirm_session(server: &Server) {
    server.send(ServerEvent::SessionCreated);
    server.send(ServerEvent::SessionUpdated);
}

/// Never answers, like a connection attempt into a blackholed network.
struct HangingConnector;

#[async_trait::async_trait]
impl RealtimeConnector for HangingConnector {
    async fn connect(&self) -> anyhow::Result<RealtimeConnection> {
        std::future::pending().await
    }
}

struct PanickingConnector;

#[async_trait::async_trait]
impl RealtimeConnector for PanickingConnector {
    async fn connect(&self) -> anyhow::Result<RealtimeConnection> {
        panic!("connector panic for test")
    }
}

fn test_config() -> VoiceConfig {
    VoiceConfig {
        provider: "test".into(),
        cooling_ms: 50,
        ..VoiceConfig::default()
    }
}

/// A voice service whose connection attempts never finish, with a
/// subscription to its status events.
fn hanging_voice(
    dir: &tempfile::TempDir,
) -> (VoiceService, crate::session::event_stream::Subscription) {
    let (sessions, events) = session_service(dir);
    let statuses = sessions.subscribe();
    let (voice, worker) = VoiceService::with_config_loader(
        sessions,
        events,
        FakeAudio::default().factory(),
        Arc::new(|_| Ok(Arc::new(HangingConnector) as Arc<dyn RealtimeConnector>)),
        Arc::new(test_config),
    );
    tokio::spawn(worker);
    (voice, statuses)
}

/// A session service whose agent runs all answer "done".
fn session_service(dir: &tempfile::TempDir) -> (SessionService, EventStream) {
    let events = EventStream::new();
    let manager = Arc::new(tokio::sync::Mutex::new(SessionManager::new(
        FileSessionPersistence::new_with_root_dir(dir.path().to_path_buf()),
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
        llm_client_factory: Some(Arc::new(|_| {
            Ok(Box::new(
                MockLLMProvider::new(vec![Ok(create_test_response_text("done"))]).streaming(),
            ))
        })),
        pull_requests: None,
    });
    let (sessions, worker) = SessionService::new(manager, runtime, events.clone());
    tokio::spawn(worker);
    (sessions, events)
}

/// A running voice session over [`session_service`].
async fn harness() -> Harness {
    harness_with_renewals(0).await
}

/// Like [`harness`], with `renewals` more connections for reconnects.
async fn harness_with_renewals(renewals: usize) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let (sessions, events) = session_service(&dir);
    let (connection, mut server) = scripted_connection();
    confirm_session(&server);
    let mut connections = Vec::new();
    let mut renewal_servers = Vec::new();
    for _ in 0..renewals {
        let (connection, server) = scripted_connection();
        confirm_session(&server);
        connections.push(connection);
        renewal_servers.push(server);
    }
    // The connector hands them out from the back.
    connections.reverse();
    connections.push(connection);
    let connector: Arc<dyn RealtimeConnector> = Arc::new(ScriptedConnector {
        connections: Mutex::new(connections),
    });
    let audio = FakeAudio::default();
    let (voice, voice_worker) = VoiceService::with_config_loader(
        sessions.clone(),
        events,
        audio.factory(),
        Arc::new(move |_| Ok(connector.clone())),
        Arc::new(test_config),
    );
    tokio::spawn(voice_worker);
    voice.start();
    server
        .expect("session.update", |e| {
            matches!(e, ClientEvent::SessionUpdate(_))
        })
        .await;
    Harness {
        sessions,
        voice,
        server,
        renewals: renewal_servers,
        audio,
        _dir: dir,
    }
}

fn response_created() -> ServerEvent {
    ServerEvent::ResponseCreated {
        response: ResponseInfo {
            id: "r".into(),
            status: None,
            status_details: None,
        },
    }
}

fn response_done() -> ServerEvent {
    ServerEvent::ResponseDone {
        response: ResponseInfo {
            id: "r".into(),
            status: Some("completed".into()),
            status_details: None,
        },
    }
}

fn audio_delta(item: &str, samples: usize) -> ServerEvent {
    ServerEvent::AudioDelta {
        item_id: item.into(),
        delta: encode_pcm16(&vec![0; samples]),
    }
}

fn function_call(name: &str, call_id: &str, arguments: serde_json::Value) -> ServerEvent {
    ServerEvent::OutputItemDone {
        item: ConversationItem {
            id: format!("item-{call_id}"),
            kind: "function_call".into(),
            name: Some(name.into()),
            call_id: Some(call_id.into()),
            arguments: Some(arguments.to_string()),
        },
    }
}

async fn wait_idle(sessions: &SessionService, id: &str) {
    tokio::time::timeout(WAIT, async {
        while sessions.is_session_busy(id.to_string()).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("session finished");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finish_while_the_model_speaks_waits_for_playback_and_silence() {
    let mut h = harness().await;
    let id = h
        .sessions
        .create_session(Some("Fix flaky test".into()), None)
        .await
        .unwrap();

    // The model is talking: one second of audio is queued.
    h.server.send(response_created());
    h.server.send(audio_delta("speech", 24_000));
    h.audio
        .wait_for("the queued audio", |a| a.queued == 24_000)
        .await;
    h.sessions
        .send_user_message(id.clone(), "go".into(), Vec::new(), None)
        .await
        .unwrap();
    wait_idle(&h.sessions, &id).await;

    // Generation ends, the speakers still play.
    h.server.send(response_done());
    h.server.expect_quiet(Duration::from_millis(200)).await;

    h.audio.play(24_000);
    let note = h
        .server
        .expect("notification", |e| {
            matches!(e, ClientEvent::SystemMessage(_))
        })
        .await;
    let ClientEvent::SystemMessage(text) = note else {
        unreachable!()
    };
    assert!(text.contains("Fix flaky test"), "{text}");
    assert!(text.contains("finished"), "{text}");
    h.server
        .expect("response.create", |e| *e == ClientEvent::CreateResponse)
        .await;
    h.voice.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn message_conversation_starts_a_turn_and_its_end_is_announced() {
    let mut h = harness().await;
    // A session in "proj" makes the project known.
    h.sessions
        .create_session(None, Some("proj".into()))
        .await
        .unwrap();

    h.server.send(response_created());
    h.server.send(function_call(
        "message_conversation",
        "c1",
        serde_json::json!({"project": "proj", "title": "Docs", "message": "update the docs"}),
    ));
    h.server.send(response_done());

    let output = h
        .server
        .expect("tool output", |e| {
            matches!(e, ClientEvent::FunctionCallOutput { .. })
        })
        .await;
    let ClientEvent::FunctionCallOutput { call_id, output } = output else {
        unreachable!()
    };
    assert_eq!(call_id, "c1");
    let output: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(output["status"], "started");
    let new_id = output["conversation_id"].as_str().unwrap().to_string();
    // The output arrived on a free floor: the model answers at once.
    h.server
        .expect("response.create", |e| *e == ClientEvent::CreateResponse)
        .await;
    h.server.send(response_created());
    h.server.send(response_done());

    wait_idle(&h.sessions, &new_id).await;
    let note = h
        .server
        .expect("notification", |e| {
            matches!(e, ClientEvent::SystemMessage(_))
        })
        .await;
    let ClientEvent::SystemMessage(text) = note else {
        unreachable!()
    };
    assert!(text.contains(&new_id), "{text}");
    h.voice.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn reading_a_finished_conversation_returns_its_last_answer_and_drops_the_notification() {
    let mut h = harness().await;
    let id = h.sessions.create_session(None, None).await.unwrap();

    // The user talks while the conversation finishes.
    h.server.send(ServerEvent::SpeechStarted);
    h.sessions
        .send_user_message(id.clone(), "go".into(), Vec::new(), None)
        .await
        .unwrap();
    wait_idle(&h.sessions, &id).await;
    h.server.send(ServerEvent::SpeechStopped);
    h.server.send(response_created());
    h.server.send(function_call(
        "get_conversation",
        "c1",
        serde_json::json!({"conversation_id": id, "full": true}),
    ));
    h.server.send(response_done());

    let output = h
        .server
        .expect("tool output", |e| {
            matches!(e, ClientEvent::FunctionCallOutput { .. })
        })
        .await;
    let ClientEvent::FunctionCallOutput { output, .. } = output else {
        unreachable!()
    };
    let output: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(output["state"], "idle");
    assert_eq!(output["turns"][0]["user"], "go");
    assert_eq!(output["turns"][0]["agent"], "done");

    h.server
        .expect("response.create", |e| *e == ClientEvent::CreateResponse)
        .await;
    h.server.send(response_created());
    h.server.send(response_done());
    // The model knows the result; no notification follows.
    h.server.expect_quiet(Duration::from_millis(300)).await;
    h.voice.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn barge_in_cancels_and_truncates_to_what_was_heard() {
    let mut h = harness().await;
    h.server.send(response_created());
    h.server.send(audio_delta("speech", 24_000));
    h.audio
        .wait_for("the queued audio", |a| a.queued == 24_000)
        .await;
    // Half a second played when the user interrupts.
    h.audio.play(12_000);
    h.server.send(ServerEvent::SpeechStarted);

    h.server
        .expect("response.cancel", |e| *e == ClientEvent::CancelResponse)
        .await;
    let truncate = h
        .server
        .expect("truncate", |e| {
            matches!(e, ClientEvent::TruncateItem { .. })
        })
        .await;
    assert_eq!(
        truncate,
        ClientEvent::TruncateItem {
            item_id: "speech".into(),
            audio_end_ms: 500
        }
    );
    // The agent clears the speakers right after it sent the truncate.
    h.audio
        .wait_for("the cleared speakers", |a| a.clears == 1)
        .await;
    h.voice.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_response_cancelled_before_its_audio_stays_silent() {
    let mut h = harness().await;
    let id = h.sessions.create_session(None, None).await.unwrap();
    h.sessions
        .send_user_message(id.clone(), "go".into(), Vec::new(), None)
        .await
        .unwrap();
    wait_idle(&h.sessions, &id).await;
    // The finish is announced on the free floor...
    h.server
        .expect("response.create", |e| *e == ClientEvent::CreateResponse)
        .await;
    // ...and the user speaks up before that response exists.
    h.server.send(ServerEvent::SpeechStarted);
    h.server.send(response_created());
    h.server
        .expect("response.cancel", |e| *e == ClientEvent::CancelResponse)
        .await;
    // Audio generated before the server handled the cancel.
    h.server.send(audio_delta("notification", 2_400));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.audio.0.lock().unwrap().queued, 0, "played over the user");
    h.voice.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn status_events_follow_the_floor() {
    let h = harness().await;
    let mut events = h.sessions.subscribe();
    h.server.send(response_created());
    let status =
        wait_for_status(&mut events, WAIT, |s| s.activity == VoiceActivity::Speaking).await;
    assert!(!status.muted);
    h.voice.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_a_connection_attempt_that_hangs() {
    let dir = tempfile::tempdir().unwrap();
    let (voice, mut statuses) = hanging_voice(&dir);
    voice.start();
    wait_for_status(&mut statuses, WAIT, |s| {
        s.activity == VoiceActivity::Connecting
    })
    .await;
    voice.stop();
    wait_for_status(&mut statuses, WAIT, |s| s.activity == VoiceActivity::Off).await;
}

async fn wait_for_status(
    events: &mut crate::session::event_stream::Subscription,
    within: Duration,
    pred: impl Fn(&VoiceStatus) -> bool,
) -> VoiceStatus {
    tokio::time::timeout(within, async {
        loop {
            if let Ok(event) = events.recv().await
                && let crate::session::event_stream::EventPayload::Ui(UiEvent::VoiceStatusChanged {
                    status,
                }) = event.payload
                && pred(&status)
            {
                return status;
            }
        }
    })
    .await
    .expect("voice status")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_task_panic_is_reported_instead_of_leaving_connecting_visible() {
    let dir = tempfile::tempdir().unwrap();
    let (sessions, events) = session_service(&dir);
    let mut statuses = sessions.subscribe();
    let (voice, worker) = VoiceService::with_config_loader(
        sessions,
        events,
        FakeAudio::default().factory(),
        Arc::new(|_| Ok(Arc::new(PanickingConnector) as Arc<dyn RealtimeConnector>)),
        Arc::new(test_config),
    );
    tokio::spawn(worker);

    voice.start();
    let message = wait_for_failure(&mut statuses, WAIT).await;
    assert!(message.contains("terminated unexpectedly"), "{message}");
    assert!(message.contains("panicked"), "{message}");
}

#[tokio::test(start_paused = true)]
async fn a_connection_attempt_that_hangs_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let (voice, mut statuses) = hanging_voice(&dir);
    voice.start();
    // Paused time runs ahead to the connect timeout.
    let status = wait_for_status(&mut statuses, Duration::from_secs(60), |s| {
        matches!(s.activity, VoiceActivity::Failed(_))
    })
    .await;
    let VoiceActivity::Failed(message) = status.activity else {
        unreachable!()
    };
    assert!(message.contains("No realtime connection"), "{message}");
}

/// A voice service over scripted connections (handed out in order), with a
/// subscription to its status events.
fn scripted_voice(
    dir: &tempfile::TempDir,
    mut connections: Vec<RealtimeConnection>,
) -> (VoiceService, crate::session::event_stream::Subscription) {
    let (sessions, events) = session_service(dir);
    let statuses = sessions.subscribe();
    connections.reverse();
    let connector: Arc<dyn RealtimeConnector> = Arc::new(ScriptedConnector {
        connections: Mutex::new(connections),
    });
    let (voice, worker) = VoiceService::with_config_loader(
        sessions,
        events,
        FakeAudio::default().factory(),
        Arc::new(move |_| Ok(connector.clone())),
        Arc::new(test_config),
    );
    tokio::spawn(worker);
    (voice, statuses)
}

/// What OpenAI does with an invalid API key: accept the WebSocket, send an
/// `error` event, close.
fn rejecting_connection() -> RealtimeConnection {
    let (connection, server) = scripted_connection();
    server.send(ServerEvent::Error {
        error: llm::realtime::ErrorInfo {
            message: "Incorrect API key provided".into(),
            code: Some("invalid_api_key".into()),
            event_id: None,
        },
    });
    server
        .to_client
        .send(Incoming::Closed(Some(
            "3000 invalid_request_error.invalid_api_key".into(),
        )))
        .unwrap();
    connection
}

async fn wait_for_failure(
    statuses: &mut crate::session::event_stream::Subscription,
    within: Duration,
) -> String {
    let status = wait_for_status(statuses, within, |s| {
        matches!(s.activity, VoiceActivity::Failed(_))
    })
    .await;
    let VoiceActivity::Failed(message) = status.activity else {
        unreachable!()
    };
    message
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_session_fails_with_the_servers_reason() {
    let dir = tempfile::tempdir().unwrap();
    let (voice, mut statuses) = scripted_voice(&dir, vec![rejecting_connection()]);
    voice.start();
    let message = wait_for_failure(&mut statuses, WAIT).await;
    assert!(message.contains("Incorrect API key provided"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_closed_before_the_session_started_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (connection, server) = scripted_connection();
    server
        .to_client
        .send(Incoming::Closed(Some("1011 internal error".into())))
        .unwrap();
    let (voice, mut statuses) = scripted_voice(&dir, vec![connection]);
    voice.start();
    let message = wait_for_failure(&mut statuses, WAIT).await;
    assert!(message.contains("1011 internal error"), "{message}");
}

#[tokio::test(start_paused = true)]
async fn rejected_reconnects_end_voice_mode_instead_of_looping() {
    let dir = tempfile::tempdir().unwrap();
    let (first, server) = scripted_connection();
    confirm_session(&server);
    let (voice, mut statuses) = scripted_voice(
        &dir,
        vec![
            first,
            rejecting_connection(),
            rejecting_connection(),
            rejecting_connection(),
        ],
    );
    voice.start();
    wait_for_status(&mut statuses, WAIT, |s| {
        s.activity == VoiceActivity::Listening
    })
    .await;
    // The session ends (its maximum duration, say); every renewal is refused.
    server.to_client.send(Incoming::Closed(None)).unwrap();
    // Paused time runs ahead through the reconnect backoff.
    let message = wait_for_failure(&mut statuses, Duration::from_secs(60)).await;
    assert!(message.contains("could not be renewed"), "{message}");
    assert!(message.contains("Incorrect API key provided"), "{message}");
}

fn server_error(message: &str, event_id: Option<&str>) -> ServerEvent {
    ServerEvent::Error {
        error: llm::realtime::ErrorInfo {
            message: message.into(),
            code: None,
            event_id: event_id.map(str::to_string),
        },
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_voice_settings_fail_instead_of_running_on_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let (connection, server) = scripted_connection();
    server.send(ServerEvent::SessionCreated);
    server.send(server_error("Invalid value: 'nobody'", None));
    let (voice, mut statuses) = scripted_voice(&dir, vec![connection]);
    voice.start();
    let message = wait_for_failure(&mut statuses, WAIT).await;
    assert!(message.contains("rejected the voice settings"), "{message}");
    assert!(message.contains("'nobody'"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_survived_error_shows_until_an_answer_completes() {
    let h = harness().await;
    let mut events = h.sessions.subscribe();
    // Our cancel raced the end of the response: nothing to show.
    h.server
        .send(server_error("no active response", Some("cancel-7")));
    h.server.send(server_error("Tool schema invalid", None));
    let status = wait_for_status(&mut events, WAIT, |s| s.error.is_some()).await;
    assert_eq!(status.error.as_deref(), Some("Tool schema invalid"));

    h.server.send(response_created());
    h.server.send(response_done());
    wait_for_status(&mut events, WAIT, |s| s.error.is_none()).await;
    h.voice.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_answer_shows_its_reason() {
    let h = harness().await;
    let mut events = h.sessions.subscribe();
    h.server.send(response_created());
    h.server.send(ServerEvent::ResponseDone {
        response: ResponseInfo {
            id: "r".into(),
            status: Some("failed".into()),
            status_details: Some(serde_json::json!({
                "type": "failed",
                "error": {"type": "server_error", "message": "The server had an error"}
            })),
        },
    });
    let status = wait_for_status(&mut events, WAIT, |s| s.error.is_some()).await;
    assert!(
        status.error.unwrap().contains("The server had an error"),
        "reason shown"
    );
    h.voice.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renewed_session_learns_which_answer_the_user_cut_off() {
    let mut h = harness_with_renewals(1).await;
    h.server.send(response_created());
    h.server.send(audio_delta("speech", 24_000));
    h.server.send(ServerEvent::AudioTranscriptDone {
        item_id: "speech".into(),
        transcript: "The build failed in two tests".into(),
    });
    h.audio
        .wait_for("the queued audio", |a| a.queued == 24_000)
        .await;
    h.audio.play(12_000);
    h.server.send(ServerEvent::SpeechStarted);
    h.server
        .expect("truncate", |e| {
            matches!(e, ClientEvent::TruncateItem { .. })
        })
        .await;

    h.server.to_client.send(Incoming::Closed(None)).unwrap();
    let mut renewal = h.renewals.remove(0);
    renewal
        .expect("session.update", |e| {
            matches!(e, ClientEvent::SessionUpdate(_))
        })
        .await;
    let ClientEvent::SystemMessage(summary) = renewal
        .expect("the conversation so far", |e| {
            matches!(e, ClientEvent::SystemMessage(_))
        })
        .await
    else {
        unreachable!()
    };
    assert!(
        summary.contains("The build failed in two tests [interrupted by the user]"),
        "{summary}"
    );
    h.voice.stop();
}

/// A session service whose agent asks two questions (database: one of
/// Postgres/SQLite; targets: any of macOS/Linux) and then answers "done".
fn asking_session_service(dir: &tempfile::TempDir) -> SessionService {
    let events = EventStream::new();
    let mut registry = crate::tools::core::ToolRegistry::new();
    crate::tools::register_default_tools(&mut registry, &Default::default());
    crate::tools::register_interactive_tools(&mut registry);
    let registry = Arc::new(registry);
    let mut manager = SessionManager::new(
        FileSessionPersistence::new_with_root_dir(dir.path().to_path_buf()),
        SessionConfig::default(),
        "test-model".to_string(),
        registry.clone(),
        events.clone(),
    );
    manager.set_tool_registry_provider(Arc::new(
        move |_: crate::session::manager::RegistryRequest| {
            let registry = registry.clone();
            Box::pin(async move { registry })
        },
    ));
    let llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("done")),
        Ok(crate::mocks::create_test_response(
            "ask-1",
            "ask_question",
            serde_json::json!({
                "questions": [
                    {
                        "question": "Which database?",
                        "header": "Database",
                        "options": [
                            { "label": "Postgres", "description": "a server" },
                            { "label": "SQLite" }
                        ]
                    },
                    {
                        "question": "Which targets?",
                        "options": [{ "label": "macOS" }, { "label": "Linux" }],
                        "multi_select": true
                    }
                ]
            }),
            "Two questions first.",
        )),
    ]);
    let runtime = Arc::new(AgentRuntimeOptions {
        record_path: None,
        playback_path: None,
        fast_playback: false,
        command_executor_factory: Arc::new(|_| {
            Box::new(crate::mocks::create_command_executor_mock())
        }),
        project_manager_factory: default_project_manager_factory(),
        llm_client_factory: Some(llm.into_factory()),
        pull_requests: None,
    });
    let (sessions, worker) =
        SessionService::new(Arc::new(tokio::sync::Mutex::new(manager)), runtime, events);
    tokio::spawn(worker);
    sessions
}

/// Start a turn whose agent asks its questions; returns once they are open.
async fn conversation_with_open_questions(sessions: &SessionService) -> String {
    let id = sessions.create_session(None, None).await.unwrap();
    let mut events = sessions.subscribe();
    sessions
        .send_user_message(id.clone(), "set it up".into(), Vec::new(), None)
        .await
        .unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            if let crate::session::EventPayload::Ui(UiEvent::RequestUserQuestions { .. }) =
                events.recv().await.unwrap().payload
            {
                break;
            }
        }
    })
    .await
    .expect("no questions asked");
    id
}

async fn call(tools: &tools::VoiceTools, name: &str, args: serde_json::Value) -> serde_json::Value {
    let outcome = tools.call(name, &args.to_string()).await;
    serde_json::from_str(&outcome.output).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_voice_agent_reads_open_questions_and_answers_them() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = asking_session_service(&dir);
    let id = conversation_with_open_questions(&sessions).await;
    // Voice mode started after the question: no event filled its requests.
    let tools = tools::VoiceTools::new(sessions.clone(), source::OpenRequests::default());

    let read = call(
        &tools,
        "get_conversation",
        serde_json::json!({ "conversation_id": id }),
    )
    .await;
    assert_eq!(read["state"], tools::QUESTIONS_LABEL);
    let round = &read["open_questions"][0];
    assert!(
        round["request_id"]
            .as_str()
            .unwrap()
            .starts_with("question-")
    );
    let first = &round["questions"][0];
    assert_eq!(first["number"], 1);
    assert_eq!(first["question"], "Which database?");
    assert_eq!(first["topic"], "Database");
    assert_eq!(first["choose"], "one");
    assert_eq!(first["options"][0]["description"], "a server");
    assert_eq!(first["options"][1]["number"], 2);
    assert_eq!(first["options"][1]["label"], "SQLite");
    assert_eq!(round["questions"][1]["choose"], "one or more");

    // Wrong answers come back as errors and leave the questions open.
    for (wrong, says) in [
        (
            serde_json::json!([{ "selected": ["MySQL"] }, { "selected": [1] }]),
            "not an option",
        ),
        (
            serde_json::json!([{ "selected": [1, 2] }, { "selected": [1] }]),
            "only one option",
        ),
        (
            serde_json::json!([{ "selected": [2] }]),
            "expected 2 answer(s)",
        ),
        (
            serde_json::json!([{ "selected": [3] }, { "selected": [1] }]),
            "no option 3",
        ),
        (
            serde_json::json!([{ "comment": " " }, { "selected": [1] }]),
            "choose an option or give a comment",
        ),
    ] {
        let output = call(
            &tools,
            "answer_question",
            serde_json::json!({ "conversation_id": id, "answers": wrong }),
        )
        .await;
        let error = output["error"].as_str().unwrap_or_default();
        assert!(error.contains(says), "{wrong}: {output}");
    }
    assert_eq!(
        sessions.pending_questions(id.clone()).await.unwrap().len(),
        1
    );

    let outcome = tools
        .call(
            "answer_question",
            &serde_json::json!({
                "conversation_id": id,
                "answers": [
                    { "selected": [2] },
                    { "selected": ["linux", "macOS"], "comment": "Linux first" }
                ]
            })
            .to_string(),
        )
        .await;
    let output: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
    assert_eq!(
        output["answers"][0]["selected"],
        serde_json::json!(["SQLite"])
    );
    assert_eq!(
        output["answers"][1]["selected"],
        serde_json::json!(["macOS", "Linux"])
    );
    assert_eq!(
        outcome.effects,
        vec![
            tools::ToolEffect::Read(id.clone()),
            tools::ToolEffect::Touched(id.clone())
        ]
    );

    // The agent continued with the answers and finished.
    wait_idle(&sessions, &id).await;
    let read = call(
        &tools,
        "get_conversation",
        serde_json::json!({ "conversation_id": id }),
    )
    .await;
    assert_eq!(read["state"], "idle");
    assert!(read.get("open_questions").is_none(), "{read}");
    assert_eq!(read["last_agent_message"], "done");

    let output = call(
        &tools,
        "answer_question",
        serde_json::json!({ "conversation_id": id, "answers": [{ "selected": [1] }] }),
    )
    .await;
    assert!(
        output["error"]
            .as_str()
            .unwrap()
            .contains("no open questions"),
        "{output}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comment_alone_answers_a_question_and_a_stale_round_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = asking_session_service(&dir);
    let id = conversation_with_open_questions(&sessions).await;
    let tools = tools::VoiceTools::new(sessions.clone(), source::OpenRequests::default());

    let output = call(
        &tools,
        "answer_question",
        serde_json::json!({
            "conversation_id": id,
            "request_id": "question-0",
            "answers": [{ "comment": "x" }, { "comment": "y" }]
        }),
    )
    .await;
    assert!(
        output["error"].as_str().unwrap().contains("no longer open"),
        "{output}"
    );

    let request_id = sessions.pending_questions(id.clone()).await.unwrap()[0]
        .request_id
        .clone();
    let output = call(
        &tools,
        "answer_question",
        serde_json::json!({
            "conversation_id": id,
            "request_id": request_id,
            "answers": [
                { "comment": "neither, use DuckDB" },
                { "selected": ["Linux"] }
            ]
        }),
    )
    .await;
    assert!(output.get("error").is_none(), "{output}");
    assert_eq!(output["answers"][0]["selected"], serde_json::json!([]));
    assert_eq!(output["answers"][0]["comment"], "neither, use DuckDB");
    wait_idle(&sessions, &id).await;
}
