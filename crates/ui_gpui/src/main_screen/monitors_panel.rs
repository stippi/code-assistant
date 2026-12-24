//! The monitors running in the viewed session, above the input: a one-line
//! summary (how many, what the latest event said and when), which opens a
//! row per monitor — what it watches, its command, how many events it
//! delivered, how long it runs, its latest event — with buttons to show
//! what it printed lately or to stop it. A monitor goes on after the turn
//! that started it, so without this an idle session would look finished;
//! and a conversation may own several. It lives in the footer, outside the
//! scrolling conversation, like the running sub-agents.

use crate::Gpui;
use crate::messages::{BRAILLE_FRAMES, MessagesView, WAKEUP_SPINNER_FRAME_MS, wall_clock_millis};
use crate::shared::text::single_line;
use code_assistant_core::session::monitor::{ActiveMonitorInfo, MonitorOutputLine};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    App, ClickEvent, Context, Entity, IntoElement, Render, ScrollHandle, SharedString,
    Subscription, Task, Window, div, prelude::*, px, rems,
};
use std::time::Duration;

/// The recent output of one monitor, as last fetched.
struct OpenOutput {
    session_id: String,
    monitor_id: u64,
    /// `None` until the first fetch returns.
    lines: Option<Vec<MonitorOutputLine>>,
    /// The monitor's `lines_seen` the fetch started at; a different one
    /// means there is more to fetch.
    fetched_at_lines: Option<u64>,
}

/// Reads the monitors from the [`MessagesView`], which the event loop keeps
/// up to date for the viewed session; fetches recent output through the
/// session service.
pub struct MonitorsPanel {
    messages_view: Entity<MessagesView>,
    /// Rows shown, not just the summary.
    expanded: bool,
    output: Option<OpenOutput>,
    output_task: Option<Task<()>>,
    output_scroll: ScrollHandle,
    /// Renders the next spinner frame and moves the times on.
    refresh: Option<Task<()>>,
    _messages: Subscription,
}

impl MonitorsPanel {
    pub fn new(messages_view: Entity<MessagesView>, cx: &mut Context<Self>) -> Self {
        let _messages = cx.observe(&messages_view, |panel, _, cx| {
            panel.sync_output(cx);
            cx.notify();
        });
        Self {
            messages_view,
            expanded: false,
            output: None,
            output_task: None,
            output_scroll: ScrollHandle::new(),
            refresh: None,
            _messages,
        }
    }

    fn current_session_id(cx: &App) -> Option<String> {
        cx.try_global::<Gpui>()
            .and_then(|gpui| gpui.get_current_session_id())
    }

    fn toggle_expanded(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.expanded = !self.expanded;
        cx.notify();
    }

    /// Show `monitor_id`'s recent output, or hide it when it is shown.
    fn toggle_output(&mut self, monitor_id: u64, cx: &mut Context<Self>) {
        if self
            .output
            .as_ref()
            .is_some_and(|output| output.monitor_id == monitor_id)
        {
            self.output = None;
            self.output_task = None;
        } else if let Some(session_id) = Self::current_session_id(cx) {
            self.output = Some(OpenOutput {
                session_id,
                monitor_id,
                lines: None,
                fetched_at_lines: None,
            });
            self.output_task = None;
            self.sync_output(cx);
        }
        cx.notify();
    }

    /// Keep the open output current: close it when its monitor is gone (or
    /// another session is viewed), fetch again when the monitor printed more.
    fn sync_output(&mut self, cx: &mut Context<Self>) {
        let Some(output) = &self.output else {
            return;
        };
        let session = Self::current_session_id(cx);
        let monitor = self
            .messages_view
            .read(cx)
            .active_monitors()
            .iter()
            .find(|monitor| monitor.id == output.monitor_id)
            .map(|monitor| monitor.lines_seen);
        let Some(lines_seen) = monitor.filter(|_| session.as_ref() == Some(&output.session_id))
        else {
            self.output = None;
            self.output_task = None;
            return;
        };
        if output.fetched_at_lines == Some(lines_seen) || self.output_task.is_some() {
            return;
        }
        let Some(service) = cx
            .try_global::<Gpui>()
            .and_then(|gpui| gpui.session_service())
        else {
            return;
        };
        let (session_id, monitor_id) = (output.session_id.clone(), output.monitor_id);
        self.output_task = Some(cx.spawn(async move |panel, cx| {
            let result = service.monitor_output(session_id.clone(), monitor_id).await;
            let _ = panel.update(cx, |panel, cx| {
                panel.output_task = None;
                let Some(output) = panel.output.as_mut().filter(|output| {
                    output.session_id == session_id && output.monitor_id == monitor_id
                }) else {
                    return;
                };
                match result {
                    Ok(Some(lines)) => {
                        // Follow the output only while its end is in view:
                        // someone reading further up stays there.
                        let scroll = &panel.output_scroll;
                        let at_end = scroll.offset().y <= -scroll.max_offset().y + px(1.);
                        if output.lines.is_none() || at_end {
                            scroll.scroll_to_bottom();
                        }
                        output.lines = Some(lines);
                        output.fetched_at_lines = Some(lines_seen);
                    }
                    // Ended meanwhile: the next update removes it.
                    Ok(None) => output.fetched_at_lines = Some(lines_seen),
                    Err(e) => {
                        tracing::debug!("Failed to read the output of monitor {monitor_id}: {e:#}");
                        output.fetched_at_lines = Some(lines_seen);
                    }
                }
                // It may have printed more while this ran.
                panel.sync_output(cx);
                cx.notify();
            });
        }));
    }

    /// The output lines shown, once fetched.
    #[cfg(test)]
    pub(crate) fn shown_output(&self) -> Option<Vec<String>> {
        let lines = self.output.as_ref()?.lines.as_ref()?;
        Some(lines.iter().map(|line| line.text.clone()).collect())
    }

    /// Render again with the next spinner frame.
    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        if self.refresh.is_some() {
            return;
        }
        let next_frame = Duration::from_millis(
            (WAKEUP_SPINNER_FRAME_MS - wall_clock_millis() % WAKEUP_SPINNER_FRAME_MS) as u64,
        );
        self.refresh = Some(cx.spawn(async move |panel, cx| {
            cx.background_executor().timer(next_frame).await;
            let _ = panel.update(cx, |panel, cx| {
                panel.refresh = None;
                cx.notify();
            });
        }));
    }
}

impl Render for MonitorsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let monitors = self.messages_view.read(cx).active_monitors().to_vec();
        if monitors.is_empty() {
            self.refresh = None;
            return div().into_any_element();
        }
        self.schedule_refresh(cx);
        let theme = cx.theme();
        let (muted, foreground, border) = (theme.muted_foreground, theme.foreground, theme.border);
        let frame = (wall_clock_millis() / WAKEUP_SPINNER_FRAME_MS) as usize % BRAILLE_FRAMES.len();
        let now = chrono::Utc::now();

        // The latest event of any monitor, for the summary.
        let latest = monitors
            .iter()
            .filter_map(|monitor| Some((monitor, monitor.last_event.as_ref()?)))
            .max_by_key(|(_, event)| event.at);
        let count = match monitors.len() {
            1 => "1 monitor".to_string(),
            n => format!("{n} monitors"),
        };
        let summary = match (&latest, monitors.as_slice()) {
            (Some((monitor, event)), _) => format!(
                "#{} {} · {}",
                monitor.id,
                ago_text(event.at, now),
                event_text(event)
            ),
            (None, [only]) => only.description.clone(),
            (None, _) => "no events yet".to_string(),
        };

        let header = div()
            .id("monitors-panel-header")
            .debug_selector(|| "monitors-panel-header".into())
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .px_3()
            .py_0p5()
            .rounded(px(4.))
            .cursor_pointer()
            .hover(|style| style.bg(foreground.opacity(0.05)))
            .on_click(cx.listener(Self::toggle_expanded))
            .child(
                gpui_kit::svg()
                    .flex_none()
                    .size(px(12.))
                    .path("icons/eye.svg")
                    .text_color(muted),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(rems(0.75))
                    .text_color(foreground)
                    .child(count),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(rems(0.75))
                    .text_color(muted)
                    .child(single_line(&summary)),
            )
            .child(
                gpui_kit::svg()
                    .flex_none()
                    .size(px(12.))
                    .path(if self.expanded {
                        "icons/chevron_down.svg"
                    } else {
                        "icons/chevron_right.svg"
                    })
                    .text_color(muted),
            );

        let mut list = div().flex().flex_col().py_1().child(header);
        if self.expanded {
            for monitor in &monitors {
                list = list.child(monitor_row(monitor, frame, now, self, cx));
                if let Some(output) = self
                    .output
                    .as_ref()
                    .filter(|output| output.monitor_id == monitor.id)
                {
                    list = list.child(output_box(output, &self.output_scroll, cx));
                }
            }
        }

        div()
            .id("active-monitors")
            .debug_selector(|| "monitors-panel".into())
            .w_full()
            .max_h(px(320.))
            .overflow_y_scroll()
            .px_2()
            .border_b_1()
            .border_color(border)
            .child(list)
            .into_any_element()
    }
}

/// `just now`, `12s ago`, `3m ago`, `2h ago`, `3d ago`.
fn ago_text(at: chrono::DateTime<chrono::Utc>, now: chrono::DateTime<chrono::Utc>) -> String {
    match (now - at).num_seconds().max(0) {
        s if s < 5 => "just now".to_string(),
        s if s < 60 => format!("{s}s ago"),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

/// What an event said: its last line, with how many more it carried.
fn event_text(event: &code_assistant_core::session::monitor::MonitorEventSummary) -> String {
    match event.lines {
        0 | 1 => event.text.clone(),
        n => format!("{} (+{} lines)", event.text, n - 1),
    }
}

/// One monitor: spinner, id, description, events, running time, buttons;
/// below it its command and its latest event.
fn monitor_row(
    monitor: &ActiveMonitorInfo,
    frame: usize,
    now: chrono::DateTime<chrono::Utc>,
    panel: &MonitorsPanel,
    cx: &mut Context<MonitorsPanel>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let theme = cx.theme();
    let (muted, foreground, danger) = (theme.muted_foreground, theme.foreground, theme.danger);
    let monitor_id = monitor.id;
    let output_open = panel
        .output
        .as_ref()
        .is_some_and(|output| output.monitor_id == monitor_id);
    let events = match monitor.events_delivered {
        0 => "no events".to_string(),
        1 => "1 event".to_string(),
        n => format!("{n} events"),
    };
    let last_event = match &monitor.last_event {
        Some(event) => format!("{} · {}", ago_text(event.at, now), event_text(event)),
        None => "No events yet".to_string(),
    };
    let command = monitor.command_line.clone();
    let button = |id: String, label: &'static str| {
        div()
            .id(SharedString::from(id))
            .flex_none()
            .px_2()
            .py(px(1.))
            .rounded(px(4.))
            .text_size(rems(0.6875))
            .text_color(muted)
            .cursor_pointer()
            .child(label)
    };
    // Second-line text sits under the description.
    let detail = |text: String| {
        div()
            .pl(px(14. + 6.))
            .min_w_0()
            .truncate()
            .text_size(rems(0.75))
            .text_color(muted)
            .child(single_line(&text))
    };

    div()
        .id(SharedString::from(format!("active-monitor-{monitor_id}")))
        .debug_selector(|| "active-monitor".into())
        .flex()
        .flex_col()
        .py_0p5()
        .px_3()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .flex_none()
                        .w(px(14.))
                        .flex()
                        .justify_center()
                        .text_size(rems(0.875))
                        .text_color(muted)
                        .child(BRAILLE_FRAMES[frame]),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(rems(0.8125))
                        .text_color(muted)
                        .child(format!("#{monitor_id}")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(rems(0.8125))
                        .text_color(foreground)
                        .child(single_line(&monitor.description)),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(rems(0.75))
                        .text_color(muted)
                        .child(events),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("monitor-runtime-{monitor_id}")))
                        .flex_none()
                        .w(rems(3.5))
                        .text_right()
                        .text_size(rems(0.75))
                        .text_color(muted)
                        .child(super::agents_panel::elapsed_text(monitor.started_at, None))
                        .tooltip({
                            let ends_at = monitor.ends_at;
                            move |window, cx| {
                                let ends = ends_at.with_timezone(&chrono::Local);
                                Tooltip::new(format!(
                                    "Stops on its own at {}",
                                    ends.format("%Y-%m-%d %H:%M")
                                ))
                                .build(window, cx)
                            }
                        }),
                )
                .child(
                    button(format!("monitor-output-{monitor_id}"), "Output")
                        .debug_selector(|| "monitor-output-button".into())
                        .when(output_open, |b| b.bg(foreground.opacity(0.1)))
                        .hover(|s| s.bg(foreground.opacity(0.1)).text_color(foreground))
                        .on_click(cx.listener(move |panel, _: &ClickEvent, _window, cx| {
                            cx.stop_propagation();
                            panel.toggle_output(monitor_id, cx);
                        })),
                )
                .child(
                    button(format!("stop-monitor-{monitor_id}"), "Stop")
                        .debug_selector(|| "stop-monitor-button".into())
                        .hover(|s| s.bg(danger.opacity(0.15)).text_color(danger))
                        .on_click(move |_event, _window, cx| {
                            cx.stop_propagation();
                            if let Some(gpui) = cx.try_global::<Gpui>().cloned()
                                && let Some(session_id) = gpui.get_current_session_id()
                            {
                                gpui.cmd_stop_monitor(session_id, monitor_id);
                            }
                        }),
                ),
        )
        .child(detail(format!("$ {command}")).font_family("Menlo"))
        .child(detail(last_event).debug_selector(|| "monitor-last-event".into()))
}

/// What the monitor printed lately, newest at the bottom.
fn output_box(
    output: &OpenOutput,
    scroll: &ScrollHandle,
    cx: &mut Context<MonitorsPanel>,
) -> gpui_kit::AnyElement {
    let theme = cx.theme();
    let (muted, foreground, border, background) = (
        theme.muted_foreground,
        theme.foreground,
        theme.border,
        theme.muted,
    );
    let body = match &output.lines {
        None => div().text_color(muted).child("Loading…").into_any_element(),
        Some(lines) if lines.is_empty() => div()
            .text_color(muted)
            .child("Nothing printed yet.")
            .into_any_element(),
        Some(lines) => div()
            .flex()
            .flex_col()
            .children(lines.iter().map(|line| {
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .child(
                        div().flex_none().text_color(muted).child(
                            line.at
                                .with_timezone(&chrono::Local)
                                .format("%H:%M:%S")
                                .to_string(),
                        ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(foreground)
                            .child(line.text.clone()),
                    )
            }))
            .into_any_element(),
    };
    div()
        .ml(px(12. + 14. + 6.))
        .mr_3()
        .mb_1()
        .rounded(px(4.))
        .border_1()
        .border_color(border)
        .bg(background.opacity(0.5))
        .child(
            div()
                .id(SharedString::from(format!(
                    "monitor-output-{}-lines",
                    output.monitor_id
                )))
                .debug_selector(|| "monitor-output".into())
                .max_h(px(180.))
                .overflow_y_scroll()
                .track_scroll(scroll)
                .px_2()
                .py_1()
                .font_family("Menlo")
                .text_size(rems(0.75))
                .child(body),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ago_text_reads_naturally() {
        let now = chrono::Utc::now();
        let at = |seconds: i64| now - chrono::Duration::seconds(seconds);
        assert_eq!(ago_text(at(2), now), "just now");
        assert_eq!(ago_text(at(42), now), "42s ago");
        assert_eq!(ago_text(at(185), now), "3m ago");
        assert_eq!(ago_text(at(7300), now), "2h ago");
        assert_eq!(ago_text(at(200_000), now), "2d ago");
        // A clock a little ahead does not show a negative time.
        assert_eq!(
            ago_text(now + chrono::Duration::seconds(3), now),
            "just now"
        );
    }
}
