//! Sessions survive a restart of the app: what runs in the background of a
//! session — armed wakeups, running monitors, background jobs and
//! sub-agents, and the turn itself — is recorded while it runs, so the next
//! start of the app can pick it up again.
//!
//! Each process keeps its record in a file of its own,
//! `restore/<process>.json` next to `sessions/`, and holds a lock on
//! `restore/<process>.lock` for as long as it lives. The record is rewritten
//! whenever something starts or ends; nothing is written when the app quits,
//! so a crash and an ordinary quit leave the same record behind. On the next
//! start, the files whose lock is free belong to processes that are gone:
//! they are claimed ([`SessionRestore::claim_stale`]), and
//! [`crate::session::SessionService::restore_after_restart`] restores what
//! they list. See `docs/session-restore.md`.

use crate::session::wakeup::ArmedWakeupInfo;
use crate::utils::file_utils::{self, AgentLockGuard};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::{debug, info, warn};

/// The folder next to `sessions/` holding the records.
pub const RESTORE_DIR_NAME: &str = "restore";

/// What runs in the background of one session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionRecord {
    /// Set while a turn answering the user runs: since when.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub wakeups: Vec<RecordedWakeup>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub monitors: Vec<RecordedMonitor>,
    /// Background `execute_command` jobs (they cannot be restored).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<RecordedJob>,
    /// Background sub-agents.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sub_agents: Vec<RecordedSubAgent>,
}

impl SessionRecord {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Take out the wakeups to arm again, soonest first (those due already
    /// fire right away), each once.
    pub fn take_wakeups(&mut self) -> Vec<RecordedWakeup> {
        let mut wakeups = std::mem::take(&mut self.wakeups);
        wakeups.sort_by_key(|w| (w.fires_at, w.id));
        let mut seen = std::collections::HashSet::new();
        wakeups.retain(|w| seen.insert(w.id));
        wakeups
    }

    /// Take in what another record of the same session lists.
    fn merge(&mut self, other: SessionRecord) {
        self.turn_started_at = match (self.turn_started_at, other.turn_started_at) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.wakeups.extend(other.wakeups);
        self.monitors.extend(other.monitors);
        self.jobs.extend(other.jobs);
        self.sub_agents.extend(other.sub_agents);
    }
}

/// An armed wakeup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedWakeup {
    pub id: u64,
    pub fires_at: DateTime<Utc>,
    pub prompt: String,
}

impl From<&ArmedWakeupInfo> for RecordedWakeup {
    fn from(wakeup: &ArmedWakeupInfo) -> Self {
        Self {
            id: wakeup.id,
            fires_at: wakeup.fires_at,
            prompt: wakeup.prompt.clone(),
        }
    }
}

/// A running monitor and what it takes to start its command again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedMonitor {
    pub id: u64,
    pub description: String,
    pub command_line: String,
    /// When its timeout stops it.
    pub ends_at: DateTime<Utc>,
    pub launch: MonitorLaunch,
}

/// Where and how a monitor's command runs.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MonitorLaunch {
    /// The resolved working directory.
    pub working_dir: PathBuf,
    /// Where the sandbox lets it write.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writable_roots: Vec<PathBuf>,
    /// The user let it run outside the sandbox.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outside_sandbox: bool,
}

/// A background `execute_command` job (its `write_stdin` session id).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedJob {
    pub id: u32,
    pub command_line: String,
}

/// A background sub-agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedSubAgent {
    pub id: u64,
    /// The `spawn_agent` call that started it.
    pub tool_id: String,
    /// The first line of its instructions.
    #[serde(default)]
    pub title: String,
}

/// The file a process keeps its record in.
#[derive(Debug, Default, Serialize, Deserialize)]
struct RecordFile {
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    sessions: BTreeMap<String, SessionRecord>,
}

/// The record of this process, written through to its file.
pub struct SessionRestore {
    dir: PathBuf,
    /// This process' file.
    path: PathBuf,
    sessions: Mutex<BTreeMap<String, SessionRecord>>,
    /// Held while the process lives: a free lock marks a file left behind.
    _lock: Option<AgentLockGuard>,
}

impl SessionRestore {
    /// The record of this process in `dir` (`restore/` next to `sessions/`,
    /// see [`crate::persistence::FileSessionPersistence::restore_dir`]).
    pub fn open(dir: PathBuf) -> Arc<Self> {
        Self::open_as(dir, crate::session::wakeup::process_instance())
    }

    /// The record of the process called `name` in `dir`.
    fn open_as(dir: PathBuf, name: &str) -> Arc<Self> {
        let lock = match file_utils::try_acquire_agent_lock(&dir.join(format!("{name}.lock"))) {
            Ok(lock) => lock,
            Err(e) => {
                warn!("Failed to lock the session restore record: {e:#}");
                None
            }
        };
        Arc::new(Self {
            path: dir.join(format!("{name}.json")),
            dir,
            sessions: Mutex::default(),
            _lock: lock,
        })
    }

    /// Take over the records of processes that are gone, merged per session.
    /// Their files are deleted: what is restored is recorded again by this
    /// process. Files of processes still running stay untouched.
    pub fn claim_stale(&self) -> BTreeMap<String, SessionRecord> {
        let mut claimed: BTreeMap<String, SessionRecord> = BTreeMap::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return claimed;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path == self.path || path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some(record) = claim_file(&path) else {
                continue;
            };
            for (session_id, record) in record.sessions {
                claimed.entry(session_id).or_default().merge(record);
            }
        }
        claimed.retain(|_, record| !record.is_empty());
        if !claimed.is_empty() {
            info!(
                "Claimed the restore records of {} session(s) from an earlier run",
                claimed.len()
            );
        }
        claimed
    }

    /// The record of `session_id`, as this process keeps it.
    pub fn record(&self, session_id: &str) -> SessionRecord {
        self.sessions
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    /// A turn answering the user started in `session_id`.
    pub fn turn_started(&self, session_id: &str) {
        self.update(session_id, |record| {
            record.turn_started_at = Some(Utc::now());
        });
    }

    /// The turn of `session_id` ended — answered, failed or stopped.
    pub fn turn_ended(&self, session_id: &str) {
        self.update(session_id, |record| record.turn_started_at = None);
    }

    /// The wakeups still to fire in `session_id`.
    pub fn set_wakeups(&self, session_id: &str, wakeups: &[ArmedWakeupInfo]) {
        let wakeups: Vec<RecordedWakeup> = wakeups.iter().map(RecordedWakeup::from).collect();
        self.update(session_id, |record| record.wakeups = wakeups);
    }

    /// The monitors running in `session_id`.
    pub fn set_monitors(&self, session_id: &str, monitors: Vec<RecordedMonitor>) {
        self.update(session_id, |record| record.monitors = monitors);
    }

    pub fn job_started(&self, session_id: &str, id: u32, command_line: &str) {
        self.update(session_id, |record| {
            record.jobs.retain(|job| job.id != id);
            record.jobs.push(RecordedJob {
                id,
                command_line: command_line.to_string(),
            });
        });
    }

    pub fn job_ended(&self, session_id: &str, id: u32) {
        self.update(session_id, |record| record.jobs.retain(|job| job.id != id));
    }

    pub fn sub_agent_started(&self, session_id: &str, agent: RecordedSubAgent) {
        self.update(session_id, |record| {
            record.sub_agents.retain(|a| a.tool_id != agent.tool_id);
            record.sub_agents.push(agent);
        });
    }

    /// The background sub-agent started by `tool_id` ended and its result
    /// was handed to the session.
    pub fn sub_agent_ended(&self, session_id: &str, tool_id: &str) {
        self.update(session_id, |record| {
            record.sub_agents.retain(|a| a.tool_id != tool_id);
        });
    }

    /// `session_id` was deleted.
    pub fn forget(&self, session_id: &str) {
        self.update(session_id, |record| *record = SessionRecord::default());
    }

    /// Change the record of `session_id` and write the file if that changed
    /// anything.
    fn update(&self, session_id: &str, change: impl FnOnce(&mut SessionRecord)) {
        let mut sessions = self.sessions.lock().unwrap();
        let before = sessions.get(session_id).cloned().unwrap_or_default();
        let mut record = before.clone();
        change(&mut record);
        if record == before {
            return;
        }
        if record.is_empty() {
            sessions.remove(session_id);
        } else {
            sessions.insert(session_id.to_string(), record);
        }
        // Written under the lock, so the file never goes back to an older
        // state. The record is small.
        let result = if sessions.is_empty() {
            match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            }
        } else {
            file_utils::atomic_write_json(
                &self.path,
                &RecordFile {
                    pid: std::process::id(),
                    sessions: sessions.clone(),
                },
            )
        };
        if let Err(e) = result {
            warn!("Failed to write the session restore record: {e:#}");
        }
    }
}

/// Restore what earlier runs of the app left in the background of their
/// sessions, unless the user turned that off
/// ([`LifecycleConfig::resume_after_restart`](crate::session::lifecycle::LifecycleConfig)).
/// Their records are claimed either way, so they are not restored later.
/// Call once at startup, after the service's worker runs; the restore goes
/// on in the background.
pub fn spawn_restore(service: crate::session::SessionService, restore: &SessionRestore) {
    let records = restore.claim_stale();
    if records.is_empty() {
        return;
    }
    if !crate::session::lifecycle::LifecycleConfig::load().resume_after_restart {
        info!("Not continuing sessions after the restart: turned off in the settings");
        return;
    }
    tokio::spawn(async move { service.restore_after_restart(records).await });
}

/// Read and delete the record `path` of a process that is gone; `None` while
/// its process still holds the lock, or when the file cannot be read.
fn claim_file(path: &Path) -> Option<RecordFile> {
    let lock_path = path.with_extension("lock");
    // Taking the lock also keeps a second process starting right now from
    // claiming the same file. Dropping the guard deletes the lock file.
    let _guard = match file_utils::try_acquire_agent_lock(&lock_path) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            debug!("{} belongs to a running process", path.display());
            return None;
        }
        Err(e) => {
            warn!("Failed to lock {}: {e:#}", lock_path.display());
            return None;
        }
    };
    let content = std::fs::read_to_string(path).ok()?;
    if let Err(e) = std::fs::remove_file(path) {
        warn!("Failed to remove {}: {e}", path.display());
        return None;
    }
    match serde_json::from_str(&content) {
        Ok(record) => Some(record),
        Err(e) => {
            warn!(
                "Ignoring the unreadable restore record {}: {e}",
                path.display()
            );
            None
        }
    }
}

/// What to do with a session's record after a restart, apart from its
/// wakeups ([`SessionRecord::take_wakeups`]), which are armed again first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RestorePlan {
    /// The turn was interrupted: continue it.
    pub resume_turn: bool,
    /// Monitors to start again, with the time left until their timeout.
    pub restart_monitors: Vec<(RecordedMonitor, std::time::Duration)>,
    /// Monitors whose timeout passed while the app was closed.
    pub expired_monitors: Vec<RecordedMonitor>,
    /// Background jobs the restart killed.
    pub killed_jobs: Vec<RecordedJob>,
    /// Background sub-agents the restart stopped.
    pub interrupted_sub_agents: Vec<RecordedSubAgent>,
}

impl RestorePlan {
    /// Decide what to do with `record` at `now`. A session another process
    /// is running right now does not get its turn resumed here.
    pub fn new(record: SessionRecord, now: DateTime<Utc>, running_elsewhere: bool) -> Self {
        let mut plan = Self {
            resume_turn: record.turn_started_at.is_some() && !running_elsewhere,
            ..Self::default()
        };
        let mut seen = std::collections::HashSet::new();
        for monitor in record.monitors {
            if !seen.insert(monitor.id) {
                continue;
            }
            match (monitor.ends_at - now).to_std() {
                Ok(left) if !left.is_zero() => plan.restart_monitors.push((monitor, left)),
                _ => plan.expired_monitors.push(monitor),
            }
        }
        plan.killed_jobs = record.jobs;
        plan.killed_jobs.dedup_by_key(|job| job.id);
        plan.interrupted_sub_agents = record.sub_agents;
        plan.interrupted_sub_agents
            .dedup_by(|a, b| a.tool_id == b.tool_id);
        plan
    }

    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Start of the frame of the note an interrupted turn continues with.
pub(crate) const APP_RESTART_FRAME: &str = "[app restarted]";

/// The note a turn the restart interrupted continues with.
pub fn turn_interrupted_message() -> String {
    format!(
        "{APP_RESTART_FRAME} Your turn was interrupted\n\
         The app restarted while you were working. A tool call that was running may have been \
         cut off: its result may be missing or say that it did not run, and it may have had \
         partial effects. Check the state of what it was doing, then continue where you left off."
    )
}

/// What a background sub-agent the restart stopped reports to its session.
pub fn sub_agent_interrupted_error(transcript: Option<&str>) -> String {
    let mut error = "The app restarted while this sub-agent was running, so it was stopped. \
         Partial work may have occurred: if it worked in your working tree, check its changes; \
         if it had a worktree of its own, what it changed is kept on its branch."
        .to_string();
    if let Some(transcript) = transcript {
        error.push_str(&format!(
            " Its conversation so far is in the session `{transcript}`."
        ));
    }
    error.push_str(" Start it again with spawn_agent if its work is still needed.");
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn wakeup(id: u64, fires_in: i64, now: DateTime<Utc>) -> ArmedWakeupInfo {
        ArmedWakeupInfo {
            id,
            fires_at: now + chrono::TimeDelta::seconds(fires_in),
            prompt: format!("wakeup {id}"),
        }
    }

    fn monitor(id: u64, ends_at: DateTime<Utc>) -> RecordedMonitor {
        RecordedMonitor {
            id,
            description: format!("monitor {id}"),
            command_line: "tail -f log".into(),
            ends_at,
            launch: MonitorLaunch {
                working_dir: PathBuf::from("/project"),
                writable_roots: vec![PathBuf::from("/project")],
                outside_sandbox: false,
            },
        }
    }

    fn stored(dir: &Path) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        files.retain(|path| path.extension().is_some_and(|ext| ext == "json"));
        files.sort();
        files
    }

    /// Pretend the file `restore` writes was left behind by a process that
    /// is gone: move it to another name, without a held lock.
    fn leave_behind(restore: &SessionRestore, name: &str) {
        std::fs::rename(&restore.path, restore.dir.join(format!("{name}.json"))).unwrap();
    }

    #[test]
    fn the_record_follows_what_runs_and_goes_when_nothing_does() {
        let tmp = tempfile::tempdir().unwrap();
        let restore = SessionRestore::open(tmp.path().to_path_buf());
        let now = Utc::now();

        restore.turn_started("s1");
        restore.set_wakeups("s1", &[wakeup(3, 60, now)]);
        restore.job_started("s2", 77, "cargo build");
        restore.sub_agent_started(
            "s2",
            RecordedSubAgent {
                id: 1,
                tool_id: "tool-1".into(),
                title: "Explore".into(),
            },
        );
        assert_eq!(stored(tmp.path()).len(), 1);
        let s1 = restore.record("s1");
        assert!(s1.turn_started_at.is_some());
        assert_eq!(s1.wakeups[0].id, 3);

        restore.turn_ended("s1");
        restore.set_wakeups("s1", &[]);
        restore.job_ended("s2", 77);
        assert!(restore.record("s1").is_empty());
        assert_eq!(restore.record("s2").sub_agents.len(), 1);
        restore.sub_agent_ended("s2", "tool-1");
        assert!(restore.record("s2").is_empty());
        // Nothing left to restore: no file.
        assert!(stored(tmp.path()).is_empty());
    }

    #[test]
    fn records_left_behind_are_claimed_once_and_merged_per_session() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        {
            let earlier = SessionRestore::open_as(tmp.path().to_path_buf(), "earlier-1");
            earlier.turn_started("s1");
            earlier.set_wakeups("s1", &[wakeup(1, 60, now)]);
            leave_behind(&earlier, "gone-1");
        }
        {
            let earlier = SessionRestore::open_as(tmp.path().to_path_buf(), "earlier-2");
            earlier.set_wakeups("s1", &[wakeup(2, 120, now)]);
            earlier.job_started("s2", 5, "make");
            leave_behind(&earlier, "gone-2");
        }

        let restore = SessionRestore::open(tmp.path().to_path_buf());
        let claimed = restore.claim_stale();
        assert_eq!(claimed.len(), 2);
        let s1 = &claimed["s1"];
        assert!(s1.turn_started_at.is_some());
        let mut ids: Vec<u64> = s1.wakeups.iter().map(|w| w.id).collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(claimed["s2"].jobs[0].command_line, "make");

        // Claimed files are gone; a second claim finds nothing.
        assert!(stored(tmp.path()).is_empty());
        assert!(restore.claim_stale().is_empty());
    }

    #[test]
    fn a_running_process_keeps_its_record() {
        let tmp = tempfile::tempdir().unwrap();
        let other = SessionRestore::open_as(tmp.path().to_path_buf(), "other");
        other.turn_started("s1");
        leave_behind(&other, "other-process");
        let path = tmp.path().join("other-process.json");
        // The other process is still running: it holds its lock.
        let lock = file_utils::try_acquire_agent_lock(&path.with_extension("lock"))
            .unwrap()
            .unwrap();

        let restore = SessionRestore::open(tmp.path().to_path_buf());
        assert!(restore.claim_stale().is_empty());
        assert!(path.exists());
        drop(lock);
        assert_eq!(restore.claim_stale().len(), 1);
    }

    #[test]
    fn an_unreadable_record_is_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("broken.json"), "{ not json").unwrap();
        let restore = SessionRestore::open(tmp.path().to_path_buf());
        assert!(restore.claim_stale().is_empty());
        assert!(stored(tmp.path()).is_empty());
    }

    #[test]
    fn deleting_a_session_forgets_its_record() {
        let tmp = tempfile::tempdir().unwrap();
        let restore = SessionRestore::open(tmp.path().to_path_buf());
        restore.turn_started("s1");
        restore.forget("s1");
        assert!(restore.record("s1").is_empty());
        assert!(stored(tmp.path()).is_empty());
    }

    #[test]
    fn the_plan_resumes_turns_unless_another_process_runs_them() {
        let now = Utc::now();
        let record = SessionRecord {
            turn_started_at: Some(now),
            ..SessionRecord::default()
        };
        assert!(RestorePlan::new(record.clone(), now, false).resume_turn);
        assert!(!RestorePlan::new(record, now, true).resume_turn);
        // A session whose turn had ended is left alone.
        let idle = RestorePlan::new(SessionRecord::default(), now, false);
        assert!(idle.is_empty());
    }

    #[test]
    fn the_plan_restarts_monitors_with_their_time_left() {
        let now = Utc::now();
        let record = SessionRecord {
            monitors: vec![
                monitor(1, now + chrono::TimeDelta::seconds(600)),
                monitor(2, now - chrono::TimeDelta::seconds(5)),
                // Listed twice (merged records): restarted once.
                monitor(1, now + chrono::TimeDelta::seconds(600)),
            ],
            ..SessionRecord::default()
        };
        let plan = RestorePlan::new(record, now, false);
        assert_eq!(plan.restart_monitors.len(), 1);
        assert_eq!(plan.restart_monitors[0].0.id, 1);
        assert_eq!(plan.restart_monitors[0].1, Duration::from_secs(600));
        assert_eq!(plan.expired_monitors.len(), 1);
        assert_eq!(plan.expired_monitors[0].id, 2);
        assert!(!plan.resume_turn);
    }

    #[test]
    fn wakeups_are_armed_soonest_first_including_overdue_ones() {
        let now = Utc::now();
        let mut record = SessionRecord {
            wakeups: vec![
                RecordedWakeup::from(&wakeup(2, 300, now)),
                RecordedWakeup::from(&wakeup(1, -60, now)),
                // The same wakeup in the records of two earlier processes.
                RecordedWakeup::from(&wakeup(2, 300, now)),
            ],
            jobs: vec![RecordedJob {
                id: 9,
                command_line: "npm run dev".into(),
            }],
            sub_agents: vec![RecordedSubAgent {
                id: 4,
                tool_id: "tool-4".into(),
                title: "Review".into(),
            }],
            ..SessionRecord::default()
        };
        let ids: Vec<u64> = record.take_wakeups().iter().map(|w| w.id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert!(record.wakeups.is_empty());
        let plan = RestorePlan::new(record, now, false);
        assert_eq!(plan.killed_jobs.len(), 1);
        assert_eq!(plan.interrupted_sub_agents.len(), 1);
    }

    #[test]
    fn the_turn_note_parses_as_a_notification() {
        let note = turn_interrupted_message();
        let parsed = crate::session::monitor::parse_notification_message(&note).unwrap();
        assert_eq!(
            parsed.kind,
            crate::session::monitor::NotificationKind::AppRestarted
        );
        assert_eq!(parsed.title, "Your turn was interrupted");
    }
}
