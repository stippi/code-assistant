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
    /// Voice mode's realtime model, which belongs to no session.
    Voice,
}

/// Where a request's cost came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    /// The provider's API said what the request cost.
    Reported,
    /// Computed from the prices the user configured for the model.
    Configured,
}

/// What one request used and, if known, cost.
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
    /// US dollars; `None` when the provider reported none and no price was
    /// configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_source: Option<CostSource>,
    /// The configured prices a [`CostSource::Configured`] cost was computed
    /// with, so later price changes do not rewrite history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<Pricing>,
    /// Read back from the session's journal, from before usage was
    /// recorded here; a configured cost was computed at that time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub backfilled: bool,
}

impl UsageRecord {
    /// A record of `usage`: with the cost the provider reported, else
    /// priced with `price` (the model's configured prices), else without
    /// a cost.
    pub fn new(
        at: i64,
        source: UsageSource,
        model: String,
        usage: &llm::Usage,
        price: Option<Pricing>,
    ) -> Self {
        let (cost, cost_source, price) = match (usage.cost, price) {
            (Some(cost), _) => (Some(cost), Some(CostSource::Reported), None),
            (None, Some(price)) => (
                Some(price.cost(usage)),
                Some(CostSource::Configured),
                Some(price),
            ),
            (None, None) => (None, None, None),
        };
        Self {
            at,
            source,
            model,
            input: usage.input_tokens.into(),
            output: usage.output_tokens.into(),
            cache_read: usage.cache_read_input_tokens.into(),
            cache_write: usage.cache_creation_input_tokens.into(),
            cost,
            cost_source,
            price,
            backfilled: false,
        }
    }

    pub fn tokens(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    /// The token counts as the provider reported them.
    pub fn usage(&self) -> llm::Usage {
        let count = |tokens: u64| u32::try_from(tokens).unwrap_or(u32::MAX);
        llm::Usage {
            input_tokens: count(self.input),
            output_tokens: count(self.output),
            cache_creation_input_tokens: count(self.cache_write),
            cache_read_input_tokens: count(self.cache_read),
            cost: None,
        }
    }
}

/// One line of `usage.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum UsageLine {
    Request(UsageRecord),
    /// The usage the session's journal held from before it was recorded
    /// here has been added; written once.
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

    fn usage(cost: Option<f64>) -> llm::Usage {
        llm::Usage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cost,
            ..llm::Usage::zero()
        }
    }

    fn record(cost: Option<f64>, price: Option<Pricing>) -> UsageRecord {
        UsageRecord::new(1, UsageSource::Agent, "m".into(), &usage(cost), price)
    }

    #[test]
    fn a_reported_cost_wins_over_configured_prices() {
        let price = Some(Pricing::flat(1.0, 10.0));
        let reported = record(Some(0.42), price);
        assert_eq!(reported.cost, Some(0.42));
        assert_eq!(reported.cost_source, Some(CostSource::Reported));
        assert_eq!(reported.price, None);

        let configured = record(None, price);
        assert_eq!(configured.cost, Some(2.0));
        assert_eq!(configured.cost_source, Some(CostSource::Configured));
        assert_eq!(configured.price, price);

        let tokens_only = record(None, None);
        assert_eq!(tokens_only.cost, None);
        assert_eq!(tokens_only.cost_source, None);
        assert_eq!(tokens_only.tokens(), 1_100_000);
    }

    #[test]
    fn records_round_trip_and_cut_off_lines_are_dropped() {
        let record = UsageRecord::new(
            1_000,
            UsageSource::SubAgent,
            "openrouter/some-model".into(),
            &usage(Some(0.5)),
            None,
        );
        let line = UsageLine::Request(record.clone()).to_line();
        assert!(line.contains(r#""t":"request""#), "{line}");
        assert!(line.contains(r#""source":"sub_agent""#), "{line}");
        assert!(line.contains(r#""cost_source":"reported""#), "{line}");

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
