//! The lines of a session's `usage.jsonl`.

use llm::capabilities::Pricing;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// The file next to a session's journal that records what its requests used.
pub const USAGE_FILE: &str = "usage.jsonl";

/// Which part of the app sent a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// The session's agent, including its compaction and handoff summaries.
    Agent,
    /// A sub-agent the session's agent started.
    SubAgent,
    /// The auto-mode reviewer judging the session's tool calls.
    Reviewer,
}

/// What one request used and cost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// When the answer arrived, in milliseconds since the Unix epoch.
    pub at: i64,
    pub source: UsageSource,
    /// The model's key (`provider/id`), or its name in old sessions.
    pub model: String,
    /// Uncached input tokens.
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
    /// USD, computed when the request was recorded; `None` without a price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// The prices `cost` was computed with, so later price changes do not
    /// rewrite history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<Pricing>,
    /// Read back from the session's journal and priced at the prices of the
    /// time of reading, with the model the session had then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub estimated: bool,
}

impl UsageRecord {
    /// A record of `usage`, priced with `price`.
    pub fn new(
        at: i64,
        source: UsageSource,
        model: String,
        usage: &llm::Usage,
        price: Option<Pricing>,
    ) -> Self {
        Self {
            at,
            source,
            model,
            input: usage.input_tokens.into(),
            output: usage.output_tokens.into(),
            cache_read: usage.cache_read_input_tokens.into(),
            cache_write: usage.cache_creation_input_tokens.into(),
            cost: price.map(|price| price.cost(usage)),
            price,
            estimated: false,
        }
    }
}

/// One line of `usage.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum UsageLine {
    Request(UsageRecord),
    /// The usage the session's journal held from before it was recorded
    /// here has been added (as estimated records); written once.
    Backfilled {
        at: i64,
    },
}

impl UsageLine {
    /// The line as written: JSON and a newline.
    pub fn to_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("usage lines serialize");
        line.push('\n');
        line
    }
}

/// The lines of a usage file. A last line without its newline was cut off
/// mid-write and is dropped; lines that do not parse (a newer version's
/// records) are skipped.
pub fn parse_lines(content: &str) -> Vec<UsageLine> {
    let complete = match content.rfind('\n') {
        Some(end) => &content[..end],
        None => "",
    };
    complete
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| match serde_json::from_str(line) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                warn!("Skipping usage line that does not parse: {error}");
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_cut_off_lines_are_dropped() {
        let usage = llm::Usage {
            input_tokens: 10,
            output_tokens: 20,
            cache_creation_input_tokens: 30,
            cache_read_input_tokens: 40,
        };
        let record = UsageRecord::new(
            1_000,
            UsageSource::SubAgent,
            "anthropic/claude-opus-5".into(),
            &usage,
            Some(Pricing::flat(1.0, 2.0)),
        );
        let line = UsageLine::Request(record.clone()).to_line();
        assert!(line.contains(r#""t":"request""#), "{line}");
        assert!(line.contains(r#""source":"sub_agent""#), "{line}");

        let content = format!(
            "{line}{}{{\"t\":\"future_kind\"}}\n{}",
            UsageLine::Backfilled { at: 5 }.to_line(),
            &line[..line.len() / 2]
        );
        assert_eq!(
            parse_lines(&content),
            vec![UsageLine::Request(record), UsageLine::Backfilled { at: 5 }]
        );
    }
}
