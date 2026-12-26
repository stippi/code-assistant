//! What the sessions cost in a day, week or month of local time.

use super::index::{Bucket, UsageIndex};
use super::record::{CostSource, UsageSource};
use chrono::{Datelike, Days, Months, NaiveDate, NaiveDateTime, TimeZone, Timelike};
use std::collections::HashMap;

/// The length of a reporting period.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeriodKind {
    Day,
    /// Monday to Sunday.
    Week,
    Month,
}

/// A day, week or month of local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CostPeriod {
    pub kind: PeriodKind,
    /// The first day: the day itself, the Monday, or the first of the month.
    pub start: NaiveDate,
}

impl CostPeriod {
    /// The period of this kind that holds `date`.
    pub fn containing(kind: PeriodKind, date: NaiveDate) -> Self {
        let start = match kind {
            PeriodKind::Day => date,
            PeriodKind::Week => date - Days::new(date.weekday().num_days_from_monday().into()),
            PeriodKind::Month => date.with_day(1).expect("every month has a first day"),
        };
        Self { kind, start }
    }

    /// The day after the last day.
    pub fn end(&self) -> NaiveDate {
        match self.kind {
            PeriodKind::Day => self.start + Days::new(1),
            PeriodKind::Week => self.start + Days::new(7),
            PeriodKind::Month => self.start + Months::new(1),
        }
    }

    pub fn next(&self) -> Self {
        Self {
            kind: self.kind,
            start: self.end(),
        }
    }

    pub fn previous(&self) -> Self {
        let start = match self.kind {
            PeriodKind::Day => self.start - Days::new(1),
            PeriodKind::Week => self.start - Days::new(7),
            PeriodKind::Month => self.start - Months::new(1),
        };
        Self {
            kind: self.kind,
            start,
        }
    }

    pub fn contains(&self, date: NaiveDate) -> bool {
        self.start <= date && date < self.end()
    }

    /// The same period seen as another kind: the one holding its first day.
    pub fn with_kind(&self, kind: PeriodKind) -> Self {
        Self::containing(kind, self.start)
    }

    /// The starts of the bars a chart of the period shows: the hours of a
    /// day, the days of a week or month.
    pub fn slice_starts(&self) -> Vec<NaiveDateTime> {
        match self.kind {
            PeriodKind::Day => (0..24)
                .map(|hour| self.start.and_hms_opt(hour, 0, 0).expect("valid hour"))
                .collect(),
            PeriodKind::Week | PeriodKind::Month => self
                .start
                .iter_days()
                .take_while(|day| *day < self.end())
                .map(|day| day.and_time(chrono::NaiveTime::MIN))
                .collect(),
        }
    }

    fn slice_of(&self, local: NaiveDateTime) -> usize {
        match self.kind {
            PeriodKind::Day => local.hour() as usize,
            PeriodKind::Week | PeriodKind::Month => {
                (local.date() - self.start).num_days().max(0) as usize
            }
        }
    }
}

/// A kind of token a request reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    /// Uncached input.
    Input,
    Output,
    CacheRead,
    CacheWrite,
}

impl TokenKind {
    pub const ALL: [TokenKind; 4] = [
        TokenKind::Input,
        TokenKind::Output,
        TokenKind::CacheRead,
        TokenKind::CacheWrite,
    ];

    /// Its place in per-kind arrays.
    pub fn index(self) -> usize {
        self as usize
    }

    pub fn label(self) -> &'static str {
        match self {
            TokenKind::Input => "Input",
            TokenKind::Output => "Output",
            TokenKind::CacheRead => "Cache read",
            TokenKind::CacheWrite => "Cache write",
        }
    }
}

/// A set of token kinds; never empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenKinds(u8);

impl TokenKinds {
    pub const ALL: TokenKinds = TokenKinds(0b1111);

    pub fn contains(self, kind: TokenKind) -> bool {
        self.0 & (1 << kind.index()) != 0
    }

    /// With `kind` switched on or off; the last kind stays on.
    pub fn toggled(self, kind: TokenKind) -> Self {
        match Self(self.0 ^ (1 << kind.index())) {
            Self(0) => self,
            toggled => toggled,
        }
    }
}

impl Default for TokenKinds {
    fn default() -> Self {
        Self::ALL
    }
}

/// Tokens and cost of some requests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageTotals {
    pub requests: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// US dollars the providers reported; not split by kind of token.
    pub reported_cost: f64,
    /// US dollars computed from configured prices.
    pub configured_cost: f64,
    /// `configured_cost` per kind of token, indexed by [`TokenKind::index`].
    pub configured_by_kind: [f64; 4],
    /// Requests with a cost, reported or configured.
    pub costed_requests: u64,
    /// Tokens of the requests without any cost.
    pub uncosted_tokens: u64,
    /// `uncosted_tokens` per kind of token.
    pub uncosted_by_kind: [u64; 4],
}

impl UsageTotals {
    pub fn tokens(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    pub fn tokens_of(&self, kind: TokenKind) -> u64 {
        match kind {
            TokenKind::Input => self.input,
            TokenKind::Output => self.output,
            TokenKind::CacheRead => self.cache_read,
            TokenKind::CacheWrite => self.cache_write,
        }
    }

    /// The known cost: reported plus configured.
    pub fn cost(&self) -> f64 {
        self.reported_cost + self.configured_cost
    }

    /// Whether any request had a cost.
    pub fn has_cost(&self) -> bool {
        self.costed_requests > 0
    }

    /// The share of the tokens, 0 to 1, whose requests had no cost.
    pub fn uncosted_share(&self) -> f64 {
        match self.tokens() {
            0 => 0.0,
            tokens => self.uncosted_tokens as f64 / tokens as f64,
        }
    }

    /// The totals of the token kinds in `kinds` only: the others count
    /// neither as tokens nor with their configured cost. Reported costs
    /// have no split and stay whole.
    pub fn only(&self, kinds: TokenKinds) -> UsageTotals {
        let keep = |kind: TokenKind| kinds.contains(kind);
        let mut only = self.clone();
        for kind in TokenKind::ALL {
            if keep(kind) {
                continue;
            }
            match kind {
                TokenKind::Input => only.input = 0,
                TokenKind::Output => only.output = 0,
                TokenKind::CacheRead => only.cache_read = 0,
                TokenKind::CacheWrite => only.cache_write = 0,
            }
            only.configured_by_kind[kind.index()] = 0.0;
            only.uncosted_by_kind[kind.index()] = 0;
        }
        only.configured_cost = only.configured_by_kind.iter().sum();
        only.uncosted_tokens = only.uncosted_by_kind.iter().sum();
        only
    }

    fn add(&mut self, bucket: &Bucket) {
        let by_kind = [
            bucket.input,
            bucket.output,
            bucket.cache_read,
            bucket.cache_write,
        ];
        self.requests += bucket.requests;
        self.input += bucket.input;
        self.output += bucket.output;
        self.cache_read += bucket.cache_read;
        self.cache_write += bucket.cache_write;
        match bucket.cost_source {
            Some(CostSource::Reported) => self.reported_cost += bucket.cost,
            Some(CostSource::Configured) => {
                self.configured_cost += bucket.cost;
                for (sum, cost) in self.configured_by_kind.iter_mut().zip(bucket.configured) {
                    *sum += cost;
                }
            }
            None => {
                self.uncosted_tokens += by_kind.iter().sum::<u64>();
                for (sum, tokens) in self.uncosted_by_kind.iter_mut().zip(by_kind) {
                    *sum += tokens;
                }
            }
        }
        if bucket.cost_source.is_some() {
            self.costed_requests += bucket.requests;
        }
    }

    fn add_totals(&mut self, other: &UsageTotals) {
        self.requests += other.requests;
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.reported_cost += other.reported_cost;
        self.configured_cost += other.configured_cost;
        self.costed_requests += other.costed_requests;
        self.uncosted_tokens += other.uncosted_tokens;
        for i in 0..4 {
            self.configured_by_kind[i] += other.configured_by_kind[i];
            self.uncosted_by_kind[i] += other.uncosted_by_kind[i];
        }
    }
}

/// One bar of the chart.
#[derive(Debug, Clone, PartialEq)]
pub struct CostSlice {
    /// Local start of the hour or day.
    pub start: NaiveDateTime,
    pub totals: UsageTotals,
}

/// What one model used in a conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCost {
    /// The model's key (`provider/id`), or its name in old sessions.
    pub model: String,
    pub totals: UsageTotals,
}

/// Whose usage a row of the table is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageOwner {
    Session,
    /// Voice mode, which belongs to no session.
    Voice,
}

/// What one conversation (or voice mode) used in the period.
#[derive(Debug, Clone, PartialEq)]
pub struct ConversationCost {
    pub owner: UsageOwner,
    /// Empty for voice mode.
    pub session_id: String,
    pub name: String,
    pub project: String,
    pub totals: UsageTotals,
    /// Its share of the period's tokens, 0 to 1.
    pub share: f64,
    /// By model, most tokens first.
    pub models: Vec<ModelCost>,
    /// What its sub-agents and the auto-mode reviewer used, included in
    /// `totals`.
    pub sub_agents: UsageTotals,
    pub reviewer: UsageTotals,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CostReport {
    pub period: CostPeriod,
    pub total: UsageTotals,
    pub slices: Vec<CostSlice>,
    /// Most tokens first; conversations without usage in the period are
    /// left out.
    pub conversations: Vec<ConversationCost>,
}

/// Sum the index's buckets that fall into `period` in the time zone `tz`.
pub fn build_report<Tz: TimeZone>(index: &UsageIndex, period: CostPeriod, tz: &Tz) -> CostReport {
    let mut slices: Vec<CostSlice> = period
        .slice_starts()
        .into_iter()
        .map(|start| CostSlice {
            start,
            totals: UsageTotals::default(),
        })
        .collect();
    let mut total = UsageTotals::default();
    let mut conversations = Vec::new();

    let owners = index
        .sessions
        .iter()
        .map(|(id, usage)| (UsageOwner::Session, id.as_str(), usage))
        .chain(std::iter::once((UsageOwner::Voice, "", &index.voice)));
    for (owner, session_id, usage) in owners {
        let mut totals = UsageTotals::default();
        let mut sub_agents = UsageTotals::default();
        let mut reviewer = UsageTotals::default();
        let mut models: HashMap<&str, UsageTotals> = HashMap::new();
        for bucket in &usage.buckets {
            let Some(local) = tz
                .timestamp_opt(bucket.slot, 0)
                .single()
                .map(|time| time.naive_local())
            else {
                continue;
            };
            if !period.contains(local.date()) {
                continue;
            }
            if let Some(slice) = slices.get_mut(period.slice_of(local)) {
                slice.totals.add(bucket);
            }
            totals.add(bucket);
            match bucket.source {
                UsageSource::SubAgent => sub_agents.add(bucket),
                UsageSource::Reviewer => reviewer.add(bucket),
                UsageSource::Agent | UsageSource::Voice => {}
            }
            models.entry(&bucket.model).or_default().add(bucket);
        }
        if totals.requests == 0 {
            continue;
        }
        total.add_totals(&totals);
        let mut models: Vec<ModelCost> = models
            .into_iter()
            .map(|(model, totals)| ModelCost {
                model: model.to_string(),
                totals,
            })
            .collect();
        models.sort_by(|a, b| {
            b.totals
                .tokens()
                .cmp(&a.totals.tokens())
                .then_with(|| a.model.cmp(&b.model))
        });
        let name = match owner {
            UsageOwner::Session => usage.name.clone(),
            UsageOwner::Voice => "Voice".to_string(),
        };
        conversations.push(ConversationCost {
            owner,
            session_id: session_id.to_string(),
            name,
            project: usage.project.clone(),
            totals,
            share: 0.0,
            models,
            sub_agents,
            reviewer,
        });
    }
    let tokens = total.tokens();
    for conversation in &mut conversations {
        conversation.share = match tokens {
            0 => 0.0,
            tokens => conversation.totals.tokens() as f64 / tokens as f64,
        };
    }
    conversations.sort_by(|a, b| {
        b.totals
            .tokens()
            .cmp(&a.totals.tokens())
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    CostReport {
        period,
        total,
        slices,
        conversations,
    }
}
