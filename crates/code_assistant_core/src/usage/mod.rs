//! Token usage and what it cost, per session (see `docs/cost-overview.md`).
//!
//! - Every LLM request a session's agent, its sub-agents or its auto-mode
//!   reviewer sends goes through a [`UsageMeter`], which hands the answer's
//!   usage to the [`UsageLedger`]. The ledger prices it on a writer thread
//!   and appends it to the session's `usage.jsonl` with the price used.
//! - [`UsageLedger::report`] sums the usage of a day, week or month from
//!   the aggregate index `sessions/usage-index.json`, which it first
//!   brings up to date from the usage files that changed. Usage that
//!   sessions recorded on their messages before this existed is read from
//!   their journals once, priced at current prices and marked estimated.

mod index;
mod ledger;
pub mod record;
pub mod report;

pub use ledger::{PriceLookup, UsageLedger, UsageMeter, configured_prices};
pub use record::{UsageRecord, UsageSource};
pub use report::{
    ConversationCost, CostPeriod, CostReport, CostSlice, ModelCost, PeriodKind, UsageTotals,
};

#[cfg(test)]
mod tests;
