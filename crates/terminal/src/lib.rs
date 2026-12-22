//! Terminal crate — a thin integration layer between `alacritty_terminal` and GPUI.
//!
//! This crate provides a `Terminal` GPUI entity that wraps an Alacritty terminal
//! emulator, manages PTY I/O, and produces content snapshots for rendering.
//!
//! # Architecture
//!
//! ```text
//! TerminalBuilder::new()
//!   → tty::new()          // OS pseudo-terminal
//!   → Term::new()         // Alacritty emulator state machine
//!   → EventLoop::new()    // Background I/O thread
//!   → Terminal entity      // GPUI entity that owns everything
//! ```
//!
//! The `Terminal` entity processes events from the Alacritty event loop and
//! maintains a `TerminalContent` snapshot that can be read for rendering.

use std::collections::VecDeque;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub mod keys;

use alacritty_terminal::event::{Event as AlacTermEvent, EventListener, Notify, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, Msg, Notifier};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point as AlacPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::term::{Config as TermConfig, RenderableCursor, TermMode};
use alacritty_terminal::vte::ansi::{ClearMode, Handler};
use alacritty_terminal::{Term, tty};

use anyhow::{Context as _, Result};
use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use gpui_kit::{Bounds, Context, EventEmitter, Pixels, Point, Size, Task, px};

// Re-export types needed by terminal_view for rendering
pub use alacritty_terminal::grid::Dimensions as AlacDimensions;
pub use alacritty_terminal::index::{Column as AlacColumn, Line as AlacLine, Point as GridPoint};
pub use alacritty_terminal::selection::SelectionRange;
pub use alacritty_terminal::term::cell::{Cell as AlacCell, Flags as AlacCellFlags};
pub use alacritty_terminal::term::{RenderableCursor as AlacCursor, TermMode as AlacTermMode};
pub use alacritty_terminal::vte::ansi::CursorShape as AlacCursorShape;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const DEFAULT_SCROLL_HISTORY_LINES: usize = 10_000;
pub const MAX_SCROLL_HISTORY_LINES: usize = 100_000;

/// Default dimensions used before the first real layout.
/// These are intentionally small so that embedded terminals (inline mode)
/// start with a tiny grid that grows as content arrives, matching Zed's
/// approach (where defaults are 5px line height / 30px height = 6 rows).
const DEBUG_CELL_WIDTH: Pixels = px(5.0);
const DEBUG_LINE_HEIGHT: Pixels = px(5.0);
const DEBUG_TERMINAL_WIDTH: Pixels = px(500.0);
const DEBUG_TERMINAL_HEIGHT: Pixels = px(30.0);

// ---------------------------------------------------------------------------
// Event types
// ---------------------------------------------------------------------------

/// Events emitted by the `Terminal` entity.
#[derive(Debug, Clone)]
pub enum Event {
    /// The terminal content has changed and should be re-rendered.
    Wakeup,
    /// The terminal title changed.
    TitleChanged(String),
    /// The child process exited with the given status code.
    /// `None` means the process was killed or we couldn't get the code.
    ChildExit(Option<i32>),
    /// Bell character received.
    Bell,
}

/// How a selection made with the mouse grows from where it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionKind {
    /// Cell by cell (a single click and drag).
    Simple,
    /// Whole words (a double click).
    Word,
    /// Whole lines (a triple click).
    Line,
}

// ---------------------------------------------------------------------------
// TerminalBounds — maps pixel dimensions to alacritty grid dimensions
// ---------------------------------------------------------------------------

/// Describes the terminal's pixel bounds and cell metrics.
/// Implements `alacritty_terminal::grid::Dimensions` so it can be used
/// directly with `Term::new()` and `Term::resize()`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerminalBounds {
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub bounds: Bounds<Pixels>,
}

impl TerminalBounds {
    pub fn new(line_height: Pixels, cell_width: Pixels, bounds: Bounds<Pixels>) -> Self {
        Self {
            cell_width,
            line_height,
            bounds,
        }
    }

    pub fn num_lines(&self) -> usize {
        (self.bounds.size.height / self.line_height).floor() as usize
    }

    pub fn num_columns(&self) -> usize {
        (self.bounds.size.width / self.cell_width).floor() as usize
    }

    pub fn height(&self) -> Pixels {
        self.bounds.size.height
    }

    pub fn width(&self) -> Pixels {
        self.bounds.size.width
    }
}

impl Default for TerminalBounds {
    fn default() -> Self {
        Self::new(
            DEBUG_LINE_HEIGHT,
            DEBUG_CELL_WIDTH,
            Bounds {
                origin: Point::default(),
                size: Size {
                    width: DEBUG_TERMINAL_WIDTH,
                    height: DEBUG_TERMINAL_HEIGHT,
                },
            },
        )
    }
}

impl Dimensions for TerminalBounds {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        self.num_lines().max(1)
    }

    fn columns(&self) -> usize {
        self.num_columns().max(1)
    }
}

impl From<TerminalBounds> for WindowSize {
    fn from(val: TerminalBounds) -> Self {
        WindowSize {
            num_lines: val.num_lines().max(1) as u16,
            num_cols: val.num_columns().max(1) as u16,
            cell_width: f32::from(val.cell_width) as u16,
            cell_height: f32::from(val.line_height) as u16,
        }
    }
}

// ---------------------------------------------------------------------------
// Listener — bridges alacritty events to an async channel
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Listener(UnboundedSender<AlacTermEvent>);

impl EventListener for Listener {
    fn send_event(&self, event: AlacTermEvent) {
        self.0.unbounded_send(event).ok();
    }
}

// ---------------------------------------------------------------------------
// IndexedCell — a cell at a grid position
// ---------------------------------------------------------------------------

/// A single cell from the terminal grid, together with its position.
#[derive(Debug, Clone)]
pub struct IndexedCell {
    pub point: AlacPoint,
    pub cell: Cell,
}

impl Deref for IndexedCell {
    type Target = Cell;
    fn deref(&self) -> &Cell {
        &self.cell
    }
}

// ---------------------------------------------------------------------------
// TerminalContent — a snapshot of the terminal state for rendering
// ---------------------------------------------------------------------------

/// An immutable snapshot of the terminal grid, suitable for rendering.
pub struct TerminalContent {
    pub cells: Vec<IndexedCell>,
    pub mode: TermMode,
    pub display_offset: usize,
    pub cursor: RenderableCursor,
    pub cursor_char: char,
    pub terminal_bounds: TerminalBounds,
    /// Raw content line count: scrollback + cursor_line + 1.
    /// Always includes the cursor's line, which may be empty after a
    /// trailing newline.  See `Terminal::content_lines()` which trims
    /// that extra line once the process has exited.
    pub raw_content_lines: usize,
    /// Whether the grid cursor sits at column 0 (i.e. on a fresh empty
    /// line after a trailing newline).
    pub cursor_at_line_start: bool,
    /// The selected cells, in the same coordinates as `cells`.
    pub selection: Option<SelectionRange>,
}

impl Default for TerminalContent {
    fn default() -> Self {
        Self {
            cells: Vec::new(),
            mode: TermMode::empty(),
            display_offset: 0,
            cursor: RenderableCursor {
                point: AlacPoint::new(Line(0), Column(0)),
                shape: alacritty_terminal::vte::ansi::CursorShape::Block,
            },
            cursor_char: ' ',
            terminal_bounds: TerminalBounds::default(),
            raw_content_lines: 1,
            cursor_at_line_start: true,
            selection: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Internal events queued for processing during sync()
// ---------------------------------------------------------------------------

#[derive(Debug)]
#[allow(dead_code)]
enum InternalEvent {
    Resize(TerminalBounds),
    Scroll(alacritty_terminal::grid::Scroll),
    Clear,
}

// ---------------------------------------------------------------------------
// Terminal — the main GPUI entity
// ---------------------------------------------------------------------------

enum TerminalType {
    Pty {
        pty_tx: Notifier,
    },
    DisplayOnly,
    /// The PTY lives elsewhere (e.g. in another process or layer): output is
    /// injected with [`Terminal::write_raw_output`], input and size changes
    /// go to the [`RemotePty`].
    Remote(Arc<dyn RemotePty>),
}

/// The far end of a terminal whose PTY is owned by someone else.
pub trait RemotePty: Send + Sync + 'static {
    /// Bytes for the PTY: typed keys, pasted text, the emulator's replies
    /// to queries (cursor position, colors).
    fn write(&self, bytes: &[u8]);
    /// The grid changed size.
    fn resize(&self, cols: u16, rows: u16);
}

/// A terminal backed by the Alacritty terminal emulator.
///
/// This is a GPUI entity that manages:
/// - The Alacritty `Term` state machine
/// - PTY I/O (or display-only mode)
/// - A content snapshot for rendering
pub struct Terminal {
    terminal_type: TerminalType,
    term: Arc<FairMutex<Term<Listener>>>,
    /// Persistent ANSI parser for `write_output` (display-only injection).
    /// Escape sequences can be split across chunks; the parser state must
    /// survive between calls or the tail of a split sequence is mis-parsed.
    display_processor:
        alacritty_terminal::vte::ansi::Processor<alacritty_terminal::vte::ansi::StdSyncHandler>,
    events: VecDeque<InternalEvent>,
    /// The most recent content snapshot, updated by `sync()`.
    pub last_content: TerminalContent,
    /// When the terminal was created.
    started_at: Instant,
    /// The command being executed (if any).
    command: Option<String>,
    /// Exit status of the child process, set when it exits.
    exit_status: Option<Option<i32>>,
    /// When the child process exited.
    exited_at: Option<Instant>,
    /// Background task for the event loop subscription.
    _event_loop_task: Option<Task<()>>,
}

impl EventEmitter<Event> for Terminal {}

impl Terminal {
    // -- Accessors --

    /// Total lines in the terminal (scrollback + visible).
    pub fn total_lines(&self) -> usize {
        self.term.lock_unfair().total_lines()
    }

    /// Number of visible screen lines.
    pub fn screen_lines(&self) -> usize {
        self.term.lock_unfair().screen_lines()
    }

    /// Number of lines that actually have content.  Unlike `total_lines()`
    /// this excludes empty grid rows below the cursor, so embedded
    /// terminals don't show trailing blank space.
    ///
    /// While the process is **running**, returns `cursor_line + 1 +
    /// scrollback` which is stable (monotonically increasing) and avoids
    /// frame-to-frame height oscillation.
    ///
    /// Once the process has **exited** and the cursor sits at column 0
    /// (typical after a trailing newline), the empty cursor line is
    /// trimmed so the final card has no blank row at the bottom.
    pub fn content_lines(&self) -> usize {
        let raw = self.last_content.raw_content_lines;
        if self.has_exited() && self.last_content.cursor_at_line_start && raw > 1 {
            raw - 1
        } else {
            raw
        }
    }

    /// When this terminal was created.
    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    /// The command being executed, if any.
    pub fn command(&self) -> Option<&str> {
        self.command.as_deref()
    }

    /// The exit status, if the child has exited.
    /// `Some(None)` = exited but status unknown, `Some(Some(code))` = exited with code.
    pub fn exit_status(&self) -> Option<Option<i32>> {
        self.exit_status
    }

    /// Whether the child process has exited.
    pub fn has_exited(&self) -> bool {
        self.exit_status.is_some()
    }

    /// How long the child process ran: until it exited, or until now while
    /// it is still running.
    pub fn run_time(&self) -> Duration {
        self.exited_at
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(self.started_at)
    }

    fn record_exit(&mut self, code: Option<i32>, cx: &mut Context<Self>) {
        self.exit_status = Some(code);
        self.exited_at = Some(Instant::now());
        cx.emit(Event::ChildExit(code));
        cx.notify();
    }

    /// Mark the child process as exited. Terminals backed by a real PTY
    /// learn this from `AlacTermEvent::ChildExit`; the display-only
    /// terminals used for backend-streamed tool output have no event loop,
    /// so the backend tells them explicitly when the process ends. No-op if
    /// the exit status was already set.
    pub fn set_exit_status(&mut self, code: Option<i32>, cx: &mut Context<Self>) {
        if self.exit_status.is_some() {
            return;
        }
        self.record_exit(code, cx);
    }

    /// Get the full terminal text content as a string.
    pub fn get_content_text(&self) -> String {
        let term = self.term.lock_unfair();
        let start = AlacPoint::new(term.topmost_line(), Column(0));
        let end = AlacPoint::new(term.bottommost_line(), term.last_column());
        term.bounds_to_string(start, end)
    }

    /// Get the terminal content as styled lines, preserving ANSI color information.
    ///
    /// Each line contains a list of spans, where each span has text and a foreground
    /// color from the terminal emulator. This allows static rendering to preserve
    /// the colored output that was visible in the live terminal.
    pub fn get_styled_content(&self) -> Vec<StyledLine> {
        use alacritty_terminal::grid::Dimensions;

        let term = self.term.lock_unfair();
        let mut lines: Vec<StyledLine> = Vec::new();
        let mut current_line_spans: Vec<StyledSpan> = Vec::new();
        let mut current_text = String::new();
        let mut current_fg = alacritty_terminal::vte::ansi::Color::Named(
            alacritty_terminal::vte::ansi::NamedColor::Foreground,
        );
        let mut current_flags = alacritty_terminal::term::cell::Flags::empty();
        let mut current_raw_line: Option<i32> = None;

        // Iterate over all cells from topmost (scrollback) to bottommost
        let top = term.topmost_line();
        let bottom = term.bottommost_line();
        let last_col = term.last_column();

        for line_idx in top.0..=bottom.0 {
            let line = AlacLine(line_idx);

            // If we're starting a new line, flush the previous one
            if current_raw_line.is_some() && current_raw_line != Some(line_idx) {
                // Flush current span
                if !current_text.is_empty() {
                    current_line_spans.push(StyledSpan {
                        text: std::mem::take(&mut current_text),
                        fg: current_fg,
                        bold: current_flags.contains(alacritty_terminal::term::cell::Flags::BOLD),
                        italic: current_flags
                            .contains(alacritty_terminal::term::cell::Flags::ITALIC),
                        underline: current_flags
                            .contains(alacritty_terminal::term::cell::Flags::UNDERLINE),
                        dim: current_flags.contains(alacritty_terminal::term::cell::Flags::DIM),
                    });
                }
                // Trim trailing whitespace spans from the line
                let trimmed = trim_trailing_whitespace(std::mem::take(&mut current_line_spans));
                lines.push(StyledLine { spans: trimmed });
            }
            current_raw_line = Some(line_idx);

            for col_idx in 0..=last_col.0 {
                let col = Column(col_idx);
                let point = AlacPoint::new(line, col);
                let cell = &term.grid()[point];

                // Skip wide char spacers
                if cell
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER)
                {
                    continue;
                }

                let mut fg = cell.fg;
                let bg = cell.bg;

                // INVERSE flag swaps fg/bg
                if cell
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::INVERSE)
                {
                    fg = bg;
                }

                let style_flags = cell.flags
                    & (alacritty_terminal::term::cell::Flags::BOLD
                        | alacritty_terminal::term::cell::Flags::ITALIC
                        | alacritty_terminal::term::cell::Flags::UNDERLINE
                        | alacritty_terminal::term::cell::Flags::DIM);

                // If the color or style flags changed, start a new span
                if fg != current_fg || style_flags != current_flags {
                    if !current_text.is_empty() {
                        current_line_spans.push(StyledSpan {
                            text: std::mem::take(&mut current_text),
                            fg: current_fg,
                            bold: current_flags
                                .contains(alacritty_terminal::term::cell::Flags::BOLD),
                            italic: current_flags
                                .contains(alacritty_terminal::term::cell::Flags::ITALIC),
                            underline: current_flags
                                .contains(alacritty_terminal::term::cell::Flags::UNDERLINE),
                            dim: current_flags.contains(alacritty_terminal::term::cell::Flags::DIM),
                        });
                    }
                    current_fg = fg;
                    current_flags = style_flags;
                }

                current_text.push(cell.c);
            }
        }

        // Flush remaining span and line
        if !current_text.is_empty() {
            current_line_spans.push(StyledSpan {
                text: std::mem::take(&mut current_text),
                fg: current_fg,
                bold: current_flags.contains(alacritty_terminal::term::cell::Flags::BOLD),
                italic: current_flags.contains(alacritty_terminal::term::cell::Flags::ITALIC),
                underline: current_flags.contains(alacritty_terminal::term::cell::Flags::UNDERLINE),
                dim: current_flags.contains(alacritty_terminal::term::cell::Flags::DIM),
            });
        }
        if !current_line_spans.is_empty() || current_raw_line.is_some() {
            let trimmed = trim_trailing_whitespace(std::mem::take(&mut current_line_spans));
            lines.push(StyledLine { spans: trimmed });
        }

        // Trim trailing empty lines
        while lines
            .last()
            .is_some_and(|l| l.spans.is_empty() || l.spans.iter().all(|s| s.text.trim().is_empty()))
        {
            lines.pop();
        }

        lines
    }

    // -- Mutations --

    /// Queue a resize event. The actual resize happens during `sync()`.
    pub fn set_size(&mut self, new_bounds: TerminalBounds) {
        if self.last_content.terminal_bounds != new_bounds {
            self.events.push_back(InternalEvent::Resize(new_bounds));
        }
    }

    /// Write bytes to the PTY (no-op in display-only mode).
    pub fn write_to_pty(&self, input: impl Into<std::borrow::Cow<'static, [u8]>>) {
        match &self.terminal_type {
            TerminalType::Pty { pty_tx, .. } => pty_tx.notify(input.into()),
            TerminalType::Remote(remote) => remote.write(&input.into()),
            TerminalType::DisplayOnly => {}
        }
    }

    /// Feed output from a PTY owned elsewhere, exactly as it came (no
    /// line-ending conversion: the PTY already did it, and a program in raw
    /// mode means a bare LF).
    pub fn write_raw_output(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        {
            let mut term = self.term.lock();
            self.display_processor.advance(&mut *term, bytes);
        }
        cx.emit(Event::Wakeup);
        cx.notify();
    }

    /// The terminal's modes (application cursor keys, bracketed paste,
    /// alternate screen, ...), as the program set them.
    pub fn mode(&self) -> TermMode {
        *self.term.lock_unfair().mode()
    }

    /// Scroll the view by `lines` (positive: up, into the history).
    pub fn scroll_lines(&mut self, lines: i32) {
        if lines != 0 {
            self.events.push_back(InternalEvent::Scroll(
                alacritty_terminal::grid::Scroll::Delta(lines),
            ));
        }
    }

    /// Scroll back to the bottom, where the cursor is.
    pub fn scroll_to_bottom(&mut self) {
        self.events.push_back(InternalEvent::Scroll(
            alacritty_terminal::grid::Scroll::Bottom,
        ));
    }

    /// How far the view is scrolled up into the history, in lines.
    pub fn display_offset(&self) -> usize {
        self.last_content.display_offset
    }

    // -- Selection --

    /// The grid cell under `position` (window coordinates, as the element
    /// was last laid out) and the half of it the position is in. Positions
    /// outside the grid are clamped to its edge.
    fn grid_point(&self, position: Point<Pixels>, term: &Term<Listener>) -> (AlacPoint, Side) {
        let bounds = self.last_content.terminal_bounds;
        let relative = position - bounds.bounds.origin;
        let last_column = term.last_column().0;
        let last_line = term.screen_lines().saturating_sub(1) as i32;

        let x = f32::from(relative.x) / f32::from(bounds.cell_width);
        let (column, side) = if x < 0. {
            (0, Side::Left)
        } else if x as usize > last_column {
            (last_column, Side::Right)
        } else {
            let side = if x.fract() < 0.5 {
                Side::Left
            } else {
                Side::Right
            };
            (x as usize, side)
        };

        let row = (f32::from(relative.y) / f32::from(bounds.line_height)).floor() as i32;
        let line = row.clamp(0, last_line) - term.grid().display_offset() as i32;
        (AlacPoint::new(Line(line), Column(column)), side)
    }

    /// Start a selection at `position` (window coordinates), replacing any
    /// earlier one.
    pub fn start_selection(&mut self, position: Point<Pixels>, kind: SelectionKind) {
        let term = self.term.clone();
        let mut term = term.lock_unfair();
        let (point, side) = self.grid_point(position, &term);
        let ty = match kind {
            SelectionKind::Simple => SelectionType::Simple,
            SelectionKind::Word => SelectionType::Semantic,
            SelectionKind::Line => SelectionType::Lines,
        };
        term.selection = Some(Selection::new(ty, point, side));
    }

    /// Move the end of the selection to `position` (window coordinates).
    /// Without a selection, start one where the cursor is.
    pub fn extend_selection(&mut self, position: Point<Pixels>) {
        let term = self.term.clone();
        let mut term = term.lock_unfair();
        let (point, side) = self.grid_point(position, &term);
        match term.selection.as_mut() {
            Some(selection) => selection.update(point, side),
            None => {
                let cursor = term.grid().cursor.point;
                let mut selection = Selection::new(SelectionType::Simple, cursor, Side::Left);
                selection.update(point, side);
                term.selection = Some(selection);
            }
        }
    }

    /// Drop the selection.
    pub fn clear_selection(&mut self) {
        self.term.lock_unfair().selection = None;
    }

    /// The selected text, if anything is selected.
    pub fn selected_text(&self) -> Option<String> {
        self.term
            .lock_unfair()
            .selection_to_string()
            .filter(|text| !text.is_empty())
    }

    /// Inject output directly into the terminal emulator (display-only mode).
    /// Also works in PTY mode, but typically used for display-only terminals.
    pub fn write_output(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        // Convert bare LF to CRLF for proper line wrapping without a PTY.
        let mut converted = Vec::with_capacity(bytes.len());
        let mut prev = 0u8;
        for &b in bytes {
            if b == b'\n' && prev != b'\r' {
                converted.push(b'\r');
            }
            converted.push(b);
            prev = b;
        }

        {
            let mut term = self.term.lock();
            self.display_processor.advance(&mut *term, &converted);
        }

        cx.emit(Event::Wakeup);
        cx.notify();
    }

    /// Synchronize the terminal state: process queued events and take a fresh
    /// content snapshot. This should be called during layout/prepaint.
    ///
    /// When `scroll_to_top` is true the viewport is scrolled to the topmost
    /// content *under the same lock* before taking the snapshot.  This is
    /// used by inline/embedded terminals so that any scrollback lines
    /// (which are counted in `total_lines` for height sizing) are included
    /// in the rendered cells.  Doing it under a single lock prevents a PTY
    /// write race between resize and snapshot.
    pub fn sync(&mut self, scroll_to_top: bool, cx: &mut Context<Self>) {
        let term = self.term.clone();
        let mut terminal = term.lock_unfair();

        while let Some(event) = self.events.pop_front() {
            self.process_internal_event(&event, &mut terminal, cx);
        }

        if scroll_to_top {
            terminal.scroll_display(alacritty_terminal::grid::Scroll::Top);
        }

        self.last_content = Self::make_content(&terminal, &self.last_content);
    }

    // -- Event processing --

    fn process_event(&mut self, event: AlacTermEvent, cx: &mut Context<Self>) {
        match event {
            AlacTermEvent::Wakeup => {
                cx.emit(Event::Wakeup);
                cx.notify();
            }
            AlacTermEvent::Title(title) => {
                cx.emit(Event::TitleChanged(title));
            }
            AlacTermEvent::Bell => {
                cx.emit(Event::Bell);
            }
            AlacTermEvent::ChildExit(raw_status) => {
                self.record_exit(Some(raw_status), cx);
            }
            AlacTermEvent::Exit => {
                if self.exit_status.is_none() {
                    self.record_exit(None, cx);
                }
            }
            AlacTermEvent::ClipboardStore(_, _data) => {
                // TODO: integrate with system clipboard if needed
            }
            AlacTermEvent::ClipboardLoad(_, _format) => {
                // TODO: integrate with system clipboard if needed
            }
            AlacTermEvent::PtyWrite(out) => {
                self.write_to_pty(out.into_bytes());
            }
            AlacTermEvent::ColorRequest(index, format) => {
                let color = self.term.lock().colors()[index]
                    .unwrap_or(alacritty_terminal::vte::ansi::Rgb { r: 0, g: 0, b: 0 });
                self.write_to_pty(format(color).into_bytes());
            }
            AlacTermEvent::TextAreaSizeRequest(format) => {
                let size: WindowSize = self.last_content.terminal_bounds.into();
                self.write_to_pty(format(size).into_bytes());
            }
            AlacTermEvent::CursorBlinkingChange
            | AlacTermEvent::MouseCursorDirty
            | AlacTermEvent::ResetTitle => {}
        }
    }

    fn process_internal_event(
        &mut self,
        event: &InternalEvent,
        term: &mut Term<Listener>,
        cx: &mut Context<Self>,
    ) {
        match event {
            InternalEvent::Resize(new_bounds) => {
                let mut bounds = *new_bounds;
                // Ensure minimum dimensions of one cell
                bounds.bounds.size.height = bounds.height().max(bounds.line_height);
                bounds.bounds.size.width = bounds.width().max(bounds.cell_width);

                self.last_content.terminal_bounds = bounds;

                match &self.terminal_type {
                    TerminalType::Pty { pty_tx, .. } => {
                        pty_tx.0.send(Msg::Resize(bounds.into())).ok();
                    }
                    TerminalType::Remote(remote) => {
                        let size: WindowSize = bounds.into();
                        if (size.num_cols as usize, size.num_lines as usize)
                            != (term.columns(), term.screen_lines())
                        {
                            remote.resize(size.num_cols, size.num_lines);
                        }
                    }
                    TerminalType::DisplayOnly => {}
                }

                term.resize(bounds);
            }
            InternalEvent::Clear => {
                Handler::clear_screen(term, ClearMode::Saved);
                cx.emit(Event::Wakeup);
            }
            InternalEvent::Scroll(scroll) => {
                term.scroll_display(*scroll);
            }
        }
    }

    fn make_content(term: &Term<Listener>, last_content: &TerminalContent) -> TerminalContent {
        let content = term.renderable_content();
        let cells: Vec<IndexedCell> = content
            .display_iter
            .map(|ic| IndexedCell {
                point: ic.point,
                cell: ic.cell.clone(),
            })
            .collect();

        // Snapshot cursor state for content_lines calculation.
        let cursor = term.grid().cursor.point;
        let cursor_line = cursor.line.0.max(0) as usize;
        let scrollback = (-term.topmost_line().0).max(0) as usize;

        TerminalContent {
            cells,
            mode: content.mode,
            display_offset: content.display_offset,
            cursor: content.cursor,
            cursor_char: term.grid()[content.cursor.point].c,
            terminal_bounds: last_content.terminal_bounds,
            raw_content_lines: scrollback + cursor_line + 1,
            cursor_at_line_start: cursor.column.0 == 0,
            selection: content.selection,
        }
    }
}

// ---------------------------------------------------------------------------
// TerminalBuilder — factory for creating Terminal entities
// ---------------------------------------------------------------------------

/// Options for creating a new terminal.
#[derive(Default)]
pub struct TerminalOptions {
    /// The command to execute. If `None`, the default shell is used.
    pub command: Option<String>,
    /// Working directory. If `None`, the current directory is used.
    pub working_dir: Option<PathBuf>,
    /// Environment variables to set.
    pub env: Vec<(String, String)>,
    /// Maximum scrollback history lines.
    pub scroll_history: Option<usize>,
}

/// Builder that creates a `Terminal` entity wired to a PTY.
pub struct TerminalBuilder {
    terminal: Terminal,
    events_rx: UnboundedReceiver<AlacTermEvent>,
}

impl TerminalBuilder {
    /// Create a new terminal backed by a real PTY.
    pub fn new(options: TerminalOptions) -> Result<Self> {
        let (events_tx, events_rx) = mpsc::unbounded();

        let scrolling_history = options
            .scroll_history
            .unwrap_or(DEFAULT_SCROLL_HISTORY_LINES)
            .min(MAX_SCROLL_HISTORY_LINES);

        let config = TermConfig {
            scrolling_history,
            ..TermConfig::default()
        };

        // Build the shell command
        let (shell, shell_text) = if let Some(ref cmd) = options.command {
            let shell = tty::Shell::new(
                default_shell_program(),
                vec![shell_command_flag().to_string(), cmd.clone()],
            );
            (Some(shell), Some(cmd.clone()))
        } else {
            (None, None)
        };

        // Disable pagers so commands don't block
        let mut env: Vec<(String, String)> = options.env.clone();
        env.push(("PAGER".into(), String::new()));
        env.push(("GIT_PAGER".into(), "cat".into()));

        let pty_options = tty::Options {
            shell,
            working_directory: options.working_dir.clone(),
            drain_on_exit: true,
            env: env.into_iter().collect(),
            #[cfg(windows)]
            escape_args: true,
        };

        let default_bounds = TerminalBounds::default();
        let pty =
            tty::new(&pty_options, default_bounds.into(), 0).context("Failed to create PTY")?;

        let term = Term::new(config, &default_bounds, Listener(events_tx.clone()));

        let term = Arc::new(FairMutex::new(term));

        let event_loop = EventLoop::new(
            term.clone(),
            Listener(events_tx),
            pty,
            pty_options.drain_on_exit,
            false,
        )
        .context("Failed to create event loop")?;

        let pty_tx = event_loop.channel();
        let _io_thread = event_loop.spawn();

        let terminal = Terminal {
            display_processor: alacritty_terminal::vte::ansi::Processor::new(),
            terminal_type: TerminalType::Pty {
                pty_tx: Notifier(pty_tx),
            },
            term,
            events: VecDeque::new(),
            last_content: TerminalContent::default(),
            started_at: Instant::now(),
            command: shell_text,
            exit_status: None,
            exited_at: None,
            _event_loop_task: None,
        };

        Ok(Self {
            terminal,
            events_rx,
        })
    }

    /// Create a terminal for a PTY owned elsewhere: output is injected via
    /// [`Terminal::write_raw_output`]; typed input, the emulator's replies
    /// and size changes go to `remote`.
    pub fn new_remote(scroll_history: Option<usize>, remote: Arc<dyn RemotePty>) -> Self {
        let mut builder = Self::new_display_only(scroll_history);
        builder.terminal.terminal_type = TerminalType::Remote(remote);
        builder
    }

    /// Create a display-only terminal (no PTY). Output is injected via
    /// `Terminal::write_output()`.
    pub fn new_display_only(scroll_history: Option<usize>) -> Self {
        let (events_tx, events_rx) = mpsc::unbounded();

        let scrolling_history = scroll_history
            .unwrap_or(DEFAULT_SCROLL_HISTORY_LINES)
            .min(MAX_SCROLL_HISTORY_LINES);

        let config = TermConfig {
            scrolling_history,
            ..TermConfig::default()
        };

        let term = Term::new(config, &TerminalBounds::default(), Listener(events_tx));

        let term = Arc::new(FairMutex::new(term));

        let terminal = Terminal {
            display_processor: alacritty_terminal::vte::ansi::Processor::new(),
            terminal_type: TerminalType::DisplayOnly,
            term,
            events: VecDeque::new(),
            last_content: TerminalContent::default(),
            started_at: Instant::now(),
            command: None,
            exit_status: None,
            exited_at: None,
            _event_loop_task: None,
        };

        Self {
            terminal,
            events_rx,
        }
    }

    /// Subscribe to the event loop and return the finished `Terminal`.
    /// This must be called within a `Context<Terminal>` (i.e., inside `cx.new()`).
    pub fn subscribe(mut self, cx: &mut Context<Terminal>) -> Terminal {
        let mut terminal = self.terminal;

        let task = cx.spawn(async move |this, cx| {
            while let Some(event) = self.events_rx.next().await {
                let is_wakeup = matches!(event, AlacTermEvent::Wakeup);

                let result = this.update(cx, |terminal, cx| {
                    terminal.process_event(event, cx);
                });

                if result.is_err() {
                    break;
                }

                // Batch: drain any pending events without awaiting
                if is_wakeup {
                    while let Ok(event) = self.events_rx.try_recv() {
                        let result = this.update(cx, |terminal, cx| {
                            terminal.process_event(event, cx);
                        });
                        if result.is_err() {
                            return;
                        }
                    }
                }
            }
        });

        terminal._event_loop_task = Some(task);
        terminal
    }
}

// ---------------------------------------------------------------------------
// Platform helpers
// ---------------------------------------------------------------------------

fn default_shell_program() -> String {
    #[cfg(unix)]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
    }
    #[cfg(windows)]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())
    }
}

fn shell_command_flag() -> &'static str {
    #[cfg(unix)]
    {
        "-c"
    }
    #[cfg(windows)]
    {
        "/C"
    }
}

// Styled terminal output for static rendering lives in the gpui-free
// `terminal_output` crate; re-exported here for the rendering-side consumers.
use terminal_output::trim_trailing_whitespace;
pub use terminal_output::{StyledLine, StyledSpan, get_indexed_color_rgb};

#[cfg(test)]
mod selection_tests {
    use super::*;
    use gpui_kit::{AppContext as _, Entity, TestAppContext, point, size};

    /// A 40×10 grid of 5×10 px cells whose top left is at (100, 50).
    fn terminal_with(text: &[u8], cx: &mut TestAppContext) -> Entity<Terminal> {
        let terminal = cx.new(|cx| TerminalBuilder::new_display_only(None).subscribe(cx));
        terminal.update(cx, |terminal, cx| {
            terminal.set_size(TerminalBounds::new(
                px(10.),
                px(5.),
                Bounds::new(point(px(100.), px(50.)), size(px(200.), px(100.))),
            ));
            terminal.sync(false, cx);
            terminal.write_output(text, cx);
            terminal.sync(false, cx);
        });
        terminal
    }

    /// The middle of a cell.
    fn cell(column: usize, line: usize) -> Point<Pixels> {
        point(
            px(100. + column as f32 * 5. + 1.),
            px(50. + line as f32 * 10. + 5.),
        )
    }

    #[gpui_kit::test]
    fn dragging_selects_the_cells_in_between(cx: &mut TestAppContext) {
        let terminal = terminal_with(b"hello world\nsecond line", cx);
        terminal.update(cx, |terminal, cx| {
            terminal.start_selection(cell(6, 0), SelectionKind::Simple);
            terminal.extend_selection(cell(11, 0));
            assert_eq!(terminal.selected_text().as_deref(), Some("world"));

            terminal.sync(false, cx);
            assert!(terminal.last_content.selection.is_some());

            terminal.extend_selection(cell(6, 1));
            assert_eq!(terminal.selected_text().as_deref(), Some("world\nsecond"));

            terminal.clear_selection();
            assert_eq!(terminal.selected_text(), None);
        });
    }

    #[gpui_kit::test]
    fn a_click_alone_selects_nothing(cx: &mut TestAppContext) {
        let terminal = terminal_with(b"hello world", cx);
        terminal.update(cx, |terminal, _| {
            terminal.start_selection(cell(2, 0), SelectionKind::Simple);
            assert_eq!(terminal.selected_text(), None);
        });
    }

    #[gpui_kit::test]
    fn double_and_triple_clicks_select_words_and_lines(cx: &mut TestAppContext) {
        let terminal = terminal_with(b"hello world\nsecond line", cx);
        terminal.update(cx, |terminal, _| {
            terminal.start_selection(cell(8, 0), SelectionKind::Word);
            assert_eq!(terminal.selected_text().as_deref(), Some("world"));

            terminal.start_selection(cell(2, 1), SelectionKind::Line);
            assert_eq!(terminal.selected_text().as_deref(), Some("second line\n"));
        });
    }
}
