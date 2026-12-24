//! Session-scoped wakeups: the agent arms a timed continuation of its own
//! session ("check the build in 20 minutes"); when the deadline passes, a
//! framed message is injected and a turn is started — the session stays
//! idle-but-alive in between, exactly like between user messages.
//!
//! Wakeups are deliberately not persisted: they die with the process. Durable
//! cross-session scheduling is an application concern (see
//! `docs/session-wakeups.md`). What is persisted is the `schedule_wakeup`
//! result: which process armed the wakeup and, once it fired, when — so a
//! frontend can tell an armed wakeup from one lost with a restart.
//!
//! Wakeup ids are numbered per session (1, 2, 3, … across restarts, seeded
//! from the session's history), so the model sees short ids; internally a
//! wakeup is identified by session and id.
//!
//! A recurring wakeup carries a [`WakeupSchedule`] (a cron expression in
//! local time). After it fires it stays armed under the same id, due at the
//! schedule's next occurrence after the firing — occurrences missed while
//! the machine slept or the app was busy fold into that one firing.
//!
//! Deadlines are kept on the wall clock: the monotonic clock timers run on
//! stops while the machine sleeps (macOS), so a timer alone would fire a
//! wakeup that came due during sleep only as long after waking as the
//! machine slept. The scheduler looks at the wall clock at least every
//! [`WALL_CLOCK_CHECK`] instead, and fires what is due. Armed wakeups do not
//! keep the machine awake: one that came due while it slept fires soon after
//! it wakes.

use crate::session::SessionService;
use agent_core::SerializedToolExecution;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// How often the scheduler looks at the wall clock while a wakeup is armed,
/// at the longest: a wakeup that came due while the machine slept fires at
/// most this long after it woke up.
pub const WALL_CLOCK_CHECK: Duration = Duration::from_secs(15);

/// The wall clock wakeups are scheduled on; tests substitute one that can
/// jump ahead like it does over a sleep of the machine.
pub(crate) type WallClock = Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>;

fn system_clock() -> WallClock {
    Arc::new(chrono::Utc::now)
}

/// Start of the frame of an injected wakeup message, so the agent and the
/// transcript can tell it from a human message: `[scheduled wakeup #3] …`.
const WAKEUP_FRAME: &str = "[scheduled wakeup";

/// The message injected when wakeup `id` fires.
pub fn wakeup_message(id: u64, prompt: &str) -> String {
    format!("{WAKEUP_FRAME} #{id}] {prompt}")
}

/// The message injected when recurring wakeup `id` fires: the frame says it
/// stays armed and when it is due `next` (`None`: the schedule has no
/// further occurrence), so the agent does not schedule it again.
pub fn recurring_wakeup_message(
    id: u64,
    prompt: &str,
    schedule: &WakeupSchedule,
    next: Option<chrono::DateTime<chrono::Utc>>,
) -> String {
    let cron = &schedule.cron;
    match next {
        Some(next) => format!(
            "{WAKEUP_FRAME} #{id}, recurring \"{cron}\", stays armed; next due {}] {prompt}",
            format_local(next)
        ),
        None => {
            format!("{WAKEUP_FRAME} #{id}, recurring \"{cron}\", no further occurrence] {prompt}")
        }
    }
}

/// A wall-clock time as the model reads it: local, with weekday and offset.
pub fn format_local(time: chrono::DateTime<chrono::Utc>) -> String {
    time.with_timezone(&chrono::Local)
        .format("%a %Y-%m-%d %H:%M %:z")
        .to_string()
}

/// The schedule of a recurring wakeup: a standard 5-field cron expression
/// (minute hour day-of-month month day-of-week), evaluated in the user's
/// local time zone. Plain data, so it can be recorded with the wakeup.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WakeupSchedule {
    pub cron: String,
}

impl WakeupSchedule {
    /// Parse and check `expression`: five fields, every one in range, and
    /// at least one occurrence ahead.
    pub fn parse(expression: &str) -> anyhow::Result<Self> {
        let cron = expression.split_whitespace().collect::<Vec<_>>().join(" ");
        cron_parser().parse(&cron).map_err(|e| {
            anyhow::anyhow!(
                "invalid cron expression {expression:?}: {e}. Expected 5 fields \
                 (minute hour day-of-month month day-of-week), e.g. \"0 8 * * 1-5\" \
                 for weekdays at 08:00"
            )
        })?;
        let schedule = Self { cron };
        if schedule.next_after(&chrono::Local::now()).is_none() {
            anyhow::bail!("cron expression {expression:?} never fires");
        }
        Ok(schedule)
    }

    /// The first occurrence strictly after `after`, in `after`'s time zone.
    pub fn next_after<Tz: chrono::TimeZone>(
        &self,
        after: &chrono::DateTime<Tz>,
    ) -> Option<chrono::DateTime<Tz>> {
        cron_parser()
            .parse(&self.cron)
            .ok()?
            .find_next_occurrence(after, false)
            .ok()
    }

    /// The first occurrence strictly after `after` in local time.
    pub fn next_after_local(
        &self,
        after: chrono::DateTime<chrono::Utc>,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        self.next_after(&after.with_timezone(&chrono::Local))
            .map(|next| next.to_utc())
    }
}

/// Standard cron: five fields, no seconds.
fn cron_parser() -> croner::parser::CronParser {
    croner::parser::CronParser::builder()
        .seconds(croner::parser::Seconds::Disallowed)
        .build()
}

/// An injected wakeup message, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedWakeupMessage<'a> {
    /// `None` for messages recorded before they carried the id.
    pub id: Option<u64>,
    pub prompt: &'a str,
}

/// Parse an injected wakeup message; `None` for any other message.
pub fn parse_wakeup_message(message: &str) -> Option<ParsedWakeupMessage<'_>> {
    let rest = message.strip_prefix(WAKEUP_FRAME)?;
    let (id, prompt) = match rest.strip_prefix(" #") {
        Some(numbered) => {
            let digits = numbered
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(numbered.len());
            let (id, frame) = numbered.split_at(digits);
            // A recurring wakeup's frame goes on: `, recurring "…", …]`.
            let (details, prompt) = frame.split_once(']')?;
            if !details.is_empty() && !details.starts_with(',') {
                return None;
            }
            (Some(id.parse().ok()?), prompt)
        }
        None => (None, rest.strip_prefix(']')?),
    };
    Some(ParsedWakeupMessage {
        id,
        prompt: prompt.trim(),
    })
}

/// Identifies this process among the ones that ran before: a wakeup whose
/// result names another instance was lost with that process.
pub fn process_instance() -> &'static str {
    static INSTANCE: LazyLock<String> = LazyLock::new(|| {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("{:x}-{started:x}", std::process::id())
    });
    &INSTANCE
}

/// The highest wakeup id `executions` (a session's history) already use.
pub fn highest_wakeup_id(executions: &[SerializedToolExecution]) -> u64 {
    executions
        .iter()
        .filter(|exec| exec.tool_name == "schedule_wakeup")
        .filter_map(|exec| exec.result_json.get("wakeup_id")?.as_u64())
        .max()
        .unwrap_or(0)
}

/// A wakeup still to fire, as frontends show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmedWakeupInfo {
    pub id: u64,
    /// The next time it fires.
    pub fires_at: chrono::DateTime<chrono::Utc>,
    pub prompt: String,
    /// Set for a recurring wakeup, which stays armed after it fired.
    pub schedule: Option<WakeupSchedule>,
}

/// Delivers a fired wakeup into a session. The production implementation is
/// [`SessionService`]; tests substitute a recorder.
#[async_trait::async_trait]
pub trait WakeupSink: Send + Sync + 'static {
    async fn fire(&self, session_id: &str, wakeup_id: u64, message: &str);

    /// The wakeups still to fire in `session_id` changed (soonest first).
    fn armed_changed(&self, _session_id: &str, _armed: Vec<ArmedWakeupInfo>) {}
}

#[async_trait::async_trait]
impl WakeupSink for SessionService {
    async fn fire(&self, session_id: &str, wakeup_id: u64, message: &str) {
        if let Err(e) = self
            .inject_wakeup(session_id.to_string(), wakeup_id, message.to_string())
            .await
        {
            warn!("Failed to deliver wakeup to session {session_id}: {e}");
        }
    }

    fn armed_changed(&self, session_id: &str, armed: Vec<ArmedWakeupInfo>) {
        self.publish_armed_wakeups(session_id, armed);
    }
}

struct ArmedWakeup {
    session_id: String,
    id: u64,
    fires_at: chrono::DateTime<chrono::Utc>,
    prompt: String,
    schedule: Option<WakeupSchedule>,
}

impl ArmedWakeup {
    fn info(&self) -> ArmedWakeupInfo {
        ArmedWakeupInfo {
            id: self.id,
            fires_at: self.fires_at,
            prompt: self.prompt.clone(),
            schedule: self.schedule.clone(),
        }
    }
}

/// The wakeups still to fire per session, kept by the scheduler task.
type ArmedBySession = Arc<Mutex<HashMap<String, Vec<ArmedWakeupInfo>>>>;

enum Command {
    Arm(ArmedWakeup),
    Cancel { session_id: String, id: u64 },
    CancelSession { session_id: String },
}

/// Cloneable handle to the wakeup scheduler task.
#[derive(Clone)]
pub struct WakeupHandle {
    tx: mpsc::UnboundedSender<Command>,
    /// The last id issued per session.
    issued: Arc<Mutex<HashMap<String, u64>>>,
    armed: ArmedBySession,
    clock: WallClock,
}

impl WakeupHandle {
    /// Arm a wakeup for `session_id`, firing after `delay`. Returns its id
    /// (for cancellation): the next one of the session, above `used`, the
    /// highest id its history already uses.
    pub fn arm(&self, session_id: String, used: u64, delay: Duration, prompt: String) -> u64 {
        let id = self.next_id(&session_id, used);
        let delay = chrono::TimeDelta::from_std(delay).unwrap_or(chrono::TimeDelta::MAX);
        let _ = self.tx.send(Command::Arm(ArmedWakeup {
            session_id,
            id,
            fires_at: (self.clock)()
                .checked_add_signed(delay)
                .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
            prompt,
            schedule: None,
        }));
        id
    }

    /// Arm a recurring wakeup for `session_id`, firing at every occurrence
    /// of `schedule`. Returns its id (as [`Self::arm`]) and when it first
    /// fires; `None` when the schedule has no occurrence ahead.
    pub fn arm_recurring(
        &self,
        session_id: String,
        used: u64,
        schedule: WakeupSchedule,
        prompt: String,
    ) -> Option<(u64, chrono::DateTime<chrono::Utc>)> {
        let now = (self.clock)();
        let fires_at = schedule.next_after_local(now)?;
        let id = self.next_id(&session_id, used);
        let _ = self.tx.send(Command::Arm(ArmedWakeup {
            session_id,
            id,
            fires_at,
            prompt,
            schedule: Some(schedule),
        }));
        Some((id, fires_at))
    }

    /// The next wakeup id of `session_id`, above `used`.
    fn next_id(&self, session_id: &str, used: u64) -> u64 {
        let mut issued = self.issued.lock().unwrap();
        let last = issued.entry(session_id.to_string()).or_default();
        *last = (*last).max(used) + 1;
        *last
    }

    /// The wakeups still to fire in `session_id`, soonest first.
    pub fn armed(&self, session_id: &str) -> Vec<ArmedWakeupInfo> {
        self.armed
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Cancel a single wakeup of a session — a session cannot cancel another
    /// session's wakeups.
    pub fn cancel(&self, session_id: String, id: u64) {
        let _ = self.tx.send(Command::Cancel { session_id, id });
    }

    /// Cancel all wakeups of a session (used when the session is deleted).
    pub fn cancel_session(&self, session_id: String) {
        let _ = self.tx.send(Command::CancelSession { session_id });
    }
}

/// A [`WakeupHandle`] bound to one session, handed to tools through
/// `ToolServices` — the session id comes from the wiring, not the model.
#[derive(Clone)]
pub struct SessionWakeups {
    pub handle: WakeupHandle,
    pub session_id: String,
    /// The highest wakeup id the session's history uses
    /// ([`highest_wakeup_id`]), so ids continue across restarts.
    pub used_ids: u64,
}

impl SessionWakeups {
    pub fn arm(&self, delay: Duration, prompt: String) -> u64 {
        self.handle
            .arm(self.session_id.clone(), self.used_ids, delay, prompt)
    }

    pub fn arm_recurring(
        &self,
        schedule: WakeupSchedule,
        prompt: String,
    ) -> Option<(u64, chrono::DateTime<chrono::Utc>)> {
        self.handle
            .arm_recurring(self.session_id.clone(), self.used_ids, schedule, prompt)
    }

    pub fn cancel(&self, id: u64) {
        self.handle.cancel(self.session_id.clone(), id);
    }
}

/// Spawn the scheduler task. One per process; the handle is cheap to clone.
///
/// Armed wakeups do not keep the machine awake: one that came due while it
/// slept fires at most [`WALL_CLOCK_CHECK`] after it woke up.
pub fn spawn_wakeup_scheduler(sink: impl WakeupSink) -> WakeupHandle {
    spawn_scheduler_with_clock(sink, system_clock())
}

/// [`spawn_wakeup_scheduler`] on the wall clock `clock`.
pub(crate) fn spawn_scheduler_with_clock(sink: impl WakeupSink, clock: WallClock) -> WakeupHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let armed = ArmedBySession::default();
    tokio::spawn(run_scheduler(rx, sink, armed.clone(), clock.clone()));
    WakeupHandle {
        tx,
        issued: Arc::default(),
        armed,
        clock,
    }
}

/// Bring the shared view of `session_id`'s wakeups in line with `armed` and
/// tell the sink.
fn publish_session(
    session_id: &str,
    armed: &BTreeMap<u64, ArmedWakeup>,
    shared: &ArmedBySession,
    sink: &impl WakeupSink,
) {
    let mut wakeups: Vec<ArmedWakeupInfo> = armed
        .values()
        .filter(|w| w.session_id == session_id)
        .map(ArmedWakeup::info)
        .collect();
    wakeups.sort_by_key(|w| w.fires_at);
    {
        let mut shared = shared.lock().unwrap();
        if wakeups.is_empty() {
            shared.remove(session_id);
        } else {
            shared.insert(session_id.to_string(), wakeups.clone());
        }
    }
    sink.armed_changed(session_id, wakeups);
}

async fn run_scheduler(
    mut rx: mpsc::UnboundedReceiver<Command>,
    sink: impl WakeupSink,
    shared: ArmedBySession,
    clock: WallClock,
) {
    // Keyed by arm order, which breaks fire-time ties deterministically.
    let mut armed: BTreeMap<u64, ArmedWakeup> = BTreeMap::new();
    let next_key = AtomicU64::new(0);

    loop {
        // Until the soonest deadline, but no longer than the wall clock may
        // have jumped ahead unnoticed (a sleep of the machine).
        let next_check = armed.values().map(|w| w.fires_at).min().map(|fires_at| {
            (fires_at - clock())
                .to_std()
                .unwrap_or_default()
                .min(WALL_CLOCK_CHECK)
        });

        tokio::select! {
            command = rx.recv() => {
                let Some(command) = command else {
                    // All handles dropped; nothing can arm or fire anymore.
                    break;
                };
                let session_id = match command {
                    Command::Arm(wakeup) => {
                        debug!(
                            "Wakeup {} armed for session {} at {}",
                            wakeup.id, wakeup.session_id, wakeup.fires_at
                        );
                        let session_id = wakeup.session_id.clone();
                        armed.insert(next_key.fetch_add(1, Ordering::Relaxed), wakeup);
                        session_id
                    }
                    Command::Cancel { session_id, id } => {
                        armed.retain(|_, w| !(w.session_id == session_id && w.id == id));
                        debug!("Wakeup {id} of session {session_id} cancelled");
                        session_id
                    }
                    Command::CancelSession { session_id } => {
                        armed.retain(|_, w| w.session_id != session_id);
                        session_id
                    }
                };
                publish_session(&session_id, &armed, &shared, &sink);
            }
            _ = sleep_or_never(next_check) => {
                let now = clock();
                // Soonest first: after a sleep of the machine several may be due.
                let mut due: Vec<(chrono::DateTime<chrono::Utc>, u64)> = armed
                    .iter()
                    .filter(|(_, w)| w.fires_at <= now)
                    .map(|(key, w)| (w.fires_at, *key))
                    .collect();
                due.sort();
                let due: Vec<u64> = due.into_iter().map(|(_, key)| key).collect();
                for key in due {
                    let mut wakeup = armed.remove(&key).expect("due key was just collected");
                    debug!("Wakeup {} fires for session {}", wakeup.id, wakeup.session_id);
                    let (session_id, id) = (wakeup.session_id.clone(), wakeup.id);
                    let message = match wakeup.schedule.clone() {
                        None => wakeup_message(id, &wakeup.prompt),
                        Some(schedule) => {
                            // From the firing on (never before the occurrence
                            // that fires): occurrences missed meanwhile fold
                            // into this one firing.
                            let now = clock();
                            let next = schedule.next_after_local(now.max(wakeup.fires_at));
                            let message =
                                recurring_wakeup_message(id, &wakeup.prompt, &schedule, next);
                            if let Some(next) = next {
                                wakeup.fires_at = next;
                                armed.insert(next_key.fetch_add(1, Ordering::Relaxed), wakeup);
                            }
                            message
                        }
                    };
                    publish_session(&session_id, &armed, &shared, &sink);
                    sink.fire(&session_id, id, &message).await;
                }
            }
        }
    }
}

async fn sleep_or_never(duration: Option<Duration>) {
    match duration {
        Some(duration) => tokio::time::sleep(duration).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingSink {
        fired: Mutex<Vec<(String, String)>>,
        armed: Mutex<Vec<(String, Vec<u64>)>>,
    }

    #[async_trait::async_trait]
    impl WakeupSink for Arc<RecordingSink> {
        fn armed_changed(&self, session_id: &str, armed: Vec<ArmedWakeupInfo>) {
            self.armed
                .lock()
                .unwrap()
                .push((session_id.to_string(), armed.iter().map(|w| w.id).collect()));
        }

        async fn fire(&self, session_id: &str, _wakeup_id: u64, message: &str) {
            self.fired
                .lock()
                .unwrap()
                .push((session_id.to_string(), message.to_string()));
        }
    }

    #[test]
    fn wakeup_messages_parse_with_and_without_id() {
        assert_eq!(
            parse_wakeup_message(&wakeup_message(3, "check the build")),
            Some(ParsedWakeupMessage {
                id: Some(3),
                prompt: "check the build"
            })
        );
        // Recorded before messages carried the id.
        assert_eq!(
            parse_wakeup_message("[scheduled wakeup] check the build"),
            Some(ParsedWakeupMessage {
                id: None,
                prompt: "check the build"
            })
        );
        assert_eq!(parse_wakeup_message("check the build"), None);
    }

    #[test]
    fn recurring_wakeup_messages_say_so_and_parse() {
        let schedule = WakeupSchedule::parse("0 8 * * 1-5").unwrap();
        let next = chrono::Utc::now();
        let message = recurring_wakeup_message(3, "summarise my PRs", &schedule, Some(next));
        assert!(message.contains("recurring \"0 8 * * 1-5\""), "{message}");
        assert!(message.contains("stays armed"), "{message}");
        assert!(message.contains(&format_local(next)), "{message}");
        let expected = Some(ParsedWakeupMessage {
            id: Some(3),
            prompt: "summarise my PRs",
        });
        assert_eq!(parse_wakeup_message(&message), expected);
        let last = recurring_wakeup_message(3, "summarise my PRs", &schedule, None);
        assert!(last.contains("no further occurrence"), "{last}");
        assert_eq!(parse_wakeup_message(&last), expected);
        // Something other than a frame after the id.
        assert_eq!(parse_wakeup_message("[scheduled wakeup #3x] y"), None);
    }

    #[test]
    fn schedules_take_five_cron_fields() {
        let schedule = WakeupSchedule::parse("  0 8  * *   1-5 ").unwrap();
        assert_eq!(schedule.cron, "0 8 * * 1-5");
        assert!(WakeupSchedule::parse("*/15 9-17 * * MON-FRI").is_ok());
        for invalid in [
            "",
            "* * * *",
            // Seconds are not part of standard cron.
            "0 0 8 * * 1-5",
            "61 * * * *",
            "0 25 * * *",
            "0 8 * * funday",
            "every weekday",
        ] {
            let err = WakeupSchedule::parse(invalid).unwrap_err().to_string();
            assert!(err.contains("cron expression"), "{invalid:?}: {err}");
        }
    }

    #[test]
    fn schedule_without_an_occurrence_is_rejected() {
        let err = WakeupSchedule::parse("0 8 30 2 *").unwrap_err().to_string();
        assert!(err.contains("never fires"), "{err}");
    }

    #[test]
    fn next_occurrence_is_strictly_later_in_the_given_time_zone() {
        use chrono::TimeZone;
        let tz = chrono::FixedOffset::east_opt(3600).unwrap();
        let at = |d, h, m| tz.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap();
        let weekdays = WakeupSchedule::parse("0 8 * * 1-5").unwrap();
        // Friday, Dec 25.
        assert_eq!(weekdays.next_after(&at(25, 7, 0)), Some(at(25, 8, 0)));
        // At an occurrence, the next one is the following weekday.
        assert_eq!(weekdays.next_after(&at(25, 8, 0)), Some(at(28, 8, 0)));
        assert_eq!(weekdays.next_after(&at(26, 12, 0)), Some(at(28, 8, 0)));
        // Day of month and day of week combine like in Vixie cron: either.
        let either = WakeupSchedule::parse("0 9 31 * 1").unwrap();
        assert_eq!(either.next_after(&at(29, 10, 0)), Some(at(31, 9, 0)));
        assert_eq!(either.next_after(&at(25, 10, 0)), Some(at(28, 9, 0)));
    }

    #[test]
    fn ids_count_per_session_and_continue_the_history() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let handle = WakeupHandle {
            tx,
            issued: Arc::default(),
            armed: Arc::default(),
            clock: system_clock(),
        };
        let arm = |session: &str, used| {
            handle.arm(session.into(), used, Duration::from_secs(1), "x".into())
        };
        assert_eq!(arm("s1", 0), 1);
        assert_eq!(arm("s1", 0), 2);
        assert_eq!(arm("s2", 0), 1);
        // A session whose history (from before a restart) used ids up to 7.
        assert_eq!(arm("s3", 7), 8);
        assert_eq!(arm("s3", 7), 9);
    }

    fn recording_scheduler() -> (WakeupHandle, Arc<RecordingSink>) {
        let (handle, sink, _) = recording_scheduler_with_clock();
        (handle, sink)
    }

    /// A wall clock that runs with tokio's (paused) time and can jump ahead
    /// on its own, as it does while the machine sleeps.
    #[derive(Clone)]
    struct TestClock {
        start_wall: chrono::DateTime<chrono::Utc>,
        start: tokio::time::Instant,
        slept: Arc<Mutex<chrono::TimeDelta>>,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                start_wall: chrono::Utc::now(),
                start: tokio::time::Instant::now(),
                slept: Arc::default(),
            }
        }

        fn now(&self) -> chrono::DateTime<chrono::Utc> {
            let elapsed = chrono::TimeDelta::from_std(self.start.elapsed()).unwrap();
            self.start_wall + elapsed + *self.slept.lock().unwrap()
        }

        /// The machine sleeps for `duration`: the wall clock moves on,
        /// timers do not.
        fn sleep_machine(&self, duration: Duration) {
            *self.slept.lock().unwrap() += chrono::TimeDelta::from_std(duration).unwrap();
        }

        fn wall_clock(&self) -> WallClock {
            let clock = self.clone();
            Arc::new(move || clock.now())
        }
    }

    fn recording_scheduler_with_clock() -> (WakeupHandle, Arc<RecordingSink>, TestClock) {
        let sink = Arc::new(RecordingSink::default());
        let clock = TestClock::new();
        let handle = spawn_scheduler_with_clock(sink.clone(), clock.wall_clock());
        (handle, sink, clock)
    }

    /// Advance tokio's time until the wall clock of `clock` reaches `time`,
    /// and a second beyond.
    async fn advance_past(clock: &TestClock, time: chrono::DateTime<chrono::Utc>) {
        let remaining = (time - clock.now()).to_std().unwrap_or_default();
        tokio::time::advance(remaining + Duration::from_secs(1)).await;
        settle().await;
    }

    fn every_five_minutes() -> WakeupSchedule {
        WakeupSchedule::parse("*/5 * * * *").unwrap()
    }

    /// Let the scheduler task process everything currently queued.
    async fn settle() {
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
    }

    #[tokio::test(start_paused = true)]
    async fn fires_after_delay_with_framed_message() {
        let (handle, sink) = recording_scheduler();
        handle.arm(
            "s1".into(),
            0,
            Duration::from_secs(300),
            "check build".into(),
        );
        settle().await;

        tokio::time::advance(Duration::from_secs(299)).await;
        settle().await;
        assert!(sink.fired.lock().unwrap().is_empty());

        tokio::time::advance(Duration::from_secs(2)).await;
        settle().await;
        let fired = sink.fired.lock().unwrap().clone();
        assert_eq!(
            fired,
            vec![("s1".to_string(), wakeup_message(1, "check build"))]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn armed_wakeups_are_reported_per_session() {
        let (handle, sink) = recording_scheduler();
        handle.arm("s1".into(), 0, Duration::from_secs(20), "later".into());
        handle.arm("s1".into(), 0, Duration::from_secs(10), "sooner".into());
        handle.arm("s2".into(), 0, Duration::from_secs(30), "other".into());
        settle().await;
        let ids = |session| -> Vec<u64> { handle.armed(session).iter().map(|w| w.id).collect() };
        // Soonest first.
        assert_eq!(ids("s1"), vec![2, 1]);
        assert_eq!(ids("s2"), vec![1]);

        tokio::time::advance(Duration::from_secs(11)).await;
        settle().await;
        assert_eq!(ids("s1"), vec![1]);
        handle.cancel("s1".into(), 1);
        settle().await;
        assert!(handle.armed("s1").is_empty());

        let reported = sink.armed.lock().unwrap().clone();
        assert_eq!(
            reported,
            vec![
                ("s1".to_string(), vec![1]),
                ("s1".to_string(), vec![2, 1]),
                ("s2".to_string(), vec![1]),
                ("s1".to_string(), vec![1]),
                ("s1".to_string(), vec![]),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_wakeup_does_not_fire() {
        let (handle, sink) = recording_scheduler();
        let id = handle.arm("s1".into(), 0, Duration::from_secs(60), "x".into());
        settle().await;
        handle.cancel("s1".into(), id);
        settle().await;

        tokio::time::advance(Duration::from_secs(120)).await;
        settle().await;
        assert!(sink.fired.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_hits_only_that_sessions_wakeup_of_the_id() {
        let (handle, sink) = recording_scheduler();
        let id = handle.arm("s1".into(), 0, Duration::from_secs(60), "a".into());
        let same_id = handle.arm("s2".into(), 0, Duration::from_secs(60), "b".into());
        assert_eq!(id, same_id);
        settle().await;
        handle.cancel("s1".into(), id);
        settle().await;

        tokio::time::advance(Duration::from_secs(61)).await;
        settle().await;
        let fired = sink.fired.lock().unwrap().clone();
        assert_eq!(fired, vec![("s2".to_string(), wakeup_message(1, "b"))]);
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_requires_matching_session() {
        let (handle, sink) = recording_scheduler();
        let id = handle.arm("s1".into(), 0, Duration::from_secs(60), "x".into());
        settle().await;
        handle.cancel("someone-else".into(), id);
        settle().await;

        tokio::time::advance(Duration::from_secs(61)).await;
        settle().await;
        assert_eq!(sink.fired.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_session_removes_all_of_that_session() {
        let (handle, sink) = recording_scheduler();
        handle.arm("s1".into(), 0, Duration::from_secs(10), "a".into());
        handle.arm("s1".into(), 0, Duration::from_secs(20), "b".into());
        handle.arm("s2".into(), 0, Duration::from_secs(30), "c".into());
        settle().await;
        handle.cancel_session("s1".into());
        settle().await;

        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;
        let fired = sink.fired.lock().unwrap().clone();
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].0, "s2");
    }

    #[tokio::test(start_paused = true)]
    async fn multiple_wakeups_fire_in_deadline_order() {
        let (handle, sink) = recording_scheduler();
        handle.arm("s1".into(), 0, Duration::from_secs(20), "second".into());
        handle.arm("s1".into(), 0, Duration::from_secs(10), "first".into());
        settle().await;

        tokio::time::advance(Duration::from_secs(15)).await;
        settle().await;
        assert_eq!(sink.fired.lock().unwrap().len(), 1);
        assert!(sink.fired.lock().unwrap()[0].1.contains("first"));

        tokio::time::advance(Duration::from_secs(10)).await;
        settle().await;
        assert_eq!(sink.fired.lock().unwrap().len(), 2);
        assert!(sink.fired.lock().unwrap()[1].1.contains("second"));
    }

    #[tokio::test(start_paused = true)]
    async fn rearming_while_sleeping_shortens_the_deadline() {
        let (handle, sink) = recording_scheduler();
        handle.arm("s1".into(), 0, Duration::from_secs(3600), "slow".into());
        settle().await;
        handle.arm("s1".into(), 0, Duration::from_secs(5), "fast".into());
        settle().await;

        tokio::time::advance(Duration::from_secs(6)).await;
        settle().await;
        let fired = sink.fired.lock().unwrap().clone();
        assert_eq!(fired.len(), 1);
        assert!(fired[0].1.contains("fast"));
    }

    #[tokio::test(start_paused = true)]
    async fn recurring_wakeup_stays_armed_under_its_id() {
        let (handle, sink, clock) = recording_scheduler_with_clock();
        let schedule = every_five_minutes();
        let (id, first) = handle
            .arm_recurring("s1".into(), 0, schedule.clone(), "check CI".into())
            .unwrap();
        assert_eq!(first, schedule.next_after_local(clock.now()).unwrap());
        settle().await;
        assert_eq!(handle.armed("s1")[0].schedule, Some(schedule.clone()));

        advance_past(&clock, first).await;
        let second = first + chrono::TimeDelta::minutes(5);
        assert_eq!(
            sink.fired.lock().unwrap().clone(),
            vec![(
                "s1".to_string(),
                recurring_wakeup_message(id, "check CI", &schedule, Some(second))
            )]
        );
        let armed = handle.armed("s1");
        assert_eq!(armed.len(), 1);
        assert_eq!((armed[0].id, armed[0].fires_at), (id, second));

        advance_past(&clock, second).await;
        let fired = sink.fired.lock().unwrap().clone();
        assert_eq!(fired.len(), 2);
        let third = second + chrono::TimeDelta::minutes(5);
        assert_eq!(
            fired[1].1,
            recurring_wakeup_message(id, "check CI", &schedule, Some(third))
        );
        assert_eq!(handle.armed("s1")[0].fires_at, third);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_recurring_wakeup_stops_all_occurrences() {
        let (handle, sink, clock) = recording_scheduler_with_clock();
        let (id, first) = handle
            .arm_recurring("s1".into(), 0, every_five_minutes(), "x".into())
            .unwrap();
        settle().await;
        advance_past(&clock, first).await;
        assert_eq!(sink.fired.lock().unwrap().len(), 1);

        handle.cancel("s1".into(), id);
        settle().await;
        assert!(handle.armed("s1").is_empty());
        tokio::time::advance(Duration::from_secs(3600)).await;
        settle().await;
        assert_eq!(sink.fired.lock().unwrap().len(), 1);
        assert_eq!(
            sink.armed.lock().unwrap().last().unwrap().1,
            Vec::<u64>::new()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn missed_occurrences_fire_once() {
        let (handle, sink, clock) = recording_scheduler_with_clock();
        let schedule = every_five_minutes();
        let (id, first) = handle
            .arm_recurring("s1".into(), 0, schedule.clone(), "x".into())
            .unwrap();
        settle().await;

        // The scheduler only gets to run an hour later: twelve occurrences
        // are due, one firing covers them.
        let late = first + chrono::TimeDelta::hours(1);
        advance_past(&clock, late).await;
        let next = schedule.next_after_local(clock.now()).unwrap();
        assert!(next > late);
        assert_eq!(
            sink.fired.lock().unwrap().clone(),
            vec![(
                "s1".to_string(),
                recurring_wakeup_message(id, "x", &schedule, Some(next))
            )]
        );
        assert_eq!(handle.armed("s1")[0].fires_at, next);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wakeup_due_while_the_machine_slept_fires_soon_after_it_wakes() {
        let (handle, sink, clock) = recording_scheduler_with_clock();
        handle.arm("s1".into(), 0, Duration::from_secs(3600), "check".into());
        handle.arm("s1".into(), 0, Duration::from_secs(1800), "sooner".into());
        handle.arm(
            "s1".into(),
            0,
            Duration::from_secs(4 * 3600),
            "later".into(),
        );
        settle().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;

        // Two hours of sleep pass on the wall clock, not on the timers.
        clock.sleep_machine(Duration::from_secs(2 * 3600));
        settle().await;
        tokio::time::advance(WALL_CLOCK_CHECK).await;
        settle().await;

        // Both due ones fire, soonest first; the other one still waits.
        assert_eq!(
            sink.fired.lock().unwrap().clone(),
            vec![
                ("s1".to_string(), wakeup_message(2, "sooner")),
                ("s1".to_string(), wakeup_message(1, "check")),
            ]
        );
        let armed: Vec<u64> = handle.armed("s1").iter().map(|w| w.id).collect();
        assert_eq!(armed, vec![3]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_wakeup_due_during_sleep_fires_soon_after_waking() {
        // Due in 20 minutes; the machine sleeps for an hour after one.
        let (handle, sink, clock) = recording_scheduler_with_clock();
        handle.arm("s1".into(), 0, Duration::from_secs(20 * 60), "x".into());
        settle().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;
        clock.sleep_machine(Duration::from_secs(3600));
        assert!(sink.fired.lock().unwrap().is_empty());

        tokio::time::advance(WALL_CLOCK_CHECK).await;
        settle().await;
        assert_eq!(
            sink.fired.lock().unwrap().clone(),
            vec![("s1".to_string(), wakeup_message(1, "x"))]
        );
        assert!(handle.armed("s1").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_sleep_of_the_machine_moves_the_deadline_closer() {
        let (handle, sink, clock) = recording_scheduler_with_clock();
        handle.arm("s1".into(), 0, Duration::from_secs(600), "x".into());
        settle().await;

        // Ten minutes left; the machine sleeps nine of them.
        clock.sleep_machine(Duration::from_secs(540));
        tokio::time::advance(Duration::from_secs(59)).await;
        settle().await;
        assert!(sink.fired.lock().unwrap().is_empty());
        tokio::time::advance(Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(sink.fired.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn occurrences_missed_during_sleep_fire_once() {
        let (handle, sink, clock) = recording_scheduler_with_clock();
        let schedule = every_five_minutes();
        let (id, first) = handle
            .arm_recurring("s1".into(), 0, schedule.clone(), "x".into())
            .unwrap();
        settle().await;

        // The machine sleeps for two hours, over two dozen occurrences.
        clock.sleep_machine(Duration::from_secs(2 * 3600));
        tokio::time::advance(WALL_CLOCK_CHECK).await;
        settle().await;
        let next = schedule.next_after_local(clock.now()).unwrap();
        assert!(
            next >= first + chrono::TimeDelta::hours(2),
            "{next} after {first}"
        );
        assert!(next > clock.now());
        assert_eq!(
            sink.fired.lock().unwrap().clone(),
            vec![(
                "s1".to_string(),
                recurring_wakeup_message(id, "x", &schedule, Some(next))
            )]
        );
        // Armed again for the next occurrence ahead, under the same id.
        let armed = handle.armed("s1");
        assert_eq!((armed.len(), armed[0].id, armed[0].fires_at), (1, id, next));

        advance_past(&clock, next).await;
        assert_eq!(sink.fired.lock().unwrap().len(), 2);
    }
}
