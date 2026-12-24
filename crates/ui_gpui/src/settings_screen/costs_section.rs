//! Costs settings section: the tokens the sessions' LLM requests (and voice
//! mode) used in a day, week or month, with their cost where the provider
//! reported one or the model has configured prices, as a bar chart and a
//! table of the conversations that contributed. Read through
//! `SessionService::cost_report`.

use crate::Gpui;
use code_assistant_core::usage::{
    ConversationCost, CostPeriod, CostReport, CostSlice, PeriodKind, UsageOwner, UsageTotals,
};
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Selectable, Sizable};
use gpui_kit::{
    App, Context, EventEmitter, FocusHandle, Focusable, SharedString, Task, div, prelude::*, px,
};
use std::collections::HashMap;

/// Height of the tallest bar.
const CHART_HEIGHT: f32 = 96.;

/// Which column orders the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortColumn {
    Cost,
    Tokens,
    Name,
}

#[derive(Clone, Debug)]
pub enum CostsSectionEvent {
    /// Open this conversation (the settings screen closes).
    OpenSession(String),
}

pub struct CostsSection {
    focus_handle: FocusHandle,
    period: CostPeriod,
    report: Option<CostReport>,
    error: Option<SharedString>,
    sort: SortColumn,
    descending: bool,
    /// Display names of model keys.
    model_names: HashMap<String, String>,
    load: Option<Task<()>>,
}

impl EventEmitter<CostsSectionEvent> for CostsSection {}

fn today() -> chrono::NaiveDate {
    chrono::Local::now().date_naive()
}

impl CostsSection {
    pub fn new(_window: &mut gpui_kit::Window, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            period: CostPeriod::containing(PeriodKind::Month, today()),
            report: None,
            error: None,
            sort: SortColumn::Tokens,
            descending: true,
            model_names: HashMap::new(),
            load: None,
        }
    }

    /// Read the report of the shown period again.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.model_names = load_model_names();
        let Some(service) = cx
            .try_global::<Gpui>()
            .and_then(|gpui| gpui.session_service())
        else {
            self.error = Some("The session service is not running.".into());
            cx.notify();
            return;
        };
        let period = self.period;
        self.load = Some(cx.spawn(async move |this, cx| {
            let result = service.cost_report(period).await;
            this.update(cx, |this, cx| {
                // A newer period was asked for meanwhile.
                if this.period != period {
                    return;
                }
                match result {
                    Ok(report) => {
                        this.report = Some(report);
                        this.error = None;
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                this.load = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn show_period(&mut self, period: CostPeriod, cx: &mut Context<Self>) {
        if period != self.period {
            self.period = period;
            self.reload(cx);
        }
    }

    pub fn set_kind(&mut self, kind: PeriodKind, cx: &mut Context<Self>) {
        // From the current period, go to the one holding today if it is
        // inside, else to the one holding the current period's start.
        let anchor = if self.period.contains(today()) {
            today()
        } else {
            self.period.start
        };
        self.show_period(CostPeriod::containing(kind, anchor), cx);
    }

    pub fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let period = match forward {
            true => self.period.next(),
            false => self.period.previous(),
        };
        self.show_period(period, cx);
    }

    pub fn sort_by(&mut self, column: SortColumn, cx: &mut Context<Self>) {
        if self.sort == column {
            self.descending = !self.descending;
        } else {
            self.sort = column;
            self.descending = column != SortColumn::Name;
        }
        cx.notify();
    }

    /// The conversations in table order.
    pub fn rows(&self) -> Vec<&ConversationCost> {
        let Some(report) = &self.report else {
            return Vec::new();
        };
        let mut rows: Vec<&ConversationCost> = report.conversations.iter().collect();
        rows.sort_by(|a, b| {
            let order = match self.sort {
                SortColumn::Cost => a
                    .totals
                    .cost()
                    .total_cmp(&b.totals.cost())
                    .then_with(|| a.totals.tokens().cmp(&b.totals.tokens())),
                SortColumn::Tokens => a.totals.tokens().cmp(&b.totals.tokens()),
                SortColumn::Name => display_name(a)
                    .to_lowercase()
                    .cmp(&display_name(b).to_lowercase()),
            };
            if self.descending {
                order.reverse()
            } else {
                order
            }
        });
        rows
    }

    fn model_label(&self, key: &str) -> String {
        self.model_names
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.split_once('/').map_or(key, |(_, id)| id).to_string())
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let kind = self.period.kind;
        let is_current = self.period.contains(today());
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                ButtonGroup::new("costs-period-kind")
                    .small()
                    .outline()
                    .child(
                        Button::new("costs-kind-day")
                            .label("Day")
                            .selected(kind == PeriodKind::Day),
                    )
                    .child(
                        Button::new("costs-kind-week")
                            .label("Week")
                            .selected(kind == PeriodKind::Week),
                    )
                    .child(
                        Button::new("costs-kind-month")
                            .label("Month")
                            .selected(kind == PeriodKind::Month),
                    )
                    .on_click(cx.listener(|this, clicked: &Vec<usize>, _, cx| {
                        let kind = match clicked.first() {
                            Some(0) => PeriodKind::Day,
                            Some(1) => PeriodKind::Week,
                            _ => PeriodKind::Month,
                        };
                        this.set_kind(kind, cx);
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .min_w_0()
                    .child(
                        Button::new("costs-previous")
                            .ghost()
                            .small()
                            .icon(Icon::default().path("icons/chevron_left.svg"))
                            .tooltip("Previous")
                            .on_click(cx.listener(|this, _, _, cx| this.step(false, cx))),
                    )
                    .child(
                        div()
                            .min_w(px(160.))
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_center()
                            .truncate()
                            .text_color(cx.theme().foreground)
                            .child(period_label(&self.period)),
                    )
                    .child(
                        Button::new("costs-next")
                            .ghost()
                            .small()
                            .icon(Icon::default().path("icons/chevron_right.svg"))
                            .tooltip("Next")
                            .disabled(is_current)
                            .on_click(cx.listener(|this, _, _, cx| this.step(true, cx))),
                    )
                    .child(
                        Button::new("costs-today")
                            .ghost()
                            .small()
                            .label("Today")
                            .disabled(is_current)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let period = CostPeriod::containing(this.period.kind, today());
                                this.show_period(period, cx);
                            })),
                    ),
            )
    }

    fn render_summary(&self, report: &CostReport, cx: &mut Context<Self>) -> impl IntoElement {
        let total = &report.total;
        let theme = cx.theme();
        let stat = |label: &'static str, value: String| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .text_lg()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .truncate()
                        .child(value),
                )
        };
        let notes: Vec<String> = cost_breakdown(total)
            .into_iter()
            .chain(
                (total.configured_cost > 0.0)
                    .then(|| format!("{CONFIGURED_MARK} computed from configured prices")),
            )
            .collect();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .px_4()
            .py_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .child(
                div()
                    .flex()
                    .gap_6()
                    .child(stat("Tokens", format_tokens(total.tokens())))
                    .when(total.has_cost(), |stats| {
                        stats.child(stat("Cost", format_totals_cost(total)))
                    })
                    .child(stat("Requests", format_count(total.requests)))
                    .child(stat(
                        "Conversations",
                        format_count(report.conversations.len() as u64),
                    )),
            )
            .children(notes.into_iter().map(|note| {
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(note)
            }))
            .child(self.render_chart(&report.slices, report.period.kind, cx))
    }

    fn render_chart(
        &self,
        slices: &[CostSlice],
        kind: PeriodKind,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // Bars show tokens: only they are known for every request.
        let value = |totals: &UsageTotals| totals.tokens() as f64;
        let max = slices
            .iter()
            .map(|slice| value(&slice.totals))
            .fold(0.0, f64::max);
        let theme = cx.theme();
        let bar_color = theme.primary;
        let empty_color = theme.border;
        let label_every = match kind {
            PeriodKind::Day => 6,
            PeriodKind::Week => 1,
            PeriodKind::Month => 7,
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pt_2()
            .child(
                div()
                    .h(px(CHART_HEIGHT))
                    .flex()
                    .items_end()
                    .gap(px(2.))
                    .children(slices.iter().enumerate().map(|(i, slice)| {
                        let share = if max > 0.0 {
                            value(&slice.totals) / max
                        } else {
                            0.0
                        };
                        let height = (share * f64::from(CHART_HEIGHT)) as f32;
                        let mut tooltip = format!(
                            "{}: {} tokens",
                            slice_label(slice, kind),
                            format_tokens(slice.totals.tokens())
                        );
                        if let Some(cost) = cost_breakdown(&slice.totals) {
                            tooltip.push_str(" · ");
                            tooltip.push_str(&cost);
                        }
                        div()
                            .id(SharedString::from(format!("costs-bar-{i}")))
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .items_end()
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            })
                            .child(
                                div()
                                    .w_full()
                                    .rounded_sm()
                                    .when(height >= 1.0, |bar| bar.h(px(height)).bg(bar_color))
                                    .when(height < 1.0, |bar| bar.h(px(1.)).bg(empty_color)),
                            )
                    })),
            )
            .child(
                div()
                    .flex()
                    .gap(px(2.))
                    .children(slices.iter().enumerate().map(|(i, slice)| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .when(i % label_every == 0, |label| {
                                label.child(short_slice_label(slice, kind))
                            })
                    })),
            )
    }

    fn render_header_cell(
        &self,
        id: &'static str,
        label: &'static str,
        column: Option<SortColumn>,
        width: Option<f32>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = column.is_some() && column == Some(self.sort);
        let arrow = match (active, self.descending) {
            (true, true) => " ↓",
            (true, false) => " ↑",
            _ => "",
        };
        let cell = div()
            .id(id)
            .text_xs()
            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
            .text_color(if active {
                cx.theme().foreground
            } else {
                cx.theme().muted_foreground
            })
            .truncate()
            .child(format!("{label}{arrow}"));
        let cell = match width {
            Some(width) => cell.flex_none().w(px(width)).text_right(),
            None => cell.flex_1().min_w_0(),
        };
        match column {
            Some(column) => cell
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| this.sort_by(column, cx)))
                .into_any_element(),
            None => cell.into_any_element(),
        }
    }

    fn render_table(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.rows();
        let theme = cx.theme().clone();
        let number = |text: String, width: f32| {
            div()
                .flex_none()
                .w(px(width))
                .text_right()
                .text_sm()
                .truncate()
                .child(text)
        };
        let header = div()
            .flex()
            .items_center()
            .gap_3()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(self.render_header_cell(
                "costs-col-name",
                "Conversation",
                Some(SortColumn::Name),
                None,
                cx,
            ))
            .child(self.render_header_cell("costs-col-models", "Models", None, Some(130.), cx))
            .child(self.render_header_cell("costs-col-input", "Input", None, Some(64.), cx))
            .child(self.render_header_cell("costs-col-output", "Output", None, Some(64.), cx))
            .child(self.render_header_cell("costs-col-cache", "Cache r/w", None, Some(96.), cx))
            .child(self.render_header_cell(
                "costs-col-tokens",
                "Tokens",
                Some(SortColumn::Tokens),
                Some(64.),
                cx,
            ))
            .child(self.render_header_cell(
                "costs-col-cost",
                "Cost",
                Some(SortColumn::Cost),
                Some(72.),
                cx,
            ))
            .child(self.render_header_cell("costs-col-share", "Share", None, Some(48.), cx));

        let body = rows.into_iter().enumerate().map(|(i, row)| {
            let models = row
                .models
                .iter()
                .map(|model| self.model_label(&model.model))
                .collect::<Vec<_>>()
                .join(", ");
            let mut details = Vec::new();
            if !row.project.is_empty() {
                details.push(row.project.clone());
            }
            if row.owner == UsageOwner::Voice {
                details.push("voice mode, in no conversation".into());
            }
            let part = |label: &str, totals: &UsageTotals| {
                let mut text = format!("{label} {} tokens", format_tokens(totals.tokens()));
                if totals.has_cost() {
                    text.push_str(&format!(" {}", format_totals_cost(totals)));
                }
                text
            };
            if row.sub_agents.requests > 0 {
                details.push(part("sub-agents", &row.sub_agents));
            }
            if row.reviewer.requests > 0 {
                details.push(part("reviewer", &row.reviewer));
            }
            let session_id = row.session_id.clone();
            let openable = row.owner == UsageOwner::Session;
            let cost_tooltip = cost_breakdown(&row.totals);
            div()
                .id(SharedString::from(format!("costs-row-{i}")))
                .debug_selector(move || format!("costs-row-{i}"))
                .flex()
                .items_center()
                .gap_3()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(theme.border)
                .text_color(theme.foreground)
                .when(openable, |row| {
                    row.cursor_pointer()
                        .hover(|style| style.bg(theme.muted))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(CostsSectionEvent::OpenSession(session_id.clone()));
                        }))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_sm()
                                .truncate()
                                .child(crate::shared::text::single_line(&display_name(row))),
                        )
                        .when(!details.is_empty(), |cell| {
                            cell.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(details.join(" · ")),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .w(px(130.))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .text_right()
                        .truncate()
                        .child(models),
                )
                .child(number(format_tokens(row.totals.input), 64.))
                .child(number(format_tokens(row.totals.output), 64.))
                .child(number(
                    format!(
                        "{} / {}",
                        format_tokens(row.totals.cache_read),
                        format_tokens(row.totals.cache_write)
                    ),
                    96.,
                ))
                .child(number(format_tokens(row.totals.tokens()), 64.))
                .child(
                    number(format_totals_cost(&row.totals), 72.)
                        .id(SharedString::from(format!("costs-cost-{i}")))
                        .when_some(cost_tooltip, |cell, text| {
                            cell.tooltip(move |window, cx| {
                                Tooltip::new(text.clone()).build(window, cx)
                            })
                        }),
                )
                .child(number(format_share(row), 48.))
        });

        div()
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .child(header)
            .children(body)
    }
}

/// Marks a cost computed from configured prices, not reported by the API.
const CONFIGURED_MARK: &str = "*";

/// What a cost covers, when there is one: "$1.23 reported · $0.40
/// configured · 40% of tokens without cost", leaving out the parts that are
/// zero.
pub fn cost_breakdown(totals: &UsageTotals) -> Option<String> {
    if !totals.has_cost() {
        return None;
    }
    let mut parts = Vec::new();
    if totals.reported_cost > 0.0 || totals.configured_cost == 0.0 {
        parts.push(format!("{} reported", format_cost(totals.reported_cost)));
    }
    if totals.configured_cost > 0.0 {
        parts.push(format!(
            "{} from configured prices",
            format_cost(totals.configured_cost)
        ));
    }
    if totals.uncosted_tokens > 0 {
        parts.push(format!(
            "{} of tokens without cost",
            format_percent(totals.uncosted_share())
        ));
    }
    Some(parts.join(" · "))
}

/// The conversation's title, or a stand-in for untitled ones.
fn display_name(row: &ConversationCost) -> String {
    if row.name.trim().is_empty() {
        "Untitled conversation".to_string()
    } else {
        row.name.clone()
    }
}

fn load_model_names() -> HashMap<String, String> {
    let Ok(config) = llm::provider_config::ConfigurationSystem::load() else {
        return HashMap::new();
    };
    config
        .models
        .keys()
        .map(|key| (key.clone(), config.display_name(key)))
        .collect()
}

/// "$12.34", "<$0.01" for a little.
pub fn format_cost(cost: f64) -> String {
    if cost <= 0.0 {
        "$0.00".to_string()
    } else if cost < 0.01 {
        "<$0.01".to_string()
    } else if cost < 1000.0 {
        format!("${cost:.2}")
    } else {
        format!("${}", group_thousands(cost.round() as u64))
    }
}

/// The known cost of `totals`: "—" when none of its requests had one, with
/// [`CONFIGURED_MARK`] when part of it comes from configured prices and "+"
/// when some of its tokens have no cost.
pub fn format_totals_cost(totals: &UsageTotals) -> String {
    if !totals.has_cost() {
        return "—".to_string();
    }
    let mut text = format_cost(totals.cost());
    if totals.configured_cost > 0.0 {
        text.push_str(CONFIGURED_MARK);
    }
    if totals.uncosted_tokens > 0 {
        text.push('+');
    }
    text
}

/// The row's share of the period's tokens.
fn format_share(row: &ConversationCost) -> String {
    format_percent(row.share)
}

/// "40%", "<1%" for a little.
fn format_percent(share: f64) -> String {
    let percent = share * 100.0;
    if percent > 0.0 && percent < 1.0 {
        "<1%".to_string()
    } else {
        format!("{percent:.0}%")
    }
}

/// "950", "12.3k", "4.5M", "1.2B".
pub fn format_tokens(tokens: u64) -> String {
    let scaled = |divisor: f64, unit: &str| {
        let value = tokens as f64 / divisor;
        if value < 10.0 {
            format!("{value:.1}{unit}")
        } else {
            format!("{value:.0}{unit}")
        }
    };
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..1_000_000 => scaled(1e3, "k"),
        1_000_000..1_000_000_000 => scaled(1e6, "M"),
        _ => scaled(1e9, "B"),
    }
}

fn format_count(count: u64) -> String {
    group_thousands(count)
}

fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// "Thu, Dec 24, 2026", "Dec 21 – 27, 2026", "December 2026".
pub fn period_label(period: &CostPeriod) -> String {
    let start = period.start;
    match period.kind {
        PeriodKind::Day => start.format("%a, %b %-d, %Y").to_string(),
        PeriodKind::Week => {
            let last = period.end().pred_opt().unwrap_or(start);
            if start.format("%Y%m").to_string() == last.format("%Y%m").to_string() {
                format!("{} – {}", start.format("%b %-d"), last.format("%-d, %Y"))
            } else if start.format("%Y").to_string() == last.format("%Y").to_string() {
                format!("{} – {}", start.format("%b %-d"), last.format("%b %-d, %Y"))
            } else {
                format!(
                    "{} – {}",
                    start.format("%b %-d, %Y"),
                    last.format("%b %-d, %Y")
                )
            }
        }
        PeriodKind::Month => start.format("%B %Y").to_string(),
    }
}

fn slice_label(slice: &CostSlice, kind: PeriodKind) -> String {
    match kind {
        PeriodKind::Day => slice.start.format("%H:00").to_string(),
        PeriodKind::Week | PeriodKind::Month => slice.start.format("%a, %b %-d").to_string(),
    }
}

fn short_slice_label(slice: &CostSlice, kind: PeriodKind) -> String {
    match kind {
        PeriodKind::Day => slice.start.format("%H").to_string(),
        PeriodKind::Week => slice.start.format("%a").to_string(),
        PeriodKind::Month => slice.start.format("%-d").to_string(),
    }
}

impl Focusable for CostsSection {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CostsSection {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let content = match (&self.report, &self.error) {
            (_, Some(error)) => div()
                .text_sm()
                .text_color(theme.danger)
                .child(error.clone())
                .into_any_element(),
            (None, None) => div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Reading usage…")
                .into_any_element(),
            (Some(report), None) => {
                let report = report.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(self.render_summary(&report, cx))
                    .child(if report.conversations.is_empty() {
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("No requests in this period.")
                            .into_any_element()
                    } else {
                        self.render_table(cx).into_any_element()
                    })
                    .into_any_element()
            }
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .max_w(px(900.))
            .mx_auto()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child("COSTS"),
            )
            .child(div().text_xs().text_color(theme.muted_foreground).child(
                "Tokens of every request the conversations, their sub-agents, the \
                         auto-mode reviewer and voice mode sent. A cost shows where the \
                         provider reported one, or where the model has prices set in \
                         model-selection.json (marked *).",
            ))
            .child(self.render_toolbar(cx))
            .child(content)
            .when(self.load.is_some() && self.report.is_some(), |section| {
                section.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Updating…"),
                )
            })
    }
}

#[cfg(test)]
mod tests;
