use super::*;
use crate::test_support::{MockStores, TestCore};
use code_assistant_core::usage::UsageSource;
use gpui_kit::component::Root;
use gpui_kit::{AppContext, Entity, TestAppContext, VisualTestContext};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// The Costs section in a test window, in front of a real session core.
struct CostsTest {
    cx: VisualTestContext,
    section: Entity<CostsSection>,
    core: TestCore,
    _gpui: Gpui,
}

impl CostsTest {
    fn new(cx: &mut TestAppContext) -> Self {
        cx.executor().allow_parking();
        let core = TestCore::new(Arc::new(|_| anyhow::bail!("no requests in this test")));
        let gpui = Gpui::new(MockStores::default().stores());
        gpui.set_session_service(core.service.clone());
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            gpui.install(cx);
        });
        let section = Rc::new(RefCell::new(None));
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| CostsSection::new(window, cx));
            *section.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let section = section.take().expect("section built with the window");
        Self {
            cx: VisualTestContext::from_window(window.into(), cx),
            section,
            core,
            _gpui: gpui,
        }
    }

    fn update<R>(
        &mut self,
        f: impl FnOnce(&mut CostsSection, &mut Context<CostsSection>) -> R,
    ) -> R {
        self.section.update(&mut self.cx, f)
    }

    fn read<R>(&mut self, f: impl FnOnce(&CostsSection) -> R) -> R {
        self.cx.update(|_, cx| f(self.section.read(cx)))
    }

    /// Render until the section holds a report of `period` that `check`
    /// accepts.
    fn wait_for_report(&mut self, what: &str, check: impl Fn(&CostReport) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            self.cx.run_until_parked();
            self.cx.update(|window, _| window.refresh());
            self.cx.run_until_parked();
            let done = self.read(|section| {
                section.load.is_none()
                    && section
                        .report
                        .as_ref()
                        .is_some_and(|report| report.period == section.period && check(report))
            });
            if done {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

fn usage(input: u32, output: u32) -> llm::Usage {
    llm::Usage {
        input_tokens: input,
        output_tokens: output,
        ..llm::Usage::zero()
    }
}

#[gpui_kit::test]
fn lists_the_conversations_of_the_period_by_tokens(cx: &mut TestAppContext) {
    let mut test = CostsTest::new(cx);
    let small = test.core.create_session();
    let large = test.core.create_session();
    let ledger = test.core.usage().clone();
    // 1M tokens at configured prices ($1) for the first; for the second a
    // sub-agent's 1M through a provider that reported $0.25, and 2M of a
    // model without a cost.
    ledger.record(
        &small,
        UsageSource::Agent,
        "test/model",
        &usage(1_000_000, 0),
    );
    ledger.record(
        &large,
        UsageSource::SubAgent,
        "openrouter/model",
        &llm::Usage {
            cost: Some(0.25),
            ..usage(0, 1_000_000)
        },
    );
    ledger.record(
        &large,
        UsageSource::Agent,
        "local/model",
        &usage(2_000_000, 0),
    );
    // Voice mode, in no conversation.
    ledger.record_voice("openai/gpt-realtime", &usage(500, 500));

    test.update(|section, cx| section.reload(cx));
    test.wait_for_report("both conversations and voice", |report| {
        report.conversations.len() == 3
    });

    let (total, order) = test.read(|section| {
        let report = section.report.as_ref().unwrap();
        let order: Vec<String> = section.rows().iter().map(|row| row.name.clone()).collect();
        (report.total.clone(), order)
    });
    assert_eq!(total.tokens(), 4_001_000);
    assert!((total.reported_cost - 0.25).abs() < 1e-9);
    assert!((total.configured_cost - 1.0).abs() < 1e-9);
    assert_eq!(total.uncosted_tokens, 2_001_000);
    assert_eq!(order.last().map(String::as_str), Some("Voice"));
    let ids: Vec<String> = test.read(|section| {
        section.rows()[..2]
            .iter()
            .map(|row| row.session_id.clone())
            .collect()
    });
    assert_eq!(ids, [large.clone(), small.clone()]);
    assert_eq!(format_totals_cost(&total), "$1.25*+");
    assert_eq!(
        cost_breakdown(&total).unwrap(),
        "$0.25 reported · $1.00 from configured prices · 50% of tokens without cost"
    );
    let sub_agents = test.read(|section| section.rows()[0].sub_agents.reported_cost);
    assert!((sub_agents - 0.25).abs() < 1e-9);

    // Sorted by cost, the configured $1 comes before the reported $0.25.
    test.update(|section, cx| section.sort_by(SortColumn::Cost, cx));
    let ids: Vec<String> = test.read(|section| {
        section.rows()[..2]
            .iter()
            .map(|row| row.session_id.clone())
            .collect()
    });
    assert_eq!(ids, [small.clone(), large.clone()]);

    // Today holds all; yesterday holds none.
    test.update(|section, cx| section.set_kind(PeriodKind::Day, cx));
    test.wait_for_report("today", |report| report.conversations.len() == 3);
    assert_eq!(test.read(|section| section.period.start), today());
    test.update(|section, cx| section.step(false, cx));
    test.wait_for_report("yesterday", |report| report.conversations.is_empty());
    assert_eq!(
        test.read(|section| section.report.as_ref().unwrap().total.requests),
        0
    );
}

/// Two conversations today: one in tokens only, one with configured
/// prices; the costed one has fewer tokens.
fn tokens_and_costs(test: &mut CostsTest) -> (String, String) {
    let tokens_only = test.core.create_session();
    let costed = test.core.create_session();
    let ledger = test.core.usage().clone();
    ledger.record(
        &tokens_only,
        UsageSource::Agent,
        "local/model",
        &usage(3_000_000, 0),
    );
    // $1 input + $2 output at the configured prices.
    ledger.record(
        &costed,
        UsageSource::Agent,
        "test/model",
        &usage(1_000_000, 200_000),
    );
    test.update(|section, cx| {
        section.set_kind(PeriodKind::Day, cx);
        section.reload(cx);
    });
    test.wait_for_report("both conversations", |report| {
        report.conversations.len() == 2
    });
    (tokens_only, costed)
}

fn bar_total(section: &CostsSection) -> f64 {
    section
        .bar_segments()
        .iter()
        .flatten()
        .map(|(_, value)| value)
        .sum()
}

fn row_ids(section: &CostsSection) -> Vec<String> {
    section
        .rows()
        .iter()
        .map(|row| row.session_id.clone())
        .collect()
}

#[gpui_kit::test]
fn the_toggle_switches_bars_total_and_order_to_cost(cx: &mut TestAppContext) {
    let mut test = CostsTest::new(cx);
    let (tokens_only, costed) = tokens_and_costs(&mut test);

    assert_eq!(test.read(|s| s.headline()).unwrap(), "4.2M");
    assert!((test.read(bar_total) - 4_200_000.0).abs() < 1e-6);
    assert_eq!(test.read(row_ids), [tokens_only.clone(), costed.clone()]);

    test.update(|section, cx| section.set_mode(ViewMode::Cost, cx));
    // The partial total keeps its markers and its note.
    assert_eq!(test.read(|s| s.headline()).unwrap(), "$3.00*+");
    assert!((test.read(bar_total) - 3.0).abs() < 1e-9);
    // Rows without a cost come last, in either direction.
    assert_eq!(test.read(row_ids), [costed.clone(), tokens_only.clone()]);
    test.update(|section, cx| section.sort_by(SortColumn::Cost, cx));
    assert_eq!(test.read(row_ids), [costed.clone(), tokens_only.clone()]);

    // The mode is kept when the settings are opened again.
    test.update(|section, cx| section.reload(cx));
    test.wait_for_report("the same day", |report| report.conversations.len() == 2);
    assert_eq!(test.read(|s| s.mode), ViewMode::Cost);

    test.update(|section, cx| section.set_mode(ViewMode::Tokens, cx));
    assert_eq!(test.read(|s| s.headline()).unwrap(), "4.2M");
    assert_eq!(test.read(row_ids), [tokens_only, costed]);
}

#[gpui_kit::test]
fn hiding_a_kind_of_token_leaves_it_out_of_bars_and_totals(cx: &mut TestAppContext) {
    let mut test = CostsTest::new(cx);
    let (_tokens_only, costed) = tokens_and_costs(&mut test);
    let kinds_in_bars = |section: &CostsSection| {
        let mut kinds: Vec<Segment> = section
            .bar_segments()
            .iter()
            .flatten()
            .filter(|(_, value)| *value > 0.0)
            .map(|(segment, _)| *segment)
            .collect();
        kinds.dedup();
        kinds
    };
    assert_eq!(
        test.read(kinds_in_bars),
        [
            Segment::Kind(TokenKind::Input),
            Segment::Kind(TokenKind::Output)
        ]
    );

    // A click on the legend's "Output" hides it.
    test.cx.run_until_parked();
    test.cx.update(|window, _| window.refresh());
    test.cx.run_until_parked();
    let output = test
        .cx
        .debug_bounds("costs-legend-1")
        .expect("the legend is drawn");
    test.cx
        .simulate_click(output.center(), gpui_kit::Modifiers::none());
    assert!(!test.read(|s| s.kinds.contains(TokenKind::Output)));
    assert_eq!(test.read(|s| s.headline()).unwrap(), "4.0M");
    assert_eq!(test.read(kinds_in_bars), [Segment::Kind(TokenKind::Input)]);
    let row = test.read(|s| {
        let row = s
            .rows()
            .into_iter()
            .find(|r| r.session_id == costed)
            .unwrap();
        s.shown(&row.totals)
    });
    assert_eq!(row.tokens(), 1_000_000);

    // In cost mode the hidden output's $2 is left out, too.
    test.update(|section, cx| section.set_mode(ViewMode::Cost, cx));
    assert_eq!(test.read(|s| s.headline()).unwrap(), "$1.00*+");
    assert!((test.read(bar_total) - 1.0).abs() < 1e-9);

    // The last kind shown stays on.
    test.update(|section, cx| {
        section.toggle_kind(TokenKind::CacheRead, cx);
        section.toggle_kind(TokenKind::CacheWrite, cx);
        section.toggle_kind(TokenKind::Input, cx);
    });
    assert!(test.read(|s| s.kinds.contains(TokenKind::Input)));
}

#[gpui_kit::test]
fn opening_a_row_asks_to_open_its_conversation(cx: &mut TestAppContext) {
    let mut test = CostsTest::new(cx);
    let id = test.core.create_session();
    test.core
        .usage()
        .record(&id, UsageSource::Agent, "test/model", &usage(10, 10));
    test.update(|section, cx| section.reload(cx));
    test.wait_for_report("the conversation", |report| report.conversations.len() == 1);

    let opened = Rc::new(RefCell::new(Vec::new()));
    let seen = opened.clone();
    let section = test.section.clone();
    let _subscription = test.cx.update(|_, cx| {
        cx.subscribe(&section, move |_, event: &CostsSectionEvent, _| {
            let CostsSectionEvent::OpenSession(id) = event;
            seen.borrow_mut().push(id.clone());
        })
    });
    let row = test
        .cx
        .debug_bounds("costs-row-0")
        .expect("the row is drawn");
    test.cx
        .simulate_click(row.center(), gpui_kit::Modifiers::none());
    assert_eq!(*opened.borrow(), [id]);
}

#[test]
fn amounts_are_short_and_readable() {
    assert_eq!(format_tokens(950), "950");
    assert_eq!(format_tokens(12_345), "12k");
    assert_eq!(format_tokens(4_500_000), "4.5M");
    assert_eq!(format_tokens(1_200_000_000), "1.2B");
    assert_eq!(format_cost(0.004), "<$0.01");
    assert_eq!(format_cost(12.345), "$12.35");
    assert_eq!(format_cost(12_345.6), "$12,346");
    let tokens_only = UsageTotals {
        requests: 2,
        input: 100,
        uncosted_tokens: 100,
        ..Default::default()
    };
    assert_eq!(format_totals_cost(&tokens_only), "—");
    assert_eq!(cost_breakdown(&tokens_only), None);
    let reported = UsageTotals {
        requests: 1,
        costed_requests: 1,
        reported_cost: 1.0,
        ..Default::default()
    };
    assert_eq!(format_totals_cost(&reported), "$1.00");
    assert_eq!(cost_breakdown(&reported).unwrap(), "$1.00 reported");
    let configured = UsageTotals {
        configured_cost: 2.0,
        reported_cost: 0.0,
        ..reported
    };
    assert_eq!(format_totals_cost(&configured), "$2.00*");
    assert_eq!(
        cost_breakdown(&configured).unwrap(),
        "$2.00 from configured prices"
    );
}

#[test]
fn periods_are_labelled_by_their_days() {
    let date = |m, d| chrono::NaiveDate::from_ymd_opt(2026, m, d).unwrap();
    let day = CostPeriod::containing(PeriodKind::Day, date(12, 24));
    assert_eq!(period_label(&day), "Thu, Dec 24, 2026");
    let week = CostPeriod::containing(PeriodKind::Week, date(12, 24));
    assert_eq!(period_label(&week), "Dec 21 – 27, 2026");
    let across = CostPeriod::containing(PeriodKind::Week, date(12, 1));
    assert_eq!(period_label(&across), "Nov 30 – Dec 6, 2026");
    let month = CostPeriod::containing(PeriodKind::Month, date(12, 24));
    assert_eq!(period_label(&month), "December 2026");
}
