//! The aggregate index (`sessions/usage-index.json`): per session (and for
//! voice mode), its usage summed per quarter hour, model, source and cost
//! source, with the size and modification time of the usage file it was
//! read from. A query reads only the usage files whose stamp changed; an
//! index that is missing or does not parse is rebuilt from the usage files.
//! A session whose folder is gone leaves the index at the next query.

use super::ledger::{PriceLookup, append_lines, unix_millis, voice_usage_file};
use super::record::{CostSource, USAGE_FILE, UsageLine, UsageRecord, UsageSource, parse_lines};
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
const INDEX_VERSION: u32 = 3;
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
    /// Voice mode's usage, which belongs to no session.
    #[serde(default)]
    pub voice: SessionUsage,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionUsage {
    /// The usage file the buckets were read from.
    #[serde(default)]
    pub stamp: Option<FileStamp>,
    /// Whether the usage file held the journal's earlier usage.
    #[serde(default)]
    pub backfilled: bool,
    /// Title and project, from the session list.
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

/// The usage of one session in one slot, for one model, source and cost
/// source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bucket {
    /// Start of the slot, in seconds since the Unix epoch.
    pub slot: i64,
    pub model: String,
    pub source: UsageSource,
    /// Where the costs of these requests came from; `None`: they have none.
    #[serde(default)]
    pub cost_source: Option<CostSource>,
    pub requests: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// US dollars; 0 without a cost source.
    pub cost: f64,
    /// A configured cost per kind of token (uncached input, output, cache
    /// reads, cache writes), as computed from the stored prices; reported
    /// costs have no such split.
    #[serde(default)]
    pub configured: [f64; 4],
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
        // Stamped before reading: a line appended meanwhile is read now
        // or changes the stamp again, so it is never left out.
        let mut stamp = file_stamp(&path);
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
                    stamp = file_stamp(&path);
                    lines = read_lines(&path);
                    backfilled = true;
                }
                Err(error) => warn!("Failed to read the earlier usage of {id}: {error:#}"),
            }
        }
        entry.stamp = stamp;
        entry.backfilled = backfilled;
        entry.buckets = summarize(&lines);
        changed = true;
    }
    // Sessions deleted since leave the index.
    let listed: HashSet<&String> = ids.iter().collect();
    let before = index.sessions.len();
    index.sessions.retain(|id, _| listed.contains(id));
    changed |= index.sessions.len() != before;

    let voice_path = voice_usage_file(layout);
    let stamp = file_stamp(&voice_path);
    if index.voice.stamp != stamp {
        index.voice.buckets = summarize(&read_lines(&voice_path));
        index.voice.stamp = stamp;
        changed = true;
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

/// Sum records per slot, model, source and cost source.
pub fn summarize(lines: &[UsageLine]) -> Vec<Bucket> {
    type Key = (i64, String, UsageSource, Option<CostSource>);
    let mut buckets: BTreeMap<Key, Bucket> = BTreeMap::new();
    for line in lines {
        let UsageLine::Request(record) = line else {
            continue;
        };
        let slot = record.at.div_euclid(1000).div_euclid(SLOT_SECONDS) * SLOT_SECONDS;
        // A cost without a source is from the provider (lines written by
        // hand or by a version that did not say).
        let cost_source = match (record.cost, record.cost_source) {
            (None, _) => None,
            (Some(_), source) => Some(source.unwrap_or(CostSource::Reported)),
        };
        let bucket = buckets
            .entry((slot, record.model.clone(), record.source, cost_source))
            .or_insert_with(|| Bucket {
                slot,
                model: record.model.clone(),
                source: record.source,
                cost_source,
                requests: 0,
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                cost: 0.0,
                configured: [0.0; 4],
            });
        bucket.requests += 1;
        bucket.input += record.input;
        bucket.output += record.output;
        bucket.cache_read += record.cache_read;
        bucket.cache_write += record.cache_write;
        bucket.cost += record.cost.unwrap_or(0.0);
        if cost_source == Some(CostSource::Configured) {
            let costs = match record.price {
                Some(price) => price.costs_by_kind(&record.usage()),
                // Not split without its prices.
                None => [record.cost.unwrap_or(0.0), 0.0, 0.0, 0.0],
            };
            for (sum, cost) in bucket.configured.iter_mut().zip(costs) {
                *sum += cost;
            }
        }
    }
    buckets.into_values().collect()
}

/// Add the usage the session's journal (and its sub-agents' transcripts)
/// recorded on their assistant messages before the usage file did, then
/// the marker that this was done. A cost comes from the message's usage
/// if the provider reported one, else from the prices configured now.
/// Requests recorded live are left out: they come after the first live
/// record.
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
            UsageLine::Request(record) if !record.backfilled => Some(record.at),
            _ => None,
        })
        .min();

    let mut backfilled = Vec::new();
    let Some(session) = persistence.load_chat_session_unresolved(session_id)? else {
        return Ok(());
    };
    let model = session_model(&session).unwrap_or_default();
    let mut add = |session: &ChatSession, model: &str, source: UsageSource| {
        journal_usage(session, model, source, first_live, prices, &mut backfilled)
    };
    add(&session, &model, UsageSource::Agent);
    for transcript in sub_agent_transcripts(&dir) {
        let id = sub_agent_session_id(session_id, transcript);
        match persistence.load_chat_session_unresolved(&id) {
            Ok(Some(sub_agent)) => {
                let sub_model = session_model(&sub_agent).unwrap_or_else(|| model.clone());
                add(&sub_agent, &sub_model, UsageSource::SubAgent);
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
        if node.message.role != llm::MessageRole::Assistant
            || (usage.context_tokens() == 0 && usage.cost.is_none())
        {
            continue;
        }
        let at = unix_millis(node.created_at);
        if before.is_some_and(|first_live| at >= first_live) {
            continue;
        }
        let mut record = UsageRecord::new(at, source, model.to_string(), usage, price);
        record.backfilled = true;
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
