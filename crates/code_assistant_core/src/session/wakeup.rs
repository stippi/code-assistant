//! Session-scoped wakeups: the agent arms a timed continuation of its own
//! session ("check the build in 20 minutes"); when the deadline passes, a
//! framed message is injected and a turn is started — the session stays
//! idle-but-alive in between, exactly like between user messages.
//!
//! The scheduler lives in memory; armed wakeups are recorded for the next
//! start of the app (see [`crate::session::restore`]), which arms them again
//! — one whose time passed while the app was closed fires right away.
//!
//! Deadlines are kept on the wall clock: the monotonic clock timers run on
//! stops while the machine sleeps (macOS), so a timer alone would fire a
//! wakeup that came due during sleep only as long after waking as the
//! machine slept. The scheduler looks at the wall clock at least every
//! [`WALL_CLOCK_CHECK`] instead, and fires what is due. Durable
//! cross-session scheduling is an application concern (see
//! `docs/session-wakeups.md`). The `schedule_wakeup` result records which
//! process armed the wakeup and, once it fired, when — so a frontend can
//! tell an armed wakeup from one lost with a restart that did not restore it.
//!
//! Wakeup ids are numbered per session (1, 2, 3, … across restarts, seeded
//! from the session's history), so the model sees short ids; internally a
//! wakeup is identified by session and id.

use crate::session::SessionService;
use crate::session::restore::SessionRestore;
use crate::session::sleep_inhibitor::SleepInhibitor;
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
            let (id, prompt) = numbered.split_once(']')?;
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
    pub fires_at: chrono::DateTime<chrono::Utc>,
    pub prompt: String,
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
}

impl ArmedWakeup {
    fn info(&self) -> ArmedWakeupInfo {
        ArmedWakeupInfo {
            id: self.id,
            fires_at: self.fires_at,
            prompt: self.prompt.clone(),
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
        let id = {
            let mut issued = self.issued.lock().unwrap();
            let last = issued.entry(session_id.clone()).or_default();
            *last = (*last).max(used) + 1;
            *last
        };
        let delay = chrono::TimeDelta::from_std(delay).unwrap_or(chrono::TimeDelta::MAX);
        let _ = self.tx.send(Command::Arm(ArmedWakeup {
            session_id,
            id,
            fires_at: (self.clock)()
                .checked_add_signed(delay)
                .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
            prompt,
        }));
        id
    }

    /// Arm wakeup `id` of `session_id` again after the app restarted, to
    /// fire at `fires_at` — right away when that has passed.
    pub fn rearm(
        &self,
        session_id: String,
        id: u64,
        fires_at: chrono::DateTime<chrono::Utc>,
        prompt: String,
    ) {
        {
            let mut issued = self.issued.lock().unwrap();
            let last = issued.entry(session_id.clone()).or_default();
            *last = (*last).max(id);
        }
        let _ = self.tx.send(Command::Arm(ArmedWakeup {
            session_id,
            id,
            fires_at,
            prompt,
        }));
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

    /// The wakeups still to fire, per session (soonest first).
    pub fn all_armed(&self) -> Vec<(String, Vec<ArmedWakeupInfo>)> {
        self.armed
            .lock()
            .unwrap()
            .iter()
            .map(|(session_id, wakeups)| (session_id.clone(), wakeups.clone()))
            .collect()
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

    pub fn cancel(&self, id: u64) {
        self.handle.cancel(self.session_id.clone(), id);
    }
}

/// Spawn the scheduler task. One per process; the handle is cheap to clone.
///
/// An armed wakeup holds the sleep inhibitor (when provided): a machine that
/// sleeps through the deadline would silently swallow the wakeup.
pub fn spawn_wakeup_scheduler(
    sink: impl WakeupSink,
    sleep_inhibitor: Option<Arc<SleepInhibitor>>,
) -> WakeupHandle {
    spawn_restoring_wakeup_scheduler(sink, sleep_inhibitor, None)
}

/// [`spawn_wakeup_scheduler`] recording the armed wakeups in `restore`, so
/// the next start of the app can arm them again.
pub fn spawn_restoring_wakeup_scheduler(
    sink: impl WakeupSink,
    sleep_inhibitor: Option<Arc<SleepInhibitor>>,
    restore: Option<Arc<SessionRestore>>,
) -> WakeupHandle {
    spawn_scheduler_with_clock(sink, sleep_inhibitor, restore, system_clock())
}

/// [`spawn_restoring_wakeup_scheduler`] on the wall clock `clock`.
pub(crate) fn spawn_scheduler_with_clock(
    sink: impl WakeupSink,
    sleep_inhibitor: Option<Arc<SleepInhibitor>>,
    restore: Option<Arc<SessionRestore>>,
    clock: WallClock,
) -> WakeupHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let armed = ArmedBySession::default();
    let scheduler = Scheduler {
        sink,
        shared: armed.clone(),
        restore,
        clock: clock.clone(),
    };
    tokio::spawn(run_scheduler(rx, scheduler, sleep_inhibitor));
    WakeupHandle {
        tx,
        issued: Arc::default(),
        armed,
        clock,
    }
}

/// Where the scheduler task reports what is armed.
struct Scheduler<S> {
    sink: S,
    shared: ArmedBySession,
    restore: Option<Arc<SessionRestore>>,
    clock: WallClock,
}

impl<S: WakeupSink> Scheduler<S> {
    /// Bring the shared view and the restore record of `session_id`'s
    /// wakeups in line with `armed` and tell the sink.
    fn publish_session(&self, session_id: &str, armed: &BTreeMap<u64, ArmedWakeup>) {
        let mut wakeups: Vec<ArmedWakeupInfo> = armed
            .values()
            .filter(|w| w.session_id == session_id)
            .map(ArmedWakeup::info)
            .collect();
        wakeups.sort_by_key(|w| w.fires_at);
        {
            let mut shared = self.shared.lock().unwrap();
            if wakeups.is_empty() {
                shared.remove(session_id);
            } else {
                shared.insert(session_id.to_string(), wakeups.clone());
            }
        }
        if let Some(restore) = &self.restore {
            restore.set_wakeups(session_id, &wakeups);
        }
        self.sink.armed_changed(session_id, wakeups);
    }
}

async fn run_scheduler(
    mut rx: mpsc::UnboundedReceiver<Command>,
    scheduler: Scheduler<impl WakeupSink>,
    sleep_inhibitor: Option<Arc<SleepInhibitor>>,
) {
    // Keyed by arm order, which breaks fire-time ties deterministically.
    let mut armed: BTreeMap<u64, ArmedWakeup> = BTreeMap::new();
    let next_key = AtomicU64::new(0);
    let inhibitor = InhibitorGuard::new(sleep_inhibitor);

    loop {
        // Until the soonest deadline, but no longer than the wall clock may
        // have jumped ahead unnoticed (a sleep of the machine).
        let next_check = armed.values().map(|w| w.fires_at).min().map(|fires_at| {
            (fires_at - (scheduler.clock)())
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
                        // Armed again (after a restart): replaces the old one.
                        armed.retain(|_, w| !(w.session_id == wakeup.session_id && w.id == wakeup.id));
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
                scheduler.publish_session(&session_id, &armed);
            }
            _ = sleep_or_never(next_check) => {
                let now = (scheduler.clock)();
                // Soonest first: after a sleep of the machine several may be due.
                let mut due: Vec<(chrono::DateTime<chrono::Utc>, u64)> = armed
                    .iter()
                    .filter(|(_, w)| w.fires_at <= now)
                    .map(|(key, w)| (w.fires_at, *key))
                    .collect();
                due.sort();
                let due: Vec<u64> = due.into_iter().map(|(_, key)| key).collect();
                for key in due {
                    let wakeup = armed.remove(&key).expect("due key was just collected");
                    debug!("Wakeup {} fires for session {}", wakeup.id, wakeup.session_id);
                    scheduler.publish_session(&wakeup.session_id, &armed);
                    scheduler.sink.fire(
                        &wakeup.session_id,
                        wakeup.id,
                        &wakeup_message(wakeup.id, &wakeup.prompt),
                    )
                    .await;
                }
            }
        }

        inhibitor.set_armed(!armed.is_empty());
    }
}

async fn sleep_or_never(duration: Option<Duration>) {
    match duration {
        Some(duration) => tokio::time::sleep(duration).await,
        None => std::future::pending().await,
    }
}

/// Holds the sleep inhibitor exactly while at least one wakeup is armed.
struct InhibitorGuard {
    inhibitor: Option<Arc<SleepInhibitor>>,
    held: std::cell::Cell<bool>,
}

impl InhibitorGuard {
    fn new(inhibitor: Option<Arc<SleepInhibitor>>) -> Self {
        Self {
            inhibitor,
            held: std::cell::Cell::new(false),
        }
    }

    fn set_armed(&self, armed: bool) {
        let Some(inhibitor) = &self.inhibitor else {
            return;
        };
        if armed && !self.held.get() {
            inhibitor.wakeup_armed();
            self.held.set(true);
        } else if !armed && self.held.get() {
            inhibitor.wakeup_disarmed();
            self.held.set(false);
        }
    }
}

impl Drop for InhibitorGuard {
    fn drop(&mut self) {
        self.set_armed(false);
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

    fn recording_scheduler() -> (WakeupHandle, Arc<RecordingSink>) {
        let (handle, sink, _) = recording_scheduler_with_clock(None);
        (handle, sink)
    }

    fn recording_scheduler_with_clock(
        restore: Option<Arc<SessionRestore>>,
    ) -> (WakeupHandle, Arc<RecordingSink>, TestClock) {
        let sink = Arc::new(RecordingSink::default());
        let clock = TestClock::new();
        let handle = spawn_scheduler_with_clock(sink.clone(), None, restore, clock.wall_clock());
        (handle, sink, clock)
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
    async fn rearmed_wakeups_keep_their_ids_and_overdue_ones_fire_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let restore = SessionRestore::open(tmp.path().to_path_buf());
        let (handle, sink, clock) = recording_scheduler_with_clock(Some(restore.clone()));
        let now = clock.now();
        handle.rearm(
            "s1".into(),
            4,
            now + chrono::TimeDelta::seconds(600),
            "later".into(),
        );
        handle.rearm(
            "s1".into(),
            2,
            now - chrono::TimeDelta::seconds(60),
            "overdue".into(),
        );
        settle().await;
        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;

        assert_eq!(
            sink.fired.lock().unwrap().clone(),
            vec![("s1".to_string(), wakeup_message(2, "overdue"))]
        );
        let recorded: Vec<u64> = restore.record("s1").wakeups.iter().map(|w| w.id).collect();
        assert_eq!(recorded, vec![4]);
        // New wakeups of the session number above the restored ones.
        assert_eq!(
            handle.arm("s1".into(), 0, Duration::from_secs(5), "new".into()),
            5
        );
        settle().await;
        assert_eq!(restore.record("s1").wakeups.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wakeup_due_while_the_machine_slept_fires_soon_after_it_wakes() {
        let (handle, sink, clock) = recording_scheduler_with_clock(None);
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
    async fn a_short_sleep_of_the_machine_moves_the_deadline_closer() {
        let (handle, sink, clock) = recording_scheduler_with_clock(None);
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
}
