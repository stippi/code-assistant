//! The user's own terminal in the right panel.
//!
//! The shell runs in the core (`code_assistant_core::session::user_terminal`),
//! one per session; this view draws it with a terminal emulator fed with the
//! shell's raw output, and sends the user's keys (and the emulator's replies
//! to the shell's queries) back. Terminals stay connected while the app runs,
//! also when the panel shows another view or session.
//!
//! The agent learns about the commands run here; the header says so and lets
//! the user turn it off for commands they run on their own.

use crate::Gpui;
use code_assistant_core::session::user_terminal::{UserTerminalHandle, UserTerminalUpdate};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Copy;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Disableable, Icon, Sizable, Size};
use gpui_kit::{
    App, Bounds, Context, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Render, ScrollEvent,
    SharedString, Task, UTF16Selection, Window, canvas, div, prelude::*, px, rems,
};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use terminal::{SelectionKind, Terminal, TerminalBuilder, keys};
use terminal_view::{TerminalThemeColors, TerminalView};

const FONT_FAMILY: &str = "Menlo";
/// The terminal's font size, in rems; lines are 1.4 times as high.
const FONT_SIZE_REMS: f32 = 0.8125;

/// Where the emulator's keys and replies go: the session's shell, once
/// connected. A size set before that is sent along when connecting.
#[derive(Default)]
struct RemoteShell {
    handle: Mutex<Option<UserTerminalHandle>>,
    size: Mutex<Option<(u16, u16)>>,
}

impl terminal::RemotePty for RemoteShell {
    fn write(&self, bytes: &[u8]) {
        if let Some(handle) = &*self.handle.lock().unwrap() {
            handle.write(bytes);
        }
    }

    fn resize(&self, cols: u16, rows: u16) {
        *self.size.lock().unwrap() = Some((cols, rows));
        if let Some(handle) = &*self.handle.lock().unwrap() {
            handle.resize(cols, rows);
        }
    }
}

/// One session's terminal.
struct SessionTerminal {
    terminal: Entity<Terminal>,
    view: Entity<TerminalView>,
    /// The colors the view draws with, to follow theme changes.
    colors: TerminalThemeColors,
    remote: Arc<RemoteShell>,
    connected: bool,
    /// The shell exited, with this code.
    exited: Option<Option<i32>>,
    /// Commands the user runs on their own reach the agent.
    sharing: bool,
    /// A suggested command to run once connected.
    pending_run: Option<(String, String)>,
    /// Pixel scroll not yet worth a line.
    scroll_remainder: f32,
    /// Receives the shell's output; dropping it disconnects.
    _pump: Task<()>,
}

pub struct UserTerminalPanel {
    session_id: Option<String>,
    /// Whether the panel is shown: a terminal starts only when it is.
    shown: bool,
    terminals: HashMap<String, SessionTerminal>,
    focus_handle: FocusHandle,
    /// The left mouse button went down in the terminal and is still held:
    /// moving the mouse extends the selection.
    selecting: bool,
}

impl UserTerminalPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            session_id: None,
            shown: false,
            terminals: HashMap::new(),
            focus_handle: cx.focus_handle(),
            selecting: false,
        }
    }

    /// Point the panel at a session; `shown` says whether it is visible.
    pub fn set_session(&mut self, session_id: Option<String>, shown: bool, cx: &mut Context<Self>) {
        self.session_id = session_id;
        self.shown = shown;
        if shown
            && let Some(session_id) = self.session_id.clone()
            && !self.terminals.contains_key(&session_id)
        {
            self.connect(session_id, cx);
        }
        cx.notify();
    }

    /// Run a command the agent suggested in the current session's terminal
    /// (starting it if needed), and focus it.
    pub fn run_suggestion(
        &mut self,
        tool_id: String,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        let restart = self
            .terminals
            .get(&session_id)
            .is_some_and(|entry| entry.exited.is_some());
        if restart || !self.terminals.contains_key(&session_id) {
            self.connect(session_id.clone(), cx);
        }
        if let Some(entry) = self.terminals.get_mut(&session_id) {
            if entry.connected {
                send_suggestion(session_id, tool_id, command, cx);
            } else {
                entry.pending_run = Some((tool_id, command));
            }
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Start (or reconnect to) the session's shell.
    fn connect(&mut self, session_id: String, cx: &mut Context<Self>) {
        let Some(service) = cx
            .try_global::<Gpui>()
            .and_then(|gpui| gpui.session_service())
        else {
            return;
        };
        let remote = Arc::new(RemoteShell::default());
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_remote(None, remote.clone() as Arc<dyn terminal::RemotePty>)
                .subscribe(cx)
        });
        let colors = crate::tool_cards::terminal_card::theme_to_terminal_colors(cx.theme());
        let view = cx.new(|cx| {
            TerminalView::new(
                terminal.clone(),
                FONT_FAMILY,
                rems(FONT_SIZE_REMS),
                colors.clone(),
                cx,
            )
        });
        let size = *remote.size.lock().unwrap();
        let pump_remote = remote.clone();
        let pump_terminal = terminal.clone();
        let pump_session = session_id.clone();
        let pump = cx.spawn(async move |this, cx| {
            let connection = match service.open_user_terminal(pump_session.clone(), size).await {
                Ok(connection) => connection,
                Err(e) => {
                    let message = format!("Cannot start the terminal: {e:#}");
                    tracing::warn!("{message}");
                    this.update(cx, |this, cx| {
                        if let Some(entry) = this.terminals.get_mut(&pump_session) {
                            entry.exited = Some(None);
                        }
                        if let Some(gpui) = cx.try_global::<Gpui>() {
                            gpui.display_status(message);
                        }
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            let mut updates = connection.updates;
            let size = *pump_remote.size.lock().unwrap();
            if let Some((cols, rows)) = size {
                connection.handle.resize(cols, rows);
            }
            *pump_remote.handle.lock().unwrap() = Some(connection.handle);
            let replay = connection.replay;
            pump_terminal.update(cx, |terminal, cx| terminal.write_raw_output(&replay, cx));
            let pending = this
                .update(cx, |this, cx| {
                    cx.notify();
                    let entry = this.terminals.get_mut(&pump_session)?;
                    entry.connected = true;
                    entry.pending_run.take()
                })
                .ok()
                .flatten();
            if let Some((tool_id, command)) = pending {
                cx.update(|cx| send_suggestion(pump_session.clone(), tool_id, command, cx));
            }
            while let Some(update) = updates.recv().await {
                // Take what else arrived, to draw once per batch.
                let mut output = Vec::new();
                let mut exited = None;
                let mut next = Some(update);
                while let Some(update) = next.take() {
                    match update {
                        UserTerminalUpdate::Output(bytes) => output.extend(bytes),
                        UserTerminalUpdate::Exited(code) => exited = Some(code),
                    }
                    next = updates.try_recv().ok();
                }
                pump_terminal.update(cx, |terminal, cx| {
                    if !output.is_empty() {
                        terminal.write_raw_output(&output, cx);
                    }
                    if let Some(code) = exited {
                        terminal.set_exit_status(code, cx);
                    }
                });
                if let Some(code) = exited {
                    this.update(cx, |this, cx| {
                        if let Some(entry) = this.terminals.get_mut(&pump_session) {
                            entry.exited = Some(code);
                        }
                        cx.notify();
                    })
                    .ok();
                }
            }
        });
        self.terminals.insert(
            session_id,
            SessionTerminal {
                terminal,
                view,
                colors,
                remote,
                connected: false,
                exited: None,
                sharing: true,
                pending_run: None,
                scroll_remainder: 0.0,
                _pump: pump,
            },
        );
    }

    /// Stop the current session's shell and start a new one.
    fn restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        self.terminals.remove(&session_id);
        if let Some(gpui) = cx.try_global::<Gpui>() {
            let service = gpui.session_service();
            let reconnect_session = session_id.clone();
            cx.spawn(async move |this, cx| {
                if let Some(service) = service
                    && let Err(e) = service.close_user_terminal(reconnect_session.clone()).await
                {
                    tracing::warn!("Failed to close the terminal: {e:#}");
                }
                this.update(cx, |this, cx| {
                    if this.session_id.as_deref() == Some(reconnect_session.as_str()) {
                        this.connect(reconnect_session, cx);
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn toggle_sharing(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        let Some(entry) = self.terminals.get_mut(&session_id) else {
            return;
        };
        entry.sharing = !entry.sharing;
        let sharing = entry.sharing;
        if let Some(gpui) = cx.try_global::<Gpui>() {
            let service = gpui.session_service();
            gpui.dispatch(async move {
                if let Some(service) = service
                    && let Err(e) = service.set_user_terminal_sharing(session_id, sharing).await
                {
                    tracing::warn!("Failed to change the terminal's sharing: {e:#}");
                }
            });
        }
        cx.notify();
    }

    fn current(&self) -> Option<&SessionTerminal> {
        self.terminals.get(self.session_id.as_deref()?)
    }

    /// Send bytes to the current session's shell, scrolled to the bottom.
    fn send(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        let Some(entry) = self.current() else {
            return;
        };
        if entry.exited.is_some() {
            return;
        }
        entry.terminal.update(cx, |terminal, _| {
            terminal.clear_selection();
            terminal.scroll_to_bottom();
        });
        terminal::RemotePty::write(&*entry.remote, bytes);
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.current() else {
            return;
        };
        let keystroke = &event.keystroke;
        if keystroke.modifiers.platform {
            if keystroke.key == "v" && !keystroke.modifiers.shift && !keystroke.modifiers.alt {
                self.paste(cx);
                cx.stop_propagation();
            }
            return;
        }
        let mode = entry.terminal.read(cx).mode();
        if let Some(bytes) = keys::keystroke_bytes(keystroke, mode) {
            self.send(&bytes, cx);
            cx.stop_propagation();
        }
    }

    /// Copy the selected text. Without a selection the keys go on: to the
    /// shell (Ctrl-C off macOS) or to whatever else handles them.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.current() else {
            cx.propagate();
            return;
        };
        let Some(text) = entry.terminal.read(cx).selected_text() else {
            cx.propagate();
            return;
        };
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
        // Where Ctrl-C copies, the next one interrupts again.
        if !cfg!(target_os = "macos") {
            entry
                .terminal
                .update(cx, |terminal, _| terminal.clear_selection());
            cx.notify();
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        if let Some(entry) = self.current() {
            let position = event.position;
            let kind = match event.click_count {
                0 | 1 => SelectionKind::Simple,
                2 => SelectionKind::Word,
                _ => SelectionKind::Line,
            };
            let extend = event.modifiers.shift && kind == SelectionKind::Simple;
            entry.terminal.update(cx, |terminal, _| {
                if extend {
                    terminal.extend_selection(position);
                } else {
                    terminal.start_selection(position, kind);
                }
            });
            self.selecting = true;
        }
        cx.notify();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.selecting = false;
            return;
        }
        if let Some(entry) = self.current() {
            let position = event.position;
            entry
                .terminal
                .update(cx, |terminal, _| terminal.extend_selection(position));
            cx.notify();
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let Some(entry) = self.current() else {
            return;
        };
        let mode = entry.terminal.read(cx).mode();
        self.send(&keys::paste_bytes(&text, mode), cx);
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let line_height = rems(FONT_SIZE_REMS).to_pixels(window.rem_size()) * 1.4;
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        let Some(entry) = self.terminals.get_mut(&session_id) else {
            return;
        };
        let delta = event.delta.pixel_delta(line_height).y;
        let total = entry.scroll_remainder + f32::from(delta) / f32::from(line_height);
        let lines = total.trunc() as i32;
        entry.scroll_remainder = total - lines as f32;
        if lines == 0 {
            return;
        }
        let mode = entry.terminal.read(cx).mode();
        if mode.contains(terminal::AlacTermMode::ALT_SCREEN)
            && mode.contains(terminal::AlacTermMode::ALTERNATE_SCROLL)
        {
            // A full-screen program (a pager): scroll it with arrow keys.
            let key: &[u8] = match (lines > 0, mode.contains(terminal::AlacTermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            let bytes = key.repeat(lines.unsigned_abs() as usize);
            terminal::RemotePty::write(&*entry.remote, &bytes);
        } else {
            entry
                .terminal
                .update(cx, |terminal, _| terminal.scroll_lines(lines));
        }
        cx.notify();
        cx.stop_propagation();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let entry = self.current();
        let status = match entry {
            None => "Not started".to_string(),
            Some(entry) => match entry.exited {
                Some(Some(code)) => format!("Exited with code {code}"),
                Some(None) => "Exited".to_string(),
                None if !entry.connected => "Starting…".to_string(),
                None => "Running".to_string(),
            },
        };
        let sharing = entry.is_none_or(|entry| entry.sharing);
        let (share_label, share_tooltip) = if sharing {
            (
                "Agent sees commands",
                "Commands you run here reach the agent with your next message. \
                 Click to keep them to yourself.",
            )
        } else {
            (
                "Hidden from agent",
                "Only the results of commands the agent suggested reach it. \
                 Click to share the others too.",
            )
        };
        div()
            .flex_none()
            .h(px(34.))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .child("Terminal"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(status),
                    ),
            )
            .child(
                Button::new("user-terminal-sharing")
                    .label(share_label)
                    .xsmall()
                    .ghost()
                    .icon(
                        Icon::default()
                            .path(SharedString::from(if sharing {
                                "icons/eye.svg"
                            } else {
                                "icons/eye_off.svg"
                            }))
                            .with_size(Size::XSmall),
                    )
                    .tooltip(share_tooltip)
                    .disabled(entry.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sharing(cx))),
            )
            .child(
                div()
                    .id("user-terminal-restart")
                    .size(px(24.))
                    .rounded_sm()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.muted))
                    .tooltip(|window, cx| Tooltip::new("Restart the shell").build(window, cx))
                    .child(
                        Icon::default()
                            .path(SharedString::from("icons/refresh_cw.svg"))
                            .with_size(Size::Small)
                            .text_color(theme.muted_foreground),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.restart(window, cx))),
            )
            .into_any_element()
    }
}

impl Focusable for UserTerminalPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for UserTerminalPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = crate::tool_cards::terminal_card::theme_to_terminal_colors(cx.theme());
        if let Some(session_id) = self.session_id.clone()
            && let Some(entry) = self.terminals.get_mut(&session_id)
            && entry.colors != colors
        {
            entry.colors = colors.clone();
            let view_colors = colors.clone();
            entry
                .view
                .update(cx, |view, cx| view.set_theme_colors(view_colors, cx));
        }
        let header = self.render_header(cx);
        let muted_foreground = cx.theme().muted_foreground;
        let focused = self.focus_handle.is_focused(window);
        let mut body = div()
            .id("user-terminal-body")
            .flex_1()
            .min_h_0()
            .relative()
            .px_2()
            .py_1()
            .bg(colors.background)
            .track_focus(&self.focus_handle)
            .key_context("UserTerminal")
            .on_key_down(cx.listener(Self::on_key_down))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .on_action(cx.listener(|this, _: &Copy, _, cx| this.copy(cx)))
            // Keys the app binds globally mean something else in a terminal.
            .on_action(cx.listener(|this, _: &crate::CancelAgent, _, cx| {
                this.send(b"\x1b", cx);
            }))
            .on_action(cx.listener(|this, _: &crate::InsertLineBreak, _, cx| {
                this.send(b"\r", cx);
            }));
        match self.current() {
            Some(entry) => {
                let input = cx.entity();
                let focus = self.focus_handle.clone();
                body = body
                    .child(div().size_full().child(entry.view.clone()))
                    // Typed text (and what an input method composes) comes
                    // in through the platform's text input.
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds: Bounds<Pixels>, _, window, cx| {
                                window.handle_input(
                                    &focus,
                                    ElementInputHandler::new(bounds, input.clone()),
                                    cx,
                                );
                            },
                        )
                        .absolute()
                        .size_full(),
                    );
                if entry.exited.is_some() {
                    body = body.child(
                        div()
                            .absolute()
                            .bottom_3()
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(
                                Button::new("user-terminal-start-again")
                                    .label("Start a new shell")
                                    .small()
                                    .primary()
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.restart(window, cx)),
                                    ),
                            ),
                    );
                }
            }
            None => {
                body = body.child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .text_color(muted_foreground)
                        .child(if self.session_id.is_some() {
                            "Starting the terminal…"
                        } else {
                            "No session selected"
                        }),
                );
            }
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .when(!focused, |d| d.opacity(0.97))
    }
}

/// Text input: typed characters and composed text go to the shell; the
/// terminal has no text of its own for the input method to edit.
impl EntityInputHandler for UserTerminalPanel {
    fn text_for_range(
        &mut self,
        _range: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Enter arrives as a key; a newline here comes from an input method.
        let text = text.replace('\n', "\r");
        self.send(text.as_bytes(), cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        _new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        // Text being composed (a dead key, an input method) is sent once
        // committed.
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: gpui_kit::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

/// Ask the core to put a suggested command into the session's prompt.
fn send_suggestion(session_id: String, tool_id: String, command: String, cx: &mut App) {
    let Some(gpui) = cx.try_global::<Gpui>().cloned() else {
        return;
    };
    let Some(service) = gpui.session_service() else {
        return;
    };
    let status = gpui.clone();
    gpui.dispatch(async move {
        if let Err(e) = service
            .run_suggested_command(session_id, tool_id, command)
            .await
        {
            status.display_status(format!("{e:#}"));
        }
    });
}
