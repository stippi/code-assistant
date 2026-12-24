//! What the sessions cost in a day, week or month of local time.

use super::index::{Bucket, UsageIndex};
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

/// Tokens and cost of some requests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageTotals {
    pub requests: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// USD of the requests that had a price.
    pub cost: f64,
    /// Requests without a price, whose cost is unknown.
    pub unpriced_requests: u64,
    /// Requests read back from journals and priced later.
    pub estimated_requests: u64,
}

impl UsageTotals {
    pub fn tokens(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    /// Whether any request had a price.
    pub fn has_cost(&self) -> bool {
        self.requests > self.unpriced_requests
    }

    fn add(&mut self, bucket: &Bucket) {
        self.requests += bucket.requests;
        self.input += bucket.input;
        self.output += bucket.output;
        self.cache_read += bucket.cache_read;
        self.cache_write += bucket.cache_write;
        self.cost += bucket.cost;
        self.unpriced_requests += bucket.unpriced;
        if bucket.estimated {
            self.estimated_requests += bucket.requests;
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

/// What one model cost a conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCost {
    /// The model's key (`provider/id`), or its name in old sessions.
    pub model: String,
    pub totals: UsageTotals,
}

/// What one conversation cost in the period.
#[derive(Debug, Clone, PartialEq)]
pub struct ConversationCost {
    pub session_id: String,
    pub name: String,
    pub project: String,
    /// The conversation was deleted since.
    pub deleted: bool,
    pub totals: UsageTotals,
    /// Its share of the period's cost, 0 to 1.
    pub share: f64,
    /// By model, most expensive first.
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
    /// Most expensive first; conversations without usage in the period are
    /// left out.
    pub conversations: Vec<ConversationCost>,
}

/// Sum the index's buckets that fall into `period` in the time zone `tz`.
pub fn build_report<Tz: TimeZone>(index: &UsageIndex, period: CostPeriod, tz: &Tz) -> CostReport {
    let starts = period.slice_starts();
    let mut slices: Vec<CostSlice> = starts
        .iter()
        .map(|start| CostSlice {
            start: *start,
            totals: UsageTotals::default(),
        })
        .collect();
    let mut total = UsageTotals::default();
    let mut conversations = Vec::new();

    for (session_id, usage) in &index.sessions {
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
                super::UsageSource::Agent => {}
                super::UsageSource::SubAgent => sub_agents.add(bucket),
                super::UsageSource::Reviewer => reviewer.add(bucket),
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
                .cost
                .total_cmp(&a.totals.cost)
                .then_with(|| b.totals.tokens().cmp(&a.totals.tokens()))
        });
        conversations.push(ConversationCost {
            session_id: session_id.clone(),
            name: usage.name.clone(),
            project: usage.project.clone(),
            deleted: usage.deleted,
            totals,
            share: 0.0,
            models,
            sub_agents,
            reviewer,
        });
    }
    for conversation in &mut conversations {
        conversation.share = if total.cost > 0.0 {
            conversation.totals.cost / total.cost
        } else {
            0.0
        };
    }
    conversations.sort_by(|a, b| {
        b.totals
            .cost
            .total_cmp(&a.totals.cost)
            .then_with(|| b.totals.tokens().cmp(&a.totals.tokens()))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    CostReport {
        period,
        total,
        slices,
        conversations,
    }
}

impl UsageTotals {
    fn add_totals(&mut self, other: &UsageTotals) {
        self.requests += other.requests;
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.cost += other.cost;
        self.unpriced_requests += other.unpriced_requests;
        self.estimated_requests += other.estimated_requests;
    }
}
