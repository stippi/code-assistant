//! Token usage and what it cost, per session (see `docs/cost-overview.md`).
//!
//! - Every LLM request a session's agent, its sub-agents or its auto-mode
//!   reviewer sends goes through a [`UsageMeter`], which hands the answer's
//!   usage to the [`UsageLedger`]; voice mode records its realtime usage
//!   with [`UsageLedger::record_voice`]. A writer thread appends it to the
//!   session's `usage.jsonl`, with the cost the provider reported, else one
//!   computed from the prices configured for the model (and those prices),
//!   else tokens only.
//! - [`UsageLedger::report`] sums the usage of a day, week or month from
//!   the aggregate index `sessions/usage-index.json`, which it first
//!   brings up to date from the usage files that changed. Usage that
//!   sessions recorded on their messages before this existed is read from
//!   their journals once.

mod index;
mod ledger;
pub mod record;
pub mod report;

pub use ledger::{PriceLookup, UsageLedger, UsageMeter, configured_prices};
pub use record::{CostSource, UsageRecord, UsageSource};
pub use report::{
    ConversationCost, CostPeriod, CostReport, CostSlice, ModelCost, PeriodKind, TokenKind,
    TokenKinds, UsageOwner, UsageTotals,
};

#[cfg(test)]
mod tests;
