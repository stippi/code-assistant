//! The voice agent's event loop.
//!
//! One task per voice session. It owns the realtime connection, the audio
//! devices and the [`Floor`], and turns everything that happens — server
//! events, audio reports, tool completions, conversation events, timers —
//! into floor inputs, then carries out the floor's commands.

use super::floor::{Floor, FloorCommand, FloorConfig, FloorInput, FloorState, Timer};
use super::source::{NotificationSource, OpenRequests};
use super::tools::{ToolEffect, ToolOutcome, VoiceTools};
use super::{
    AudioEvent, AudioFactory, TranscriptEntry, TranscriptRole, VoiceActivity, VoiceAudio,
    VoiceConfig, VoiceStatus,
};
use crate::session::SessionService;
use crate::session::event_stream::{EventStream, StreamError, Subscription};
use crate::ui::UiEvent;
use anyhow::{Context, Result, anyhow, bail};
use llm::realtime::{
    ClientEvent, ErrorCause, Incoming, RealtimeConnection, RealtimeConnector, SAMPLE_RATE,
    ServerEvent, SessionSettings, decode_pcm16,
};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// Commands from the [`super::VoiceService`] to a running agent.
#[derive(Debug)]
pub(super) enum Control {
    Stop,
    SetMuted(bool),
}

const RECONNECT_ATTEMPTS: u32 = 3;
/// Bounds one connection attempt, including the credentials and endpoint
/// lookups a connector does first and the server's `session.created`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Bounds one voice tool call; all of them return without waiting for a
/// conversation's agent.
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
/// Transcript entries replayed into a renewed realtime session.
const RESEED_ENTRIES: usize = 30;
/// Appended to an assistant transcript the user barged into.
const INTERRUPTED_MARK: &str = "[interrupted by the user]";

const INSTRUCTIONS: &str = "\
You are the voice assistant of a coding-agent app. The user talks to you hands-free about their \
conversations with coding agents: what is running, what an agent found or changed, what an agent \
should do next. You cannot read or change code yourself. You act only through your tools: list \
conversations and projects, read a conversation, and send a message to a conversation (which starts \
a new one when you give no conversation id).

Speak briefly: one to three sentences unless the user asks for detail. Refer to conversations by \
title, never read ids or paths aloud, and summarise agent answers instead of reading code or long \
lists. When you start or message a conversation, confirm in a few words and move on; the agent \
works in the background. When you write a message for an agent, phrase it as a clear instruction \
with all the context the user gave you. If it is unclear which conversation the user means, ask.

Messages marked [background notification] come from the app, not the user. They tell you that a \
conversation finished or waits for the user. Mention them briefly when they are useful, after \
calling get_conversation for results. Answer in the language the user speaks.";

pub(super) struct VoiceAgent {
    config: VoiceConfig,
    /// Where the realtime usage is recorded.
    sessions: SessionService,
    connector: Arc<dyn RealtimeConnector>,
    events: EventStream,
    tools: VoiceTools,
    source: NotificationSource,
    subscription: Subscription,
    floor: Floor,
    connection: RealtimeConnection,
    audio: Box<dyn VoiceAudio>,
    audio_rx: mpsc::UnboundedReceiver<AudioEvent>,
    tool_tx: mpsc::UnboundedSender<(u64, String, ToolOutcome)>,
    tool_rx: mpsc::UnboundedReceiver<(u64, String, ToolOutcome)>,
    /// Bumped per realtime connection; tool results of an older one are
    /// dropped (their call ids mean nothing to the new session).
    generation: u64,
    timer: Option<(Timer, Instant)>,
    muted: bool,
    status: VoiceStatus,
    transcript: Vec<TranscriptEntry>,
    /// The assistant item of the latest assistant transcript entry, and the
    /// entry's index.
    last_assistant_entry: Option<(String, usize)>,
    /// Assistant items the user barged into: their transcript says more than
    /// the user heard.
    interrupted_items: HashSet<String>,
    /// Samples handed to the speakers since the devices opened.
    queued_samples: u64,
    /// The assistant item whose audio plays, with the sample offset its
    /// audio starts at.
    audio_item: Option<(String, u64)>,
}

impl VoiceAgent {
    /// Open audio and the realtime session. Fails without side effects
    /// left running.
    pub(super) async fn start(
        config: VoiceConfig,
        connector: Arc<dyn RealtimeConnector>,
        service: SessionService,
        events: EventStream,
        audio_factory: AudioFactory,
    ) -> Result<Self> {
        let open_requests = OpenRequests::default();
        // Subscribe before reading the initial states, so no transition
        // falls in between.
        let subscription = service.subscribe();
        let source =
            NotificationSource::new(service.clone(), config.notify, open_requests.clone()).await?;
        let sessions = service.clone();
        let tools = VoiceTools::new(service, open_requests);

        let settings = session_settings(&config, connector.as_ref());
        let connection = connect(connector.as_ref(), settings).await?;
        let (audio_tx, audio_rx) = mpsc::unbounded_channel();
        let audio = audio_factory(audio_tx).context("Failed to open the audio devices")?;
        let (tool_tx, tool_rx) = mpsc::unbounded_channel();
        let floor = Floor::new(FloorConfig {
            cooling: config.cooling(),
            ..FloorConfig::default()
        });

        let agent = Self {
            config,
            sessions,
            connector,
            events,
            tools,
            source,
            subscription,
            floor,
            connection,
            audio,
            audio_rx,
            tool_tx,
            tool_rx,
            generation: 0,
            timer: None,
            muted: false,
            status: VoiceStatus {
                activity: VoiceActivity::Listening,
                ..VoiceStatus::default()
            },
            transcript: Vec::new(),
            last_assistant_entry: None,
            interrupted_items: HashSet::new(),
            queued_samples: 0,
            audio_item: None,
        };
        Ok(agent)
    }

    /// Run until stopped. Returns the error that ended the session, if any.
    pub(super) async fn run(mut self, mut control: mpsc::UnboundedReceiver<Control>) -> Result<()> {
        self.publish_status();
        loop {
            let timer = self.timer;
            tokio::select! {
                command = control.recv() => match command {
                    Some(Control::SetMuted(muted)) => {
                        self.muted = muted;
                        self.audio.set_capture_muted(muted);
                        if muted {
                            self.floor_input(FloorInput::CaptureMuted);
                        }
                        self.publish_status();
                    }
                    Some(Control::Stop) | None => return Ok(()),
                },
                incoming = self.connection.incoming.recv() => match incoming {
                    Some(Incoming::Event(event)) => self.on_server_event(event),
                    Some(Incoming::Closed(reason)) => self.reconnect(reason).await?,
                    None => self.reconnect(None).await?,
                },
                audio = self.audio_rx.recv() => match audio {
                    Some(AudioEvent::Captured(samples)) => {
                        if !self.muted {
                            self.send(ClientEvent::AppendAudio(samples));
                        }
                    }
                    Some(AudioEvent::Drained) => self.floor_input(FloorInput::PlaybackDrained),
                    Some(AudioEvent::Failed(message)) => {
                        return Err(anyhow!("Audio device failed: {message}"));
                    }
                    None => return Err(anyhow!("The audio devices closed")),
                },
                Some((generation, call_id, outcome)) = self.tool_rx.recv() => {
                    if generation == self.generation {
                        self.on_tool_completed(call_id, outcome);
                    }
                }
                event = self.subscription.recv() => {
                    let inputs = match event {
                        Ok(event) => self.source.on_event(&event).await,
                        Err(StreamError::Lagged { .. }) => self.source.resync().await,
                        Err(StreamError::Closed) => return Err(anyhow!("The app is shutting down")),
                    };
                    for input in inputs {
                        self.floor_input(input);
                    }
                }
                _ = sleep_until(timer) => {
                    if let Some((fired, _)) = self.timer.take() {
                        self.floor_input(FloorInput::TimerFired(fired));
                    }
                }
            }
        }
    }

    fn on_server_event(&mut self, event: ServerEvent) {
        match event {
            // `connect` waited for `session.created`.
            ServerEvent::SessionCreated | ServerEvent::SessionUpdated => {}
            ServerEvent::ResponseCreated { .. } => self.floor_input(FloorInput::ResponseCreated),
            ServerEvent::OutputItemAdded { .. } => {}
            ServerEvent::AudioDelta { item_id, delta } => self.on_audio_delta(item_id, &delta),
            ServerEvent::AudioTranscriptDone {
                item_id,
                transcript,
            } => {
                let transcript = if self.interrupted_items.contains(&item_id) {
                    format!("{transcript} {INTERRUPTED_MARK}")
                } else {
                    transcript
                };
                self.record(TranscriptRole::Assistant, transcript);
                if self.transcript.last().map(|e| e.role) == Some(TranscriptRole::Assistant) {
                    self.last_assistant_entry = Some((item_id, self.transcript.len() - 1));
                }
            }
            ServerEvent::InputTranscription { transcript, .. } => {
                self.record(TranscriptRole::User, transcript)
            }
            ServerEvent::SpeechStarted => self.floor_input(FloorInput::SpeechStarted),
            ServerEvent::SpeechStopped => self.floor_input(FloorInput::SpeechStopped),
            ServerEvent::OutputItemDone { item } => {
                if item.kind == "function_call" {
                    let name = item.name.unwrap_or_default();
                    let call_id = item.call_id.unwrap_or_default();
                    let arguments = item.arguments.unwrap_or_default();
                    self.start_tool(name, call_id, arguments);
                }
            }
            ServerEvent::ResponseDone { response } => {
                debug!(
                    "Realtime response {} done: {:?}",
                    response.id, response.status
                );
                if let Some(usage) = &response.usage {
                    self.record_usage(usage.to_usage());
                }
                match response.status.as_deref() {
                    Some("failed") => self.report_error(format!(
                        "The model's answer failed: {}",
                        response
                            .status_reason()
                            .unwrap_or_else(|| "no reason given".into())
                    )),
                    Some("incomplete") => warn!(
                        "Realtime response {} incomplete: {}",
                        response.id,
                        response.status_reason().unwrap_or_default()
                    ),
                    Some("completed") if self.status.error.is_some() => {
                        self.status.error = None;
                        self.publish_status();
                    }
                    _ => {}
                }
                let pending = self.pending_playback();
                self.floor_input(FloorInput::ResponseDone {
                    pending_playback: pending,
                });
            }
            ServerEvent::Error { error } => match error.cause() {
                // Cancelling a response that just ended, truncating audio
                // that raced the item's end: the floor moved on already.
                ErrorCause::CancelResponse | ErrorCause::TruncateItem => debug!(
                    "Realtime error for our {:?} ({}): {}",
                    error.cause(),
                    error.code.as_deref().unwrap_or("-"),
                    error.message
                ),
                ErrorCause::CreateResponse => {
                    self.report_error(error.message);
                    self.floor_input(FloorInput::CreateFailed);
                }
                ErrorCause::Other => self.report_error(error.message),
            },
            ServerEvent::Other => {}
        }
    }

    fn on_audio_delta(&mut self, item_id: String, delta: &str) {
        // Audio of a response the user interrupted, generated before the
        // server got our cancel (invariant 5).
        if !self.floor.plays_audio() {
            return;
        }
        let samples = match decode_pcm16(delta) {
            Ok(samples) => samples,
            Err(e) => {
                warn!("Undecodable realtime audio: {e}");
                return;
            }
        };
        if self
            .audio_item
            .as_ref()
            .is_none_or(|(id, _)| *id != item_id)
        {
            self.audio_item = Some((item_id, self.queued_samples));
        }
        self.queued_samples += samples.len() as u64;
        self.audio.play(samples);
    }

    fn start_tool(&mut self, name: String, call_id: String, arguments: String) {
        info!("Voice tool call {name} {arguments}");
        self.record(TranscriptRole::Tool, format!("{name} {arguments}"));
        self.floor_input(FloorInput::ToolStarted);
        let tools = self.tools.clone();
        let tx = self.tool_tx.clone();
        let generation = self.generation;
        tokio::spawn(async move {
            // Every call must report back: the floor holds notifications
            // while a tool runs.
            let call = tokio::spawn(async move { tools.call(&name, &arguments).await });
            let abort = call.abort_handle();
            let outcome = match tokio::time::timeout(TOOL_TIMEOUT, call).await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(e)) => ToolOutcome::error(anyhow!("The tool failed: {e}")),
                Err(_) => {
                    abort.abort();
                    ToolOutcome::error(anyhow!(
                        "The tool did not finish within {}s",
                        TOOL_TIMEOUT.as_secs()
                    ))
                }
            };
            let _ = tx.send((generation, call_id, outcome));
        });
    }

    fn on_tool_completed(&mut self, call_id: String, outcome: ToolOutcome) {
        for effect in outcome.effects {
            match effect {
                ToolEffect::Read(conversation_id) => {
                    self.floor_input(FloorInput::ConversationRead { conversation_id })
                }
                ToolEffect::Touched(conversation_id) => self.source.touch(&conversation_id),
            }
        }
        self.floor_input(FloorInput::ToolCompleted {
            call_id,
            output: outcome.output,
        });
    }

    fn floor_input(&mut self, input: FloorInput) {
        let commands = self.floor.handle(input);
        self.execute(commands);
        self.sync_status();
    }

    fn execute(&mut self, commands: Vec<FloorCommand>) {
        for command in commands {
            match command {
                FloorCommand::CancelResponse => self.send(ClientEvent::CancelResponse),
                FloorCommand::StopPlayback => self.stop_playback(),
                FloorCommand::SendToolOutput { call_id, output } => {
                    self.send(ClientEvent::FunctionCallOutput { call_id, output })
                }
                FloorCommand::SendNotification(text) => {
                    self.record(TranscriptRole::Notification, text.clone());
                    self.send(ClientEvent::SystemMessage(text));
                }
                FloorCommand::CreateResponse => self.send(ClientEvent::CreateResponse),
                FloorCommand::StartTimer(timer, after) => {
                    self.timer = Some((timer, Instant::now() + after))
                }
                FloorCommand::CancelTimer => self.timer = None,
            }
        }
    }

    /// Barge-in: silence the speakers and cut the server's copy of the
    /// item to what the user heard, so the model does not believe it said
    /// the rest.
    fn stop_playback(&mut self) {
        let played = self.audio.played_samples();
        if let Some((item_id, start)) = self.audio_item.take()
            && played < self.queued_samples
        {
            self.mark_interrupted(&item_id);
            let heard = played.saturating_sub(start);
            self.send(ClientEvent::TruncateItem {
                item_id,
                audio_end_ms: samples_to_ms(heard),
            });
        }
        self.audio.clear_playback();
        self.queued_samples = played;
    }

    fn pending_playback(&self) -> Duration {
        let pending = self
            .queued_samples
            .saturating_sub(self.audio.played_samples());
        Duration::from_millis(samples_to_ms(pending))
    }

    /// Replace a closed realtime session with a fresh one that knows the
    /// conversation so far.
    async fn reconnect(&mut self, reason: Option<String>) -> Result<()> {
        info!("Realtime session closed ({reason:?}); reconnecting");
        self.status.activity = VoiceActivity::Connecting;
        self.publish_status();
        self.audio.clear_playback();
        self.queued_samples = self.audio.played_samples();
        self.audio_item = None;

        let mut last_error = anyhow!("connection closed: {}", reason.unwrap_or_default());
        for attempt in 0..RECONNECT_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
            }
            let settings = session_settings(&self.config, self.connector.as_ref());
            match connect(self.connector.as_ref(), settings).await {
                Ok(connection) => {
                    self.connection = connection;
                    self.generation += 1;
                    if let Some(summary) = self.transcript_summary() {
                        self.send(ClientEvent::SystemMessage(summary));
                    }
                    let commands = self.floor.reconnected();
                    self.execute(commands);
                    self.status.activity = self.floor_activity();
                    self.publish_status();
                    return Ok(());
                }
                Err(e) => {
                    warn!("Realtime reconnect attempt {} failed: {e:#}", attempt + 1);
                    last_error = e;
                }
            }
        }
        Err(last_error.context("The realtime session could not be renewed"))
    }

    fn transcript_summary(&self) -> Option<String> {
        let start = self.transcript.len().saturating_sub(RESEED_ENTRIES);
        let lines: Vec<String> = self.transcript[start..]
            .iter()
            .filter_map(|entry| match entry.role {
                TranscriptRole::User => Some(format!("User: {}", entry.text)),
                TranscriptRole::Assistant => Some(format!("You: {}", entry.text)),
                TranscriptRole::Tool => Some(format!("(tool call: {})", entry.text)),
                TranscriptRole::Notification | TranscriptRole::Error => None,
            })
            .collect();
        (!lines.is_empty()).then(|| {
            format!(
                "The connection was renewed. The voice conversation so far:\n{}",
                lines.join("\n")
            )
        })
    }

    /// An error the session survives: logged, shown in the transcript and
    /// on the status until a response completes again.
    /// Record a response's usage for the cost overview, without waiting.
    fn record_usage(&self, usage: llm::Usage) {
        let model = match self.config.provider.is_empty() {
            true => self.config.model.clone(),
            false => format!("{}/{}", self.config.provider, self.config.model),
        };
        let sessions = self.sessions.clone();
        tokio::spawn(async move {
            if let Err(error) = sessions.record_voice_usage(model, usage).await {
                debug!("Voice usage not recorded: {error:#}");
            }
        });
    }

    fn report_error(&mut self, message: String) {
        warn!("Realtime error: {message}");
        self.record(TranscriptRole::Error, message.clone());
        self.status.error = Some(message);
        self.publish_status();
    }

    /// The user barged into `item_id`. Its transcript, already recorded or
    /// still to come, says more than the user heard.
    fn mark_interrupted(&mut self, item_id: &str) {
        self.interrupted_items.insert(item_id.to_string());
        if let Some((id, index)) = &self.last_assistant_entry
            && id == item_id
            && let Some(entry) = self.transcript.get_mut(*index)
        {
            entry.text = format!("{} {INTERRUPTED_MARK}", entry.text);
            self.last_assistant_entry = None;
        }
    }

    fn send(&self, event: ClientEvent) {
        // A closed connection shows up on the incoming side.
        let _ = self.connection.outgoing.send(event);
    }

    fn record(&mut self, role: TranscriptRole, text: String) {
        if text.trim().is_empty() {
            return;
        }
        let entry = TranscriptEntry { role, text };
        self.events.publish_app(UiEvent::VoiceTranscript {
            entry: entry.clone(),
        });
        self.transcript.push(entry);
    }

    fn sync_status(&mut self) {
        if self.status.activity == VoiceActivity::Connecting {
            return;
        }
        let activity = self.floor_activity();
        let queued = self.floor.queued_notifications();
        if activity != self.status.activity || queued != self.status.queued_notifications {
            self.status.activity = activity;
            self.status.queued_notifications = queued;
            self.publish_status();
        }
    }

    fn floor_activity(&self) -> VoiceActivity {
        match self.floor.state() {
            FloorState::Speaking => VoiceActivity::Speaking,
            FloorState::UserTurn => VoiceActivity::UserSpeaking,
            FloorState::Idle | FloorState::Cooling => VoiceActivity::Listening,
        }
    }

    fn publish_status(&mut self) {
        self.status.muted = self.muted;
        self.events.publish_app(UiEvent::VoiceStatusChanged {
            status: self.status.clone(),
        });
    }
}

/// Open a session, configure it, and wait until the server accepted both.
/// A server that rejects the session (an invalid API key, an unknown model)
/// still accepts the WebSocket, then sends an `error` event and closes; a
/// rejected `session.update` (an unknown voice or transcription model, a
/// tool schema) would leave the session on server defaults. Either is a
/// failed attempt carrying the server's message, not a connection.
async fn connect(
    connector: &dyn RealtimeConnector,
    settings: SessionSettings,
) -> Result<RealtimeConnection> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut connection = connector.connect().await?;
        let mut configuring = false;
        loop {
            match connection.incoming.recv().await {
                Some(Incoming::Event(ServerEvent::SessionCreated)) if !configuring => {
                    let _ = connection
                        .outgoing
                        .send(ClientEvent::SessionUpdate(settings.clone()));
                    configuring = true;
                }
                Some(Incoming::Event(ServerEvent::SessionUpdated)) if configuring => {
                    return Ok(connection);
                }
                Some(Incoming::Event(ServerEvent::Error { error })) if configuring => bail!(
                    "The realtime server rejected the voice settings: {}",
                    error.message
                ),
                Some(Incoming::Event(ServerEvent::Error { error })) => {
                    bail!(
                        "The realtime server rejected the session: {}",
                        error.message
                    )
                }
                Some(Incoming::Event(_)) => {}
                Some(Incoming::Closed(reason)) => bail!(
                    "The realtime server closed the connection before the session started{}",
                    reason.map(|r| format!(" ({r})")).unwrap_or_default()
                ),
                None => {
                    bail!("The realtime server closed the connection before the session started")
                }
            }
        }
    })
    .await
    .map_err(|_| {
        anyhow!(
            "No realtime connection after {}s",
            CONNECT_TIMEOUT.as_secs()
        )
    })?
}

fn session_settings(config: &VoiceConfig, connector: &dyn RealtimeConnector) -> SessionSettings {
    SessionSettings {
        model: connector.declares_model().then(|| config.model.clone()),
        instructions: INSTRUCTIONS.to_string(),
        voice: config.voice.clone(),
        tools: VoiceTools::definitions(),
        turn_detection: config.turn_detection(),
        transcription_model: config.transcription(),
    }
}

fn samples_to_ms(samples: u64) -> u64 {
    samples * 1000 / SAMPLE_RATE as u64
}

async fn sleep_until(timer: Option<(Timer, Instant)>) {
    match timer {
        Some((_, deadline)) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
