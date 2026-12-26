//! Recording usage: the [`UsageLedger`] appends one line per request to the
//! session's `usage.jsonl` (voice mode's to `sessions/usage-voice.jsonl`) on
//! a writer thread of its own, so the agent loop never waits for the disk.

use super::index::{self, UsageIndex};
use super::record::{USAGE_FILE, UsageLine, UsageRecord, UsageSource};
use super::report::{CostPeriod, CostReport, build_report};
use crate::persistence::FileSessionPersistence;
use crate::persistence::layout::{SessionLayout, sub_agent_parent};
use anyhow::Result;
use llm::capabilities::Pricing;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tracing::{debug, warn};

/// Looks up the prices configured for a model, by model key or name.
pub type PriceLookup = Arc<dyn Fn(&str) -> Option<Pricing> + Send + Sync>;

const VOICE_USAGE_FILE: &str = "usage-voice.jsonl";

/// How long the configured prices are reused before the configuration is
/// read again.
const PRICES_TTL: Duration = Duration::from_secs(30);

/// The prices the user configured in `model-selection.json`; there are no
/// built-in ones.
pub fn configured_prices() -> PriceLookup {
    let cache: Mutex<Option<(Instant, Option<llm::provider_config::ConfigurationSystem>)>> =
        Mutex::new(None);
    Arc::new(move |model| {
        let mut cache = cache.lock().unwrap();
        let fresh = matches!(&*cache, Some((loaded, _)) if loaded.elapsed() < PRICES_TTL);
        if !fresh {
            let config = llm::provider_config::ConfigurationSystem::load()
                .inspect_err(|e| debug!("No model configuration for prices: {e:#}"))
                .ok();
            *cache = Some((Instant::now(), config));
        }
        cache
            .as_ref()
            .and_then(|(_, config)| config.as_ref())
            .and_then(|config| config.model_pricing(model))
    })
}

enum WriterMessage {
    Record {
        /// `None` for voice mode.
        session_id: Option<String>,
        at: i64,
        source: UsageSource,
        model: String,
        usage: llm::Usage,
    },
    Flush(std::sync::mpsc::Sender<()>),
}

/// Records what each LLM request used, per session, and answers what it
/// cost (see `docs/cost-overview.md`).
pub struct UsageLedger {
    persistence: FileSessionPersistence,
    prices: PriceLookup,
    writer: std::sync::mpsc::Sender<WriterMessage>,
    /// The aggregate index as last synced; the lock also keeps two syncs
    /// from running at once.
    index: Mutex<Option<UsageIndex>>,
}

impl UsageLedger {
    /// A ledger for the sessions of `persistence`, pricing requests without
    /// a reported cost at the configured prices.
    pub fn new(persistence: FileSessionPersistence) -> Arc<Self> {
        Self::with_prices(persistence, configured_prices())
    }

    pub fn with_prices(persistence: FileSessionPersistence, prices: PriceLookup) -> Arc<Self> {
        let (writer, messages) = std::sync::mpsc::channel();
        let layout = persistence.layout().clone();
        let writer_prices = prices.clone();
        let spawned = std::thread::Builder::new()
            .name("usage-writer".into())
            .spawn(move || write_records(layout, writer_prices, messages));
        if let Err(error) = spawned {
            warn!("Usage is not recorded, no writer thread: {error}");
        }
        Arc::new(Self {
            persistence,
            prices,
            writer,
            index: Mutex::new(None),
        })
    }

    /// Record what a request of `session_id` used. Returns at once; the
    /// line is priced and written on the writer thread. Usage of a
    /// sub-agent transcript's ID goes to its parent session.
    pub fn record(&self, session_id: &str, source: UsageSource, model: &str, usage: &llm::Usage) {
        self.send(Some(session_id.to_string()), source, model, usage);
    }

    /// Record what a response of voice mode's realtime `model` used.
    pub fn record_voice(&self, model: &str, usage: &llm::Usage) {
        self.send(None, UsageSource::Voice, model, usage);
    }

    fn send(
        &self,
        session_id: Option<String>,
        source: UsageSource,
        model: &str,
        usage: &llm::Usage,
    ) {
        if usage.context_tokens() == 0 && usage.cost.is_none() {
            return;
        }
        let _ = self.writer.send(WriterMessage::Record {
            session_id,
            at: unix_millis(SystemTime::now()),
            source,
            model: model.to_string(),
            usage: usage.clone(),
        });
    }

    /// Wait until everything recorded so far is written.
    pub fn flush(&self) {
        let (done, wait) = std::sync::mpsc::channel();
        if self.writer.send(WriterMessage::Flush(done)).is_ok() {
            let _ = wait.recv();
        }
    }

    /// A meter recording for `session_id`, attributed to `source` and
    /// `model`.
    pub fn meter(
        self: &Arc<Self>,
        session_id: &str,
        source: UsageSource,
        model: &str,
    ) -> UsageMeter {
        UsageMeter {
            ledger: self.clone(),
            session_id: session_id.to_string(),
            source,
            model: model.to_string(),
        }
    }

    /// What the sessions used in `period`, in the time zone `tz`. Brings
    /// the index up to date first, which reads the usage files that changed
    /// and, once per session, the usage in its journal from before it was
    /// recorded (see [`index::sync`]). Blocking: call it off the async
    /// runtime's workers.
    pub fn report<Tz: chrono::TimeZone>(&self, period: CostPeriod, tz: &Tz) -> Result<CostReport> {
        self.flush();
        let mut guard = self.index.lock().unwrap();
        let index = guard.get_or_insert_with(|| index::load(self.persistence.layout()));
        let names = index::session_names(&self.persistence);
        if index::sync(index, &self.persistence, &names, &self.prices)? {
            index::save(self.persistence.layout(), index);
        }
        Ok(build_report(index, period, tz))
    }
}

/// Records the usage of one LLM client's requests (see [`UsageMeter::wrap`]).
#[derive(Clone)]
pub struct UsageMeter {
    ledger: Arc<UsageLedger>,
    session_id: String,
    source: UsageSource,
    model: String,
}

impl UsageMeter {
    /// The same session, for requests of another source and model.
    pub fn for_source(&self, source: UsageSource, model: &str) -> Self {
        Self {
            source,
            model: model.to_string(),
            ..self.clone()
        }
    }

    pub fn record(&self, usage: &llm::Usage) {
        self.ledger
            .record(&self.session_id, self.source, &self.model, usage);
    }

    /// `inner`, recording the usage of every answer it gets.
    pub fn wrap(self, inner: Box<dyn llm::LLMProvider>) -> Box<dyn llm::LLMProvider> {
        Box::new(MeteredProvider { inner, meter: self })
    }
}

struct MeteredProvider {
    inner: Box<dyn llm::LLMProvider>,
    meter: UsageMeter,
}

#[async_trait::async_trait]
impl llm::LLMProvider for MeteredProvider {
    async fn send_message(
        &mut self,
        request: llm::LLMRequest,
        streaming_callback: Option<&llm::StreamingCallback>,
    ) -> Result<llm::LLMResponse> {
        let response = self.inner.send_message(request, streaming_callback).await?;
        self.meter.record(&response.usage);
        Ok(response)
    }

    fn set_retry_policy(&mut self, policy: llm::retry::RetryPolicy) {
        self.inner.set_retry_policy(policy);
    }

    fn supports_tool_search(&self) -> bool {
        self.inner.supports_tool_search()
    }
}

fn write_records(
    layout: SessionLayout,
    prices: PriceLookup,
    messages: std::sync::mpsc::Receiver<WriterMessage>,
) {
    while let Ok(message) = messages.recv() {
        match message {
            WriterMessage::Record {
                session_id,
                at,
                source,
                model,
                usage,
            } => {
                let price = prices(&model);
                let record = UsageRecord::new(at, source, model, &usage, price);
                let line = [UsageLine::Request(record)];
                let written = match &session_id {
                    Some(id) => {
                        let id = sub_agent_parent(id).map_or(id.as_str(), |(parent, _)| parent);
                        append_lines(&layout, id, &line)
                    }
                    None => append_voice_lines(&layout, &line),
                };
                if let Err(error) = written {
                    let owner = session_id.as_deref().unwrap_or("voice mode");
                    debug!("Usage of {owner} not recorded: {error:#}");
                }
            }
            WriterMessage::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Append `lines` to the session's usage file in one write. Fails when the
/// session's folder is gone, so a deleted session does not come back.
pub(super) fn append_lines(
    layout: &SessionLayout,
    session_id: &str,
    lines: &[UsageLine],
) -> Result<()> {
    let dir = layout.session_dir(session_id)?;
    anyhow::ensure!(dir.is_dir(), "no folder for session {session_id}");
    append_to(&dir.join(USAGE_FILE), lines)
}

/// Voice mode's usage file, at the root of the sessions directory.
pub(super) fn voice_usage_file(layout: &SessionLayout) -> std::path::PathBuf {
    layout.sessions_dir().join(VOICE_USAGE_FILE)
}

fn append_voice_lines(layout: &SessionLayout, lines: &[UsageLine]) -> Result<()> {
    std::fs::create_dir_all(layout.sessions_dir())?;
    append_to(&voice_usage_file(layout), lines)
}

fn append_to(path: &std::path::Path, lines: &[UsageLine]) -> Result<()> {
    let content: String = lines.iter().map(UsageLine::to_line).collect();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(content.as_bytes())?;
    Ok(())
}

pub(super) fn unix_millis(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => since.as_millis() as i64,
        Err(before) => -(before.duration().as_millis() as i64),
    }
}
