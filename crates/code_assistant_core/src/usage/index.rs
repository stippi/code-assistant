//! The aggregate index (`sessions/usage-index.json`): per session, its
//! usage summed per quarter hour, model and source, with the size and
//! modification time of the usage file it was read from. A query reads
//! only the usage files whose stamp changed; an index that is missing or
//! does not parse is rebuilt from the usage files.
//!
//! Sessions whose folder is gone stay in the index, so deleting a
//! conversation does not take its cost out of the past months.

use super::ledger::{PriceLookup, append_lines, unix_millis};
use super::record::{USAGE_FILE, UsageLine, UsageRecord, UsageSource, parse_lines};
use crate::persistence::layout::{SessionLayout, sub_agent_session_id};
use crate::persistence::{ChatSession, FileSessionPersistence};
use crate::utils::file_utils::{atomic_write_json, lock_exclusive};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::SystemTime;
use tracing::{debug, warn};

const INDEX_FILE: &str = "usage-index.json";
const INDEX_VERSION: u32 = 1;
/// Serializes backfilling a session across processes.
const BACKFILL_LOCK_FILE: &str = "usage.lock";
const SUB_AGENTS_DIR: &str = "sub-agents";

/// Usage is summed per slot of this many seconds. Every time zone's offset
/// is a multiple of a quarter hour, so a slot never spans two local hours.
pub const SLOT_SECONDS: i64 = 15 * 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageIndex {
    pub version: u32,
    pub sessions: BTreeMap<String, SessionUsage>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionUsage {
    /// The usage file the buckets were read from.
    #[serde(default)]
    pub stamp: Option<FileStamp>,
    /// Whether the usage file held the journal's earlier usage.
    #[serde(default)]
    pub backfilled: bool,
    /// The session's folder is gone; its usage stays counted.
    #[serde(default)]
    pub deleted: bool,
    /// Title and project as last seen, for deleted sessions.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub buckets: Vec<Bucket>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub len: u64,
    pub modified_ns: i64,
}

/// The usage of one session in one slot, for one model and source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bucket {
    /// Start of the slot, in seconds since the Unix epoch.
    pub slot: i64,
    pub model: String,
    pub source: UsageSource,
    #[serde(default)]
    pub estimated: bool,
    pub requests: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// USD of the requests that had a price.
    pub cost: f64,
    /// Requests without a price, not in `cost`.
    #[serde(default)]
    pub unpriced: u64,
}

/// Title and project of each listed session, by ID.
pub type SessionNames = HashMap<String, (String, String)>;

pub fn session_names(persistence: &FileSessionPersistence) -> SessionNames {
    persistence
        .list_chat_sessions()
        .unwrap_or_default()
        .into_iter()
        .map(|meta| (meta.id, (meta.name, meta.initial_project)))
        .collect()
}

pub fn load(layout: &SessionLayout) -> UsageIndex {
    let path = layout.sessions_dir().join(INDEX_FILE);
    let parsed = std::fs::read_to_string(&path)
        .ok()
        .and_then(|content| serde_json::from_str::<UsageIndex>(&content).ok());
    match parsed {
        Some(index) if index.version == INDEX_VERSION => index,
        _ => UsageIndex {
            version: INDEX_VERSION,
            ..Default::default()
        },
    }
}

pub fn save(layout: &SessionLayout, index: &UsageIndex) {
    let path = layout.sessions_dir().join(INDEX_FILE);
    if let Err(error) = atomic_write_json(&path, index) {
        warn!("Failed to save {}: {error:#}", path.display());
    }
}

/// Bring `index` up to date with the sessions on disk. Returns whether it
/// changed.
pub fn sync(
    index: &mut UsageIndex,
    persistence: &FileSessionPersistence,
    names: &SessionNames,
    prices: &PriceLookup,
) -> Result<bool> {
    let layout = persistence.layout();
    let ids = layout.session_ids()?;
    let mut changed = false;
    for id in &ids {
        let path = layout.session_dir(id)?.join(USAGE_FILE);
        let entry = index.sessions.entry(id.clone()).or_default();
        if let Some((name, project)) = names.get(id)
            && (entry.name != *name || entry.project != *project)
        {
            entry.name = name.clone();
            entry.project = project.clone();
            changed = true;
        }
        if entry.deleted {
            entry.deleted = false;
            changed = true;
        }
        let stamp = file_stamp(&path);
        if entry.backfilled && stamp.is_some() && entry.stamp == stamp {
            continue;
        }
        let mut lines = read_lines(&path);
        let mut backfilled = lines
            .iter()
            .any(|line| matches!(line, UsageLine::Backfilled { .. }));
        if !backfilled {
            match backfill(persistence, id, prices) {
                Ok(()) => {
                    lines = read_lines(&path);
                    backfilled = true;
                }
                Err(error) => warn!("Failed to read the earlier usage of {id}: {error:#}"),
            }
        }
        // Stamped before reading would be safer against a concurrent
        // append, but a line appended meanwhile only changes the stamp
        // again, so the next sync reads the file once more.
        entry.stamp = file_stamp(&path);
        entry.backfilled = backfilled;
        entry.buckets = summarize(&lines);
        changed = true;
    }
    let listed: HashSet<&String> = ids.iter().collect();
    for (id, entry) in index.sessions.iter_mut() {
        if !listed.contains(id) && !entry.deleted {
            entry.deleted = true;
            changed = true;
        }
    }
    Ok(changed)
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    Some(FileStamp {
        len: meta.len(),
        modified_ns: modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as i64),
    })
}

fn read_lines(path: &Path) -> Vec<UsageLine> {
    match std::fs::read_to_string(path) {
        Ok(content) => parse_lines(&content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            warn!("Failed to read {}: {error}", path.display());
            Vec::new()
        }
    }
}

/// Sum records per slot, model, source and whether they are estimated.
pub fn summarize(lines: &[UsageLine]) -> Vec<Bucket> {
    let mut buckets: BTreeMap<(i64, String, UsageSource, bool), Bucket> = BTreeMap::new();
    for line in lines {
        let UsageLine::Request(record) = line else {
            continue;
        };
        let slot = record.at.div_euclid(1000).div_euclid(SLOT_SECONDS) * SLOT_SECONDS;
        let bucket = buckets
            .entry((slot, record.model.clone(), record.source, record.estimated))
            .or_insert_with(|| Bucket {
                slot,
                model: record.model.clone(),
                source: record.source,
                estimated: record.estimated,
                requests: 0,
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                cost: 0.0,
                unpriced: 0,
            });
        bucket.requests += 1;
        bucket.input += record.input;
        bucket.output += record.output;
        bucket.cache_read += record.cache_read;
        bucket.cache_write += record.cache_write;
        match record.cost {
            Some(cost) => bucket.cost += cost,
            None => bucket.unpriced += 1,
        }
    }
    buckets.into_values().collect()
}

/// Add the usage the session's journal (and its sub-agents' transcripts)
/// recorded on their assistant messages before the usage file did, priced
/// at today's prices and marked estimated, then the marker that this was
/// done. Requests recorded live are left out: they come after the first
/// live record.
fn backfill(
    persistence: &FileSessionPersistence,
    session_id: &str,
    prices: &PriceLookup,
) -> Result<()> {
    let layout = persistence.layout();
    let dir = layout.session_dir(session_id)?;
    let _lock = lock_exclusive(&dir.join(BACKFILL_LOCK_FILE))?;
    let lines = read_lines(&dir.join(USAGE_FILE));
    if lines
        .iter()
        .any(|line| matches!(line, UsageLine::Backfilled { .. }))
    {
        return Ok(());
    }
    let first_live = lines
        .iter()
        .filter_map(|line| match line {
            UsageLine::Request(record) if !record.estimated => Some(record.at),
            _ => None,
        })
        .min();

    let mut backfilled = Vec::new();
    let Some(session) = persistence.load_chat_session_unresolved(session_id)? else {
        return Ok(());
    };
    let model = session_model(&session).unwrap_or_default();
    journal_usage(
        &session,
        &model,
        UsageSource::Agent,
        first_live,
        prices,
        &mut backfilled,
    );
    for transcript in sub_agent_transcripts(&dir) {
        let id = sub_agent_session_id(session_id, transcript);
        match persistence.load_chat_session_unresolved(&id) {
            Ok(Some(sub_agent)) => {
                let model = session_model(&sub_agent).unwrap_or_else(|| model.clone());
                journal_usage(
                    &sub_agent,
                    &model,
                    UsageSource::SubAgent,
                    first_live,
                    prices,
                    &mut backfilled,
                );
            }
            Ok(None) => {}
            Err(error) => debug!("Skipping sub-agent transcript {id}: {error:#}"),
        }
    }
    backfilled.push(UsageLine::Backfilled {
        at: unix_millis(SystemTime::now()),
    });
    append_lines(layout, session_id, &backfilled)
}

fn session_model(session: &ChatSession) -> Option<String> {
    session
        .model_config
        .as_ref()
        .map(|config| config.model_name.clone())
        .filter(|name| !name.is_empty())
}

fn journal_usage(
    session: &ChatSession,
    model: &str,
    source: UsageSource,
    before: Option<i64>,
    prices: &PriceLookup,
    out: &mut Vec<UsageLine>,
) {
    let price = prices(model);
    for node in session.message_nodes.values() {
        let Some(usage) = &node.message.usage else {
            continue;
        };
        if node.message.role != llm::MessageRole::Assistant || *usage == llm::Usage::zero() {
            continue;
        }
        let at = unix_millis(node.created_at);
        if before.is_some_and(|first_live| at >= first_live) {
            continue;
        }
        let mut record = UsageRecord::new(at, source, model.to_string(), usage, price);
        record.estimated = true;
        out.push(UsageLine::Request(record));
    }
}

fn sub_agent_transcripts(session_dir: &Path) -> Vec<u64> {
    let Ok(entries) = std::fs::read_dir(session_dir.join(SUB_AGENTS_DIR)) else {
        return Vec::new();
    };
    let mut numbers: Vec<u64> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect();
    numbers.sort_unstable();
    numbers
}
