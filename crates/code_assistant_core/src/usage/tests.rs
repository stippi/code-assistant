use super::index::{self, UsageIndex};
use super::record::{USAGE_FILE, UsageLine, parse_lines};
use super::*;
use crate::persistence::layout::sub_agent_session_id;
use crate::persistence::{ChatSession, FileSessionPersistence, SessionModelConfig};
use crate::session::SessionConfig;
use chrono::{FixedOffset, NaiveDate, TimeZone};
use llm::capabilities::{Pricing, TokenRates};
use llm::{Message, Usage};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

const SONNET: &str = "anthropic/claude-sonnet-4-6";
const LOCAL: &str = "local/some-model";

/// $3 input, $15 output, $0.30 cache reads, $3.75 cache writes; the local
/// model has no price.
fn prices() -> PriceLookup {
    Arc::new(|model| {
        (model == SONNET).then_some(Pricing {
            rates: TokenRates {
                input: 3.0,
                output: 15.0,
                cache_read: Some(0.3),
                cache_write: Some(3.75),
            },
            long_prompt: None,
        })
    })
}

fn usage(input: u32, output: u32, cache_read: u32, cache_write: u32) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_creation_input_tokens: cache_write,
        cache_read_input_tokens: cache_read,
        cost: None,
    }
}

fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-9, "{actual} != {expected}");
}

struct Store {
    _dir: TempDir,
    persistence: FileSessionPersistence,
}

impl Store {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let persistence = FileSessionPersistence::new_with_root_dir(dir.path().to_path_buf());
        Self {
            _dir: dir,
            persistence,
        }
    }

    fn ledger(&self) -> Arc<UsageLedger> {
        UsageLedger::with_prices(self.persistence.clone(), prices())
    }

    /// A session named `name` whose assistant messages used `answers`, each
    /// at its time.
    fn session(&mut self, name: &str, answers: &[(SystemTime, Usage)]) -> String {
        let id = self
            .persistence
            .allocate_session_id(Some(std::path::Path::new("/work/demo")))
            .unwrap();
        self.write_session(&id, name, answers);
        id
    }

    fn write_session(&mut self, id: &str, name: &str, answers: &[(SystemTime, Usage)]) {
        std::fs::create_dir_all(self.persistence.layout().session_dir(id).unwrap()).unwrap();
        let mut session = ChatSession::new_empty(
            id.to_string(),
            name.to_string(),
            SessionConfig::default(),
            Some(SessionModelConfig::new(SONNET.to_string())),
        );
        for (at, used) in answers {
            session.add_message(Message::new_user("question"));
            let node = session.add_message(
                Message::new_assistant_content(vec![llm::ContentBlock::new_text("answer")])
                    .with_usage(used.clone()),
            );
            session.message_nodes.get_mut(&node).unwrap().created_at = *at;
        }
        self.persistence.create_chat_session(&session).unwrap();
    }

    fn lines(&self, id: &str) -> Vec<UsageLine> {
        let path = self
            .persistence
            .layout()
            .session_dir(id)
            .unwrap()
            .join(USAGE_FILE);
        parse_lines(&std::fs::read_to_string(path).unwrap_or_default())
    }
}

fn records(lines: &[UsageLine]) -> Vec<&UsageRecord> {
    lines
        .iter()
        .filter_map(|line| match line {
            UsageLine::Request(record) => Some(record),
            UsageLine::Backfilled { .. } => None,
        })
        .collect()
}

fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> SystemTime {
    chrono::Utc
        .with_ymd_and_hms(y, m, d, h, min, 0)
        .unwrap()
        .into()
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

#[test]
fn requests_are_priced_when_recorded_and_sub_agents_count_for_their_parent() {
    let mut store = Store::new();
    let id = store.session("Demo", &[]);
    let ledger = store.ledger();

    ledger.record(
        &id,
        UsageSource::Agent,
        SONNET,
        &usage(1_000_000, 100_000, 2_000_000, 400_000),
    );
    // A sub-agent's transcript ID goes to the parent session.
    ledger.record(
        &sub_agent_session_id(&id, 2),
        UsageSource::SubAgent,
        LOCAL,
        &usage(10, 20, 0, 0),
    );
    // Answers without usage (a stream cut short) are not recorded.
    ledger.record(&id, UsageSource::Reviewer, SONNET, &Usage::zero());
    ledger.flush();

    let lines = store.lines(&id);
    let records = records(&lines);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].source, UsageSource::Agent);
    close(records[0].cost.unwrap(), 6.6);
    assert_eq!(records[0].price.unwrap().rates.input, 3.0);
    assert_eq!(records[0].cost_source, Some(CostSource::Configured));
    assert!(!records[0].backfilled);
    assert_eq!(records[1].source, UsageSource::SubAgent);
    assert_eq!(records[1].model, LOCAL);
    assert_eq!(records[1].cost, None, "no price, no cost");
    assert_eq!(records[1].cost_source, None);
}

#[test]
fn a_reported_cost_comes_before_configured_prices() {
    let mut store = Store::new();
    let id = store.session("Demo", &[]);
    let ledger = store.ledger();
    let reported = |cost| Usage {
        cost: Some(cost),
        ..usage(1_000_000, 0, 0, 0)
    };
    // Sonnet has configured prices ($3 here), the provider said $0.50.
    ledger.record(&id, UsageSource::Agent, SONNET, &reported(0.5));
    // The local model has none, yet its provider reported a cost.
    ledger.record(&id, UsageSource::Agent, LOCAL, &reported(0.25));
    ledger.record(&id, UsageSource::Agent, SONNET, &usage(1_000_000, 0, 0, 0));
    ledger.record(&id, UsageSource::Agent, LOCAL, &usage(1_000_000, 0, 0, 0));
    ledger.flush();

    let lines = store.lines(&id);
    let sources: Vec<_> = records(&lines)
        .iter()
        .map(|r| (r.cost, r.cost_source, r.price.is_some()))
        .collect();
    assert_eq!(
        sources,
        [
            (Some(0.5), Some(CostSource::Reported), false),
            (Some(0.25), Some(CostSource::Reported), false),
            (Some(3.0), Some(CostSource::Configured), true),
            (None, None, false),
        ]
    );

    let now = CostPeriod::containing(PeriodKind::Day, chrono::Utc::now().date_naive());
    let total = ledger.report(now, &chrono::Utc).unwrap().total;
    close(total.reported_cost, 0.75);
    close(total.configured_cost, 3.0);
    assert_eq!(total.costed_requests, 3);
    assert_eq!(total.uncosted_tokens, 1_000_000);
    close(total.uncosted_share(), 0.25);
}

#[test]
fn voice_usage_is_its_own_row() {
    let mut store = Store::new();
    let id = store.session("Demo", &[]);
    let ledger = store.ledger();
    ledger.record(&id, UsageSource::Agent, LOCAL, &usage(10, 10, 0, 0));
    ledger.record_voice("openai/gpt-realtime", &usage(300, 100, 200, 0));
    ledger.record_voice("openai/gpt-realtime", &usage(30, 10, 0, 0));
    let now = CostPeriod::containing(PeriodKind::Day, chrono::Utc::now().date_naive());
    let report = ledger.report(now, &chrono::Utc).unwrap();
    assert_eq!(report.conversations.len(), 2);
    let voice = &report.conversations[0];
    assert_eq!(voice.owner, UsageOwner::Voice);
    assert_eq!(voice.name, "Voice");
    assert_eq!(voice.session_id, "");
    assert_eq!(voice.totals.requests, 2);
    assert_eq!(voice.totals.tokens(), 640);
    assert!(!voice.totals.has_cost());
    assert_eq!(report.conversations[1].owner, UsageOwner::Session);

    // A rebuilt index reads it back.
    let index_path = store
        .persistence
        .layout()
        .sessions_dir()
        .join("usage-index.json");
    std::fs::remove_file(index_path).unwrap();
    assert_eq!(store.ledger().report(now, &chrono::Utc).unwrap(), report);
}

#[test]
fn a_deleted_session_is_not_written_again() {
    let mut store = Store::new();
    let id = store.session("Demo", &[]);
    let dir = store.persistence.layout().session_dir(&id).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let ledger = store.ledger();
    ledger.record(&id, UsageSource::Agent, SONNET, &usage(1, 1, 0, 0));
    ledger.flush();
    assert!(!dir.exists());
}

#[tokio::test]
async fn a_metered_client_records_every_answer() {
    let mut store = Store::new();
    let id = store.session("Demo", &[]);
    let ledger = store.ledger();
    let mut answer = crate::mocks::create_test_response_text("hi");
    answer.usage = usage(100, 50, 0, 0);
    let mock = crate::mocks::MockLLMProvider::new(vec![Ok(answer.clone()), Ok(answer)]);
    let mut client = ledger
        .meter(&id, UsageSource::Agent, SONNET)
        .for_source(UsageSource::Reviewer, LOCAL)
        .wrap(Box::new(mock));
    for _ in 0..2 {
        client
            .send_message(llm::LLMRequest::default(), None)
            .await
            .unwrap();
    }
    ledger.flush();
    let lines = store.lines(&id);
    let records = records(&lines);
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|r| r.source == UsageSource::Reviewer && r.model == LOCAL)
    );
    assert_eq!(records[0].input, 100);
}

/// A record at a local time of a session in an index, as a sync would
/// build it.
fn index_with(records: &[(&str, SystemTime, &str, UsageSource, Usage)]) -> UsageIndex {
    let mut index = UsageIndex::default();
    let price = prices();
    for (session, at, model, source, used) in records {
        let record = UsageRecord::new(
            super::ledger::unix_millis(*at),
            *source,
            model.to_string(),
            used,
            price(model),
        );
        let entry = index.sessions.entry(session.to_string()).or_default();
        entry.name = format!("Session {session}");
        let mut buckets = index::summarize(&[UsageLine::Request(record)]);
        entry.buckets.append(&mut buckets);
    }
    index
}

#[test]
fn periods_follow_local_days_weeks_and_months() {
    // UTC+2: 21:30 UTC on March 31st is 23:30 local, still March; 22:10
    // UTC is 00:10 local on April 1st.
    let tz = FixedOffset::east_opt(2 * 3600).unwrap();
    let million_in = usage(1_000_000, 0, 0, 0); // $3
    let index = index_with(&[
        (
            "a",
            utc(2026, 3, 31, 21, 30),
            SONNET,
            UsageSource::Agent,
            million_in.clone(),
        ),
        (
            "a",
            utc(2026, 3, 31, 22, 10),
            SONNET,
            UsageSource::SubAgent,
            million_in.clone(),
        ),
        (
            "b",
            utc(2026, 4, 1, 8, 0),
            SONNET,
            UsageSource::Agent,
            usage(0, 1_000_000, 0, 0),
        ),
        (
            "b",
            utc(2026, 4, 1, 8, 5),
            LOCAL,
            UsageSource::Agent,
            usage(500, 500, 0, 0),
        ),
    ]);

    let march = report::build_report(
        &index,
        CostPeriod::containing(PeriodKind::Month, date(2026, 3, 14)),
        &tz,
    );
    assert_eq!(march.period.start, date(2026, 3, 1));
    assert_eq!(march.slices.len(), 31);
    close(march.total.cost(), 3.0);
    close(march.slices[30].totals.cost(), 3.0);
    assert_eq!(march.conversations.len(), 1);

    let april_first = CostPeriod::containing(PeriodKind::Day, date(2026, 4, 1));
    let day = report::build_report(&index, april_first, &tz);
    assert_eq!(day.slices.len(), 24);
    // 00:10 local in the first hour, 10:00 local in the eleventh.
    close(day.slices[0].totals.cost(), 3.0);
    close(day.slices[10].totals.cost(), 15.0);
    close(day.total.cost(), 18.0);
    assert_eq!(day.total.uncosted_tokens, 1_000);
    assert_eq!(day.total.tokens(), 1_000_000 + 1_000_000 + 1_000);
    // Most tokens first, with the share of the tokens.
    let names: Vec<_> = day
        .conversations
        .iter()
        .map(|c| c.session_id.as_str())
        .collect();
    assert_eq!(names, ["b", "a"]);
    close(day.conversations[0].share, 1_001_000.0 / 2_001_000.0);
    assert_eq!(day.conversations[0].models[0].model, SONNET);
    assert_eq!(day.conversations[0].models[1].model, LOCAL);
    close(day.conversations[1].sub_agents.cost(), 3.0);

    // March 30th 2026 is a Monday: the week holds both days.
    let week = report::build_report(&index, april_first.with_kind(PeriodKind::Week), &tz);
    assert_eq!(week.period.start, date(2026, 3, 30));
    assert_eq!(week.slices.len(), 7);
    close(week.total.cost(), 21.0);
    close(week.slices[1].totals.cost(), 3.0);
    close(week.slices[2].totals.cost(), 18.0);

    // The same requests in UTC: all of them on March 31st and April 1st.
    let utc_march = report::build_report(&index, march.period, &chrono::Utc);
    close(utc_march.total.cost(), 6.0);
}

#[test]
fn periods_step_back_and_forth() {
    let month = CostPeriod::containing(PeriodKind::Month, date(2026, 1, 31));
    assert_eq!(month.previous().start, date(2025, 12, 1));
    assert_eq!(month.next().start, date(2026, 2, 1));
    assert_eq!(month.next().end(), date(2026, 3, 1));
    let week = CostPeriod::containing(PeriodKind::Week, date(2026, 1, 1));
    assert_eq!(week.start, date(2025, 12, 29));
    assert_eq!(week.next().start, date(2026, 1, 5));
    let day = CostPeriod::containing(PeriodKind::Day, date(2026, 3, 1));
    assert_eq!(day.previous().start, date(2026, 2, 28));
}

#[test]
fn journal_usage_is_backfilled_once_and_live_records_are_not_counted_twice() {
    let mut store = Store::new();
    let early = utc(2026, 5, 4, 9, 0);
    let late = utc(2026, 5, 4, 11, 0);
    let id = store.session(
        "Older",
        &[
            (early, usage(1_000_000, 0, 0, 0)),
            (late, usage(0, 1_000_000, 0, 0)),
        ],
    );
    // A sub-agent transcript with usage of its own, from a provider that
    // reported its cost.
    store.write_session(
        &sub_agent_session_id(&id, 1),
        "sub-agent",
        &[(
            early + Duration::from_secs(60),
            Usage {
                cost: Some(0.05),
                ..usage(0, 0, 1_000_000, 0)
            },
        )],
    );
    // Recording started between the two answers: the second one is in the
    // usage file already.
    let live = UsageRecord::new(
        super::ledger::unix_millis(late - Duration::from_millis(5)),
        UsageSource::Agent,
        SONNET.to_string(),
        &usage(0, 1_000_000, 0, 0),
        prices()(SONNET),
    );
    super::ledger::append_lines(store.persistence.layout(), &id, &[UsageLine::Request(live)])
        .unwrap();

    let ledger = store.ledger();
    let may = CostPeriod::containing(PeriodKind::Month, date(2026, 5, 1));
    let report = ledger.report(may, &chrono::Utc).unwrap();
    // $3 input backfilled at the configured prices + $15 output live +
    // $0.05 the sub-agent's provider reported.
    close(report.total.configured_cost, 18.0);
    close(report.total.reported_cost, 0.05);
    assert_eq!(report.total.requests, 3);
    let conversation = &report.conversations[0];
    assert_eq!(conversation.name, "Older");
    close(conversation.sub_agents.reported_cost, 0.05);
    let lines = store.lines(&id);
    let backfilled: Vec<_> = records(&lines)
        .into_iter()
        .filter(|r| r.backfilled)
        .map(|r| r.cost_source)
        .collect();
    assert_eq!(
        backfilled,
        [Some(CostSource::Configured), Some(CostSource::Reported)]
    );

    // Neither another query nor another ledger backfills again.
    assert_eq!(ledger.report(may, &chrono::Utc).unwrap(), report);
    let again = store.ledger().report(may, &chrono::Utc).unwrap();
    assert_eq!(again, report);
    assert_eq!(store.lines(&id), lines);
}

#[test]
fn the_index_is_rebuilt_and_drops_deleted_sessions() {
    let mut store = Store::new();
    let at = utc(2026, 6, 10, 12, 0);
    let kept = store.session("Kept", &[(at, usage(1_000_000, 0, 0, 0))]);
    let deleted = store.session("Deleted", &[(at, usage(2_000_000, 0, 0, 0))]);
    let june = CostPeriod::containing(PeriodKind::Month, date(2026, 6, 1));
    let ledger = store.ledger();
    let first = ledger.report(june, &chrono::Utc).unwrap();
    close(first.total.cost(), 9.0);

    // New usage after the index was written is found by its changed stamp
    // (it is dated now, so it lands in the current month).
    ledger.record(
        &kept,
        UsageSource::Agent,
        SONNET,
        &usage(0, 1_000_000, 0, 0),
    );
    let now = CostPeriod::containing(PeriodKind::Month, chrono::Utc::now().date_naive());
    let current = ledger.report(now, &chrono::Utc).unwrap();
    assert!(
        current.total.cost() >= 15.0 - 1e-9,
        "{}",
        current.total.cost()
    );

    // A deleted conversation's usage goes with it.
    std::fs::remove_dir_all(store.persistence.layout().session_dir(&deleted).unwrap()).unwrap();
    let after_delete = store.ledger().report(june, &chrono::Utc).unwrap();
    close(after_delete.total.cost(), 3.0);
    assert!(
        after_delete
            .conversations
            .iter()
            .all(|c| c.session_id != deleted)
    );

    // Without its index the ledger rebuilds it from the usage files.
    let index_path = store
        .persistence
        .layout()
        .sessions_dir()
        .join("usage-index.json");
    std::fs::write(&index_path, "not json").unwrap();
    let rebuilt = store.ledger().report(june, &chrono::Utc).unwrap();
    close(rebuilt.total.cost(), 3.0);
    assert_eq!(rebuilt.conversations.len(), 1);
}

#[test]
fn totals_split_by_kind_of_token_and_leave_out_hidden_kinds() {
    let at = utc(2026, 7, 1, 10, 0);
    let mut reported = usage(100, 0, 0, 0);
    reported.cost = Some(0.5);
    let index = index_with(&[
        // Configured: $3 input, $1.50 output, $0.60 cache reads, $1.50
        // cache writes.
        (
            "a",
            at,
            SONNET,
            UsageSource::Agent,
            usage(1_000_000, 100_000, 2_000_000, 400_000),
        ),
        ("a", at, SONNET, UsageSource::Agent, reported),
        ("a", at, LOCAL, UsageSource::Agent, usage(10, 20, 30, 40)),
    ]);
    let day = CostPeriod::containing(PeriodKind::Day, date(2026, 7, 1));
    let total = report::build_report(&index, day, &chrono::Utc).total;
    let expected = [3.0, 1.5, 0.6, 1.5];
    for (cost, expected) in total.configured_by_kind.iter().zip(expected) {
        close(*cost, expected);
    }
    assert_eq!(total.uncosted_by_kind, [10, 20, 30, 40]);

    let without_output = TokenKinds::ALL.toggled(TokenKind::Output);
    let only = total.only(without_output);
    assert_eq!(only.output, 0);
    assert_eq!(only.tokens(), total.tokens() - 100_020);
    close(only.configured_cost, 5.1);
    // A reported cost has no split and stays whole.
    close(only.reported_cost, 0.5);
    assert_eq!(only.uncosted_tokens, 80);

    // The last kind stays on.
    let input_only = TokenKinds::ALL
        .toggled(TokenKind::Output)
        .toggled(TokenKind::CacheRead)
        .toggled(TokenKind::CacheWrite);
    assert_eq!(input_only.toggled(TokenKind::Input), input_only);
}
