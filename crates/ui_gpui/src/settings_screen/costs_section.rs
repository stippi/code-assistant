//! Costs settings section: the tokens the sessions' LLM requests (and voice
//! mode) used in a day, week or month, with their cost where the provider
//! reported one or the model has configured prices, as a bar chart and a
//! table of the conversations that contributed. Read through
//! `SessionService::cost_report`.

use crate::Gpui;
use code_assistant_core::usage::{
    ConversationCost, CostPeriod, CostReport, CostSlice, PeriodKind, TokenKind, TokenKinds,
    UsageOwner, UsageTotals,
};
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Selectable, Sizable};
use gpui_kit::{
    App, Context, EventEmitter, FocusHandle, Focusable, Hsla, SharedString, Task, div, prelude::*,
    px,
};
use std::collections::HashMap;

/// Height of the tallest bar.
const CHART_HEIGHT: f32 = 96.;

/// What the chart, the totals and the table count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Tokens,
    /// The known cost; requests without one count as nothing.
    Cost,
}

/// One part of a stacked bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Segment {
    /// The tokens of a kind, or their configured cost.
    Kind(TokenKind),
    /// Reported costs, which the provider does not split by kind.
    Reported,
}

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
    /// Tokens or cost; kept while the app runs (the section lives as long
    /// as the settings screen).
    mode: ViewMode,
    /// The kinds of token shown, likewise kept.
    kinds: TokenKinds,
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
            mode: ViewMode::Tokens,
            kinds: TokenKinds::ALL,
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

    /// Show token counts or money.
    pub fn set_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        if self.mode != mode {
            self.mode = mode;
            self.sort = match mode {
                ViewMode::Tokens => SortColumn::Tokens,
                ViewMode::Cost => SortColumn::Cost,
            };
            self.descending = true;
        }
        cx.notify();
    }

    /// Switch a kind of token on or off in the chart, totals and table; the
    /// last kind stays on.
    pub fn toggle_kind(&mut self, kind: TokenKind, cx: &mut Context<Self>) {
        self.kinds = self.kinds.toggled(kind);
        cx.notify();
    }

    /// `totals` with the hidden kinds of token left out.
    fn shown(&self, totals: &UsageTotals) -> UsageTotals {
        totals.only(self.kinds)
    }

    /// What the view counts of `totals`: tokens or known cost.
    fn metric(&self, totals: &UsageTotals) -> f64 {
        let shown = self.shown(totals);
        match self.mode {
            ViewMode::Tokens => shown.tokens() as f64,
            ViewMode::Cost => shown.cost(),
        }
    }

    /// The row's share of the period, in what the view counts.
    fn share(&self, row: &ConversationCost) -> f64 {
        let Some(report) = &self.report else {
            return 0.0;
        };
        match self.metric(&report.total) {
            total if total > 0.0 => self.metric(&row.totals) / total,
            _ => 0.0,
        }
    }

    /// The parts of a stacked bar for `totals`: the shown kinds of token
    /// (their tokens, or their configured cost), and in cost mode the
    /// reported cost, which has no split by kind.
    pub fn segments(&self, totals: &UsageTotals) -> Vec<(Segment, f64)> {
        let mut segments: Vec<(Segment, f64)> = TokenKind::ALL
            .into_iter()
            .filter(|kind| self.kinds.contains(*kind))
            .map(|kind| {
                let value = match self.mode {
                    ViewMode::Tokens => totals.tokens_of(kind) as f64,
                    ViewMode::Cost => totals.configured_by_kind[kind.index()],
                };
                (Segment::Kind(kind), value)
            })
            .collect();
        if self.mode == ViewMode::Cost && totals.reported_cost > 0.0 {
            segments.push((Segment::Reported, totals.reported_cost));
        }
        segments
    }

    /// The segments of every bar of the chart.
    #[cfg(test)]
    pub fn bar_segments(&self) -> Vec<Vec<(Segment, f64)>> {
        self.report.as_ref().map_or_else(Vec::new, |report| {
            report
                .slices
                .iter()
                .map(|slice| self.segments(&slice.totals))
                .collect()
        })
    }

    /// The headline figure of the period: its tokens or its cost.
    #[cfg(test)]
    pub fn headline(&self) -> Option<String> {
        let total = self.shown(&self.report.as_ref()?.total);
        Some(match self.mode {
            ViewMode::Tokens => format_tokens(total.tokens()),
            ViewMode::Cost => format_totals_cost(&total),
        })
    }

    /// The conversations in table order. Sorted by cost, those without any
    /// cost come last either way, by tokens.
    pub fn rows(&self) -> Vec<&ConversationCost> {
        let Some(report) = &self.report else {
            return Vec::new();
        };
        let mut rows: Vec<&ConversationCost> = report.conversations.iter().collect();
        rows.sort_by(|a, b| {
            let (shown_a, shown_b) = (self.shown(&a.totals), self.shown(&b.totals));
            let order = match self.sort {
                SortColumn::Cost => match (shown_a.has_cost(), shown_b.has_cost()) {
                    (true, false) => return std::cmp::Ordering::Less,
                    (false, true) => return std::cmp::Ordering::Greater,
                    (false, false) => return shown_b.tokens().cmp(&shown_a.tokens()),
                    (true, true) => shown_a
                        .cost()
                        .total_cmp(&shown_b.cost())
                        .then_with(|| shown_a.tokens().cmp(&shown_b.tokens())),
                },
                SortColumn::Tokens => shown_a.tokens().cmp(&shown_b.tokens()),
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
        let mode = self.mode;
        let is_current = self.period.contains(today());
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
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
                        ButtonGroup::new("costs-view-mode")
                            .small()
                            .outline()
                            .child(
                                Button::new("costs-mode-tokens")
                                    .label("Tokens")
                                    .selected(mode == ViewMode::Tokens),
                            )
                            .child(
                                Button::new("costs-mode-cost")
                                    .label("Cost")
                                    .selected(mode == ViewMode::Cost),
                            )
                            .on_click(cx.listener(|this, clicked: &Vec<usize>, _, cx| {
                                let mode = match clicked.first() {
                                    Some(1) => ViewMode::Cost,
                                    _ => ViewMode::Tokens,
                                };
                                this.set_mode(mode, cx);
                            })),
                    ),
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
        let total = self.shown(&report.total);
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
        let mut notes: Vec<String> = cost_breakdown(&total).into_iter().collect();
        if total.configured_cost > 0.0 {
            notes.push(format!("{CONFIGURED_MARK} computed from configured prices"));
        }
        if self.mode == ViewMode::Cost && !total.has_cost() {
            notes.push(
                "No request of this period has a cost: the provider reported none \
                 and its model has no prices configured."
                    .into(),
            );
        }
        let hidden: Vec<&str> = TokenKind::ALL
            .into_iter()
            .filter(|kind| !self.kinds.contains(*kind))
            .map(|kind| kind.label())
            .collect();
        if !hidden.is_empty() {
            notes.push(format!("Leaving out: {}.", hidden.join(", ")));
        }
        let tokens = stat("Tokens", format_tokens(total.tokens()));
        let cost = stat("Cost", format_totals_cost(&total));
        let stats = match self.mode {
            ViewMode::Tokens => div()
                .flex()
                .gap_6()
                .child(tokens)
                .when(total.has_cost(), |stats| stats.child(cost)),
            ViewMode::Cost => div().flex().gap_6().child(cost).child(tokens),
        };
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
                stats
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
            .child(self.render_legend(&report.total, cx))
    }

    /// The kinds of token, each switching itself on or off; in cost mode
    /// also the reported costs, which cannot be split.
    fn render_legend(&self, total: &UsageTotals, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let swatch = |color: Hsla, on: bool| {
            div()
                .flex_none()
                .size(px(10.))
                .rounded_sm()
                .border_1()
                .border_color(color)
                .when(on, |swatch| swatch.bg(color))
        };
        let items = TokenKind::ALL.into_iter().map(|kind| {
            let on = self.kinds.contains(kind);
            let color = segment_color(Segment::Kind(kind), &theme);
            div()
                .id(SharedString::from(format!("costs-legend-{}", kind.index())))
                .debug_selector(move || format!("costs-legend-{}", kind.index()))
                .flex()
                .items_center()
                .gap_1()
                .px_1()
                .rounded_sm()
                .cursor_pointer()
                .hover(|style| style.bg(theme.muted))
                .text_xs()
                .text_color(if on {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .child(swatch(color, on))
                .child(kind.label())
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_kind(kind, cx)))
                .into_any_element()
        });
        let reported = (self.mode == ViewMode::Cost && total.reported_cost > 0.0).then(|| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .px_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(swatch(segment_color(Segment::Reported, &theme), true))
                .child("Reported (not split by type)")
                .into_any_element()
        });
        div()
            .flex()
            .flex_wrap()
            .gap_3()
            .children(items)
            .children(reported)
    }

    fn render_chart(
        &self,
        slices: &[CostSlice],
        kind: PeriodKind,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let bars: Vec<Vec<(Segment, f64)>> = slices
            .iter()
            .map(|slice| self.segments(&slice.totals))
            .collect();
        let max = bars
            .iter()
            .map(|bar| bar.iter().map(|(_, value)| value).sum::<f64>())
            .fold(0.0, f64::max);
        let theme = cx.theme().clone();
        let empty_color = theme.border;
        let mode = self.mode;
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
                    .children(
                        slices
                            .iter()
                            .zip(bars)
                            .enumerate()
                            .map(|(i, (slice, bar))| {
                                let scale = |value: f64| match max > 0.0 {
                                    true => (value / max * f64::from(CHART_HEIGHT)) as f32,
                                    false => 0.0,
                                };
                                let height: f32 = bar.iter().map(|(_, value)| scale(*value)).sum();
                                let tooltip = bar_tooltip(slice, kind, mode, &bar, self.kinds);
                                let parts = bar
                                    .iter()
                                    .filter(|(_, value)| *value > 0.0)
                                    .map(|(segment, value)| {
                                        div()
                                            .flex_none()
                                            .w_full()
                                            .h(px(scale(*value)))
                                            .bg(segment_color(*segment, &theme))
                                    })
                                    .collect::<Vec<_>>();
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
                                            .overflow_hidden()
                                            .flex()
                                            .flex_col_reverse()
                                            .when(height >= 1.0, |stack| stack.children(parts))
                                            .when(height < 1.0, |bar| {
                                                bar.h(px(1.)).bg(empty_color)
                                            }),
                                    )
                            }),
                    ),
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
        // The column the view counts in stands out.
        let primary = |cell: gpui_kit::Div, is_primary: bool| match is_primary {
            true => cell.font_weight(gpui_kit::FontWeight::SEMIBOLD),
            false => cell.text_color(theme.muted_foreground),
        };
        let kinds = self.kinds;
        let tokens_of = move |totals: &UsageTotals, kind: TokenKind| match kinds.contains(kind) {
            true => format_tokens(totals.tokens_of(kind)),
            false => "—".to_string(),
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
                let totals = self.shown(totals);
                let totals = &totals;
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
            let shown = self.shown(&row.totals);
            let cost_tooltip = cost_breakdown(&shown);
            let share = format_percent(self.share(row));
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
                .child(number(tokens_of(&row.totals, TokenKind::Input), 64.))
                .child(number(tokens_of(&row.totals, TokenKind::Output), 64.))
                .child(number(
                    format!(
                        "{} / {}",
                        tokens_of(&row.totals, TokenKind::CacheRead),
                        tokens_of(&row.totals, TokenKind::CacheWrite)
                    ),
                    96.,
                ))
                .child(primary(
                    number(format_tokens(shown.tokens()), 64.),
                    self.mode == ViewMode::Tokens,
                ))
                .child(
                    primary(
                        number(format_totals_cost(&shown), 72.),
                        self.mode == ViewMode::Cost,
                    )
                    .id(SharedString::from(format!("costs-cost-{i}")))
                    .when_some(cost_tooltip, |cell, text| {
                        cell.tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
                    }),
                )
                .child(number(share, 48.))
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

/// The currency costs are in. Every amount is formatted by [`format_cost`],
/// so showing another currency changes only this and that function.
const CURRENCY_SYMBOL: &str = "$";

/// "$12.34", "<$0.01" for a little; amounts are US dollars.
pub fn format_cost(cost: f64) -> String {
    let symbol = CURRENCY_SYMBOL;
    if cost <= 0.0 {
        format!("{symbol}0.00")
    } else if cost < 0.01 {
        format!("<{symbol}0.01")
    } else if cost < 1000.0 {
        format!("{symbol}{cost:.2}")
    } else {
        format!("{symbol}{}", group_thousands(cost.round() as u64))
    }
}

/// A stacked bar's colors: one per kind of token, one for reported costs.
fn segment_color(segment: Segment, theme: &gpui_kit::component::Theme) -> Hsla {
    match segment {
        Segment::Kind(TokenKind::Input) => theme.chart_1,
        Segment::Kind(TokenKind::Output) => theme.chart_2,
        Segment::Kind(TokenKind::CacheRead) => theme.chart_3,
        Segment::Kind(TokenKind::CacheWrite) => theme.chart_4,
        Segment::Reported => theme.chart_5,
    }
}

/// A bar's tooltip: the slice, then each shown part's value.
fn bar_tooltip(
    slice: &CostSlice,
    kind: PeriodKind,
    mode: ViewMode,
    segments: &[(Segment, f64)],
    kinds: TokenKinds,
) -> String {
    let mut lines = vec![slice_label(slice, kind)];
    for (segment, value) in segments {
        lines.push(match (segment, mode) {
            (Segment::Kind(kind), ViewMode::Tokens) => {
                format!("{}: {}", kind.label(), format_tokens(*value as u64))
            }
            (Segment::Kind(kind), ViewMode::Cost) => {
                format!("{}: {}", kind.label(), format_cost(*value))
            }
            (Segment::Reported, _) => format!(
                "Reported: {} (the provider's cost, not split by type)",
                format_cost(*value)
            ),
        });
    }
    let shown = slice.totals.only(kinds);
    match mode {
        ViewMode::Tokens => {
            if let Some(cost) = cost_breakdown(&shown) {
                lines.push(cost);
            }
        }
        ViewMode::Cost => {
            if shown.uncosted_tokens > 0 {
                lines.push(format!(
                    "{} of tokens without cost",
                    format_percent(shown.uncosted_share())
                ));
            }
        }
    }
    lines.join("\n")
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
                         auto-mode reviewer and voice mode sent, or what they cost where \
                         the provider reported a cost or the model has prices set in \
                         model-selection.json (marked *). Click a kind of token below the \
                         chart to leave it out.",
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
