//! The rows of a diff as one element: backgrounds, gutter numbers and
//! text painted directly, instead of three or four layout nodes per row.
//! With a diff card in view, laying those nodes out was the largest part of
//! a frame (see docs/frame-profiling.md); here taffy sees one node per
//! chunk and the text system's line cache does the rest.
//!
//! A row has one cell (stacked) or two side by side (split: the old file's
//! line left, the new file's right, either may be empty). Text wraps, or
//! stays on one line and scrolls sideways with a [`HScroll`] that all rows
//! of a file share; the line numbers stay in place.

use gpui_kit::{
    App, AvailableSpace, Bounds, ContentMask, DispatchPhase, Element, GlobalElementId,
    HighlightStyle, Hsla, InspectorElementId, LayoutId, Length, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent, ShapedLine, SharedString, Size,
    Style, TextAlign, TextRun, TextStyle, Window, WrappedLine, fill, point, px, relative, size,
};
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// One row, ready to paint.
pub(crate) struct DiffRow {
    pub text: SharedString,
    /// Sorted, non-overlapping, within `text`.
    pub highlights: Vec<(Range<usize>, HighlightStyle)>,
    pub background: Option<Hsla>,
    /// A thin bar at the left edge (added / removed rows).
    pub edge: Option<Hsla>,
    pub color: Hsla,
    /// Line number text (already padded to the gutter width) and its color.
    pub gutter: Option<(SharedString, Hsla)>,
}

/// One side of a row and the line it shows, counted from
/// [`RowSelection::base_line`].
pub(crate) struct RowCell {
    pub row: DiffRow,
    pub line: usize,
}

/// A row's cells: the left one only when stacked.
pub(crate) type RowCells = [Option<RowCell>; 2];

/// Horizontal layout of the rows (of each column), in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RowGeometry {
    /// Width of the gutter column; zero without one.
    pub gutter_width: Pixels,
    /// Left padding of the gutter text inside the gutter.
    pub gutter_left: Pixels,
    /// Padding left and right of the text.
    pub content_left: Pixels,
    pub content_right: Pixels,
}

impl RowGeometry {
    fn text_inset(&self) -> Pixels {
        self.gutter_width + self.content_left + self.content_right
    }
}

/// How far unwrapped rows are scrolled sideways, shared by all elements
/// showing one file, and the widest text they have shown. (Atomics: a
/// file's state is built off the UI thread.)
#[derive(Clone, Default, Debug)]
pub(crate) struct HScroll(Arc<HScrollState>);

#[derive(Default, Debug)]
struct HScrollState {
    /// `f32` bits, in pixels.
    offset: AtomicU32,
    widest: AtomicU32,
}

fn load(value: &AtomicU32) -> Pixels {
    px(f32::from_bits(value.load(Ordering::Relaxed)))
}

fn store(value: &AtomicU32, pixels: Pixels) {
    value.store(f32::from(pixels).to_bits(), Ordering::Relaxed);
}

impl HScroll {
    pub fn offset(&self) -> Pixels {
        load(&self.0.offset)
    }

    fn note_width(&self, width: Pixels) {
        if width > load(&self.0.widest) {
            store(&self.0.widest, width);
        }
    }

    /// Scroll by `delta` (positive: the text moves right) where `visible`
    /// of the widest text shows; whether the offset changed.
    fn scroll_by(&self, delta: Pixels, visible: Pixels) -> bool {
        let max = (load(&self.0.widest) - visible).max(px(0.));
        let offset = (self.offset() - delta).clamp(px(0.), max);
        let changed = offset != self.offset();
        store(&self.0.offset, offset);
        changed
    }
}

/// A flat line index, for the "+" over the line numbers.
pub(crate) type LineCallback = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// A place in the rows' text: a flat line (`base_line` plus the line of the
/// cell), and the byte offset in that line's text, or `None` for the whole
/// line (a press on the line numbers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextPos {
    pub line: usize,
    pub column: Option<usize>,
}

impl TextPos {
    /// The whole line `line`.
    pub fn line(line: usize) -> Self {
        Self { line, column: None }
    }
}

/// Makes a [`DiffRows`] participate in text selection. The element maps a
/// pointer position to a [`TextPos`] and reports it through the callbacks;
/// the owner keeps the actual selection and hands back the [`Span`] to paint
/// as selected.
pub(crate) type PosCallback = Rc<dyn Fn(TextPos, &mut Window, &mut App)>;

/// What a selection covers, in flat lines: whole lines, or characters from
/// a byte offset in the first line to one in the last.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Span {
    pub lines: Range<usize>,
    /// Where the characters start (in the first line) and end (in the
    /// last); `None` for whole lines.
    pub columns: Option<(usize, usize)>,
}

impl Span {
    /// The whole lines `lines`.
    #[cfg(test)]
    pub fn lines(lines: Range<usize>) -> Self {
        Self {
            lines,
            columns: None,
        }
    }

    /// What a selection from `anchor` to `head` (either may come first)
    /// covers: characters when both ends lie on text and differ, else
    /// whole lines (a click, or an end on the line numbers).
    pub fn between(anchor: TextPos, head: TextPos) -> Self {
        let lines = anchor.line.min(head.line)..anchor.line.max(head.line) + 1;
        let columns = anchor.column.zip(head.column).and_then(|(a, h)| {
            let (a, h) = ((anchor.line, a), (head.line, h));
            let (start, end) = (a.min(h), a.max(h));
            (start != end).then_some((start.1, end.1))
        });
        Self { lines, columns }
    }

    /// The selected text, given the texts of the span's lines in order.
    pub fn text<'a>(&self, texts: impl IntoIterator<Item = &'a str>) -> String {
        self.lines
            .clone()
            .zip(texts)
            .map(|(line, text)| self.slice(line, text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// What of `line` (whose text is `len` bytes long) is selected: `None`
    /// when nothing, else the bytes and whether the selection goes on past
    /// the line's end.
    pub fn on_line(&self, line: usize, len: usize) -> Option<(Range<usize>, bool)> {
        if !self.lines.contains(&line) {
            return None;
        }
        let last = line + 1 == self.lines.end;
        let Some((start, end)) = self.columns else {
            return Some((0..len, true));
        };
        let start = if line == self.lines.start {
            start.min(len)
        } else {
            0
        };
        let end = if last { end.min(len) } else { len };
        Some((start..end.max(start), !last))
    }

    /// `text`'s selected part, for a line `line` of the span.
    pub fn slice<'a>(&self, line: usize, text: &'a str) -> &'a str {
        match self.on_line(line, text.len()) {
            Some((range, _)) => text.get(range).unwrap_or(text),
            None => "",
        }
    }
}

/// Reports that a selection drag has ended.
pub(crate) type EndCallback = Rc<dyn Fn(&mut Window, &mut App)>;

/// The "+" that shows over a row's line number under the pointer. Pressing
/// it starts a selection like any press (a drag makes it a range); the owner
/// is told, so it can act when the button is released.
#[derive(Clone)]
pub(crate) struct GutterAdd {
    /// Off while it would only be in the way (a drag, an open comment box).
    pub show: bool,
    pub color: Hsla,
    pub glyph: Hsla,
    pub on_press: LineCallback,
    /// The button went up anywhere.
    pub on_release: EndCallback,
    /// The pointer moved to another line number: paint again.
    pub repaint: EndCallback,
}

/// Where a row's "+" sits: at the left of its gutter.
fn plus_bounds(column_left: Pixels, row_top: Pixels, line_height: Pixels) -> Bounds<Pixels> {
    let side = line_height.min(px(18.));
    Bounds::new(
        point(column_left + px(3.), row_top + (line_height - side) / 2.),
        size(side, side),
    )
}

#[derive(Clone)]
pub(crate) struct RowSelection {
    /// What a cell's `line` counts from.
    pub base_line: usize,
    /// What to paint as selected, in flat lines.
    pub highlight: Span,
    /// Highlight color (usually the theme's selection background).
    pub color: Hsla,
    /// Flat lines carrying a comment, marked by a bar at the left edge.
    pub marked: Vec<Range<usize>>,
    pub mark_color: Hsla,
    /// Receives the window bounds of the row showing the last highlighted
    /// line when painted, so the owner can float things next to the
    /// selection's end.
    pub anchor: Option<Rc<Cell<Option<Bounds<Pixels>>>>>,
    /// Pointer pressed on a row: the flat line under it.
    /// Offers the "+" over the line numbers.
    pub gutter_add: Option<GutterAdd>,
    pub on_start: PosCallback,
    /// Pointer dragged over a row while the button is held.
    pub on_drag: PosCallback,
    /// Button released (anywhere) — ends the drag.
    pub on_end: EndCallback,
}

pub(crate) struct DiffRows {
    rows: Rc<Vec<RowCells>>,
    /// 1 (stacked) or 2 (split).
    columns: usize,
    geometry: RowGeometry,
    /// Fills the side of a split row that shows no line.
    empty: Option<Hsla>,
    /// `None`: lines wrap; else they scroll sideways together.
    scroll: Option<HScroll>,
    /// Filled by the measure closure, read by prepaint and paint.
    cell: LayoutCell,
    /// Present when the rows are selectable; drives highlight painting and
    /// pointer handling in [`DiffRows::paint`].
    selection: Option<RowSelection>,
}

impl DiffRows {
    /// Stacked rows; row `i` shows line `i`.
    pub fn new(rows: Vec<DiffRow>, geometry: RowGeometry) -> Self {
        let rows = rows
            .into_iter()
            .enumerate()
            .map(|(line, row)| [Some(RowCell { row, line }), None])
            .collect();
        Self::with_cells(rows, 1, geometry)
    }

    /// Rows of two cells side by side; `empty` fills a missing one.
    pub fn split(rows: Vec<RowCells>, geometry: RowGeometry, empty: Hsla) -> Self {
        Self {
            empty: Some(empty),
            ..Self::with_cells(rows, 2, geometry)
        }
    }

    fn with_cells(rows: Vec<RowCells>, columns: usize, geometry: RowGeometry) -> Self {
        Self {
            rows: Rc::new(rows),
            columns,
            geometry,
            empty: None,
            scroll: None,
            cell: Rc::default(),
            selection: None,
        }
    }

    /// Keep each line on one row; they scroll sideways with `scroll`.
    pub(crate) fn unwrapped(mut self, scroll: HScroll) -> Self {
        self.scroll = Some(scroll);
        self
    }

    /// Enable text selection on these rows.
    pub(crate) fn selectable(mut self, selection: RowSelection) -> Self {
        self.selection = Some(selection);
        self
    }

    #[cfg(test)]
    fn layout_cell(&self) -> LayoutCell {
        self.cell.clone()
    }
}

/// The row whose band contains the absolute `y`, clamped to
/// `[0, row_count)`. `tops` holds the absolute top of each row plus a final
/// bottom (so it has `row_count + 1` entries).
fn row_at(tops: &[Pixels], row_count: usize, y: Pixels) -> usize {
    if row_count == 0 {
        return 0;
    }
    tops[..row_count]
        .iter()
        .rposition(|&top| y >= top)
        .unwrap_or(0)
        .min(row_count - 1)
}

/// The line of the cell in `column`, else of the row's other cell.
fn line_of(cells: &RowCells, column: usize) -> Option<usize> {
    let pick = |c: usize| cells.get(c).and_then(|cell| cell.as_ref()).map(|c| c.line);
    pick(column).or_else(|| pick(1 - column.min(1)))
}

/// Shaped rows for one width.
#[derive(Default)]
pub(crate) struct RowsLayout {
    pub line_height: Pixels,
    pub rows: Vec<RowLayout>,
    pub width: Pixels,
    pub height: Pixels,
    /// The widest cell's text plus its padding.
    pub widest: Pixels,
}

pub(crate) struct CellLayout {
    pub lines: Vec<WrappedLine>,
    pub gutter: Option<ShapedLine>,
}

pub(crate) struct RowLayout {
    pub cells: [Option<CellLayout>; 2],
    pub height: Pixels,
}

impl RowLayout {
    /// Visual lines of the first cell after wrapping.
    #[cfg(test)]
    pub fn line_count(&self) -> usize {
        self.cells[0].as_ref().map_or(0, |cell| {
            cell.lines
                .iter()
                .map(|line| line.wrap_boundaries.len() + 1)
                .sum()
        })
    }
}

/// Filled by the measure closure, read by `paint`.
pub(crate) type LayoutCell = Rc<RefCell<Option<RowsLayout>>>;

/// The text runs of a row: `default` (with the row's color) where nothing is
/// highlighted, `default` refined by the highlight elsewhere. They cover the
/// text exactly.
pub(crate) fn row_runs(
    text_len: usize,
    default: &TextStyle,
    highlights: &[(Range<usize>, HighlightStyle)],
) -> Vec<TextRun> {
    let mut runs = Vec::with_capacity(highlights.len() * 2 + 1);
    let mut ix = 0;
    for (range, highlight) in highlights {
        let range = range.start.max(ix)..range.end.min(text_len);
        if range.start >= range.end {
            continue;
        }
        if ix < range.start {
            runs.push(default.to_run(range.start - ix));
        }
        runs.push(default.clone().highlight(*highlight).to_run(range.len()));
        ix = range.end;
    }
    if ix < text_len {
        runs.push(default.to_run(text_len - ix));
    }
    runs
}

/// The text style the rows are shaped with, taken while the ancestors' styles
/// are still on the window's stack.
struct RowTextStyle {
    style: TextStyle,
    font_size: Pixels,
    line_height: Pixels,
}

impl RowTextStyle {
    fn capture(window: &Window) -> Self {
        let style = window.text_style();
        Self {
            font_size: style.font_size.to_pixels(window.rem_size()),
            line_height: window.line_height(),
            style,
        }
    }
}

/// What the rows are laid out by besides the width.
#[derive(Clone, Copy)]
struct Shape {
    columns: usize,
    geometry: RowGeometry,
    wrap: bool,
}

fn layout_rows(
    rows: &[RowCells],
    shape: Shape,
    width: Option<Pixels>,
    text: &RowTextStyle,
    window: &mut Window,
) -> RowsLayout {
    let RowTextStyle {
        style: text_style,
        font_size,
        line_height,
    } = text;
    let (font_size, line_height) = (*font_size, *line_height);
    let geometry = shape.geometry;
    let column_width = width.map(|width| width / shape.columns as f32);
    let wrap_width = column_width
        .filter(|_| shape.wrap)
        .map(|width| (width - geometry.text_inset()).max(px(0.)));
    let mut layout = RowsLayout {
        line_height,
        rows: Vec::with_capacity(rows.len()),
        width: width.unwrap_or_default(),
        height: px(0.),
        widest: px(0.),
    };
    for cells in rows {
        let mut height = line_height;
        let mut laid = [None, None];
        for (column, cell) in cells.iter().enumerate().take(shape.columns) {
            let Some(RowCell { row, .. }) = cell else {
                continue;
            };
            let mut style = text_style.clone();
            style.color = row.color;
            let runs = row_runs(row.text.len(), &style, &row.highlights);
            let lines = window
                .text_system()
                .shape_text(row.text.clone(), font_size, &runs, wrap_width, None)
                .map(|lines| lines.into_vec())
                .unwrap_or_default();
            let gutter = row.gutter.as_ref().map(|(text, color)| {
                let mut style = text_style.clone();
                style.color = *color;
                window.text_system().shape_line(
                    text.clone(),
                    font_size,
                    &[style.to_run(text.len())],
                    None,
                )
            });
            let text_width = lines
                .iter()
                .map(|line| line.size(line_height).width)
                .fold(px(0.), Pixels::max);
            layout.widest = layout
                .widest
                .max(text_width + geometry.content_left + geometry.content_right);
            height = height.max(
                lines
                    .iter()
                    .map(|line| line.size(line_height).height)
                    .fold(px(0.), |a, b| a + b),
            );
            laid[column] = Some(CellLayout { lines, gutter });
        }
        layout.height += height;
        layout.rows.push(RowLayout {
            cells: laid,
            height,
        });
    }
    if width.is_none() {
        layout.width = (layout.widest + geometry.gutter_width) * shape.columns as f32;
    }
    layout
}

/// Where a column's parts go, from the element's bounds.
struct ColumnFrame {
    left: Pixels,
    width: Pixels,
}

#[allow(clippy::too_many_arguments)]
fn paint_rows(
    rows: &[RowCells],
    layout: &RowsLayout,
    shape: Shape,
    empty: Option<Hsla>,
    scroll: Pixels,
    bounds: Bounds<Pixels>,
    selection: Option<&RowSelection>,
    window: &mut Window,
    cx: &mut App,
) {
    let geometry = shape.geometry;
    let line_height = layout.line_height;
    let column_width = bounds.size.width / shape.columns as f32;
    let flat = |line: usize| selection.map_or(line, |sel| sel.base_line + line);
    let mut y = bounds.origin.y;
    for (cells, row_layout) in rows.iter().zip(&layout.rows) {
        let height = row_layout.height;
        let columns = cells.iter().zip(&row_layout.cells).take(shape.columns);
        for (column, (cell, cell_layout)) in columns.enumerate() {
            let frame = ColumnFrame {
                left: bounds.origin.x + column_width * column as f32,
                width: column_width,
            };
            let band = |width: Pixels| Bounds::new(point(frame.left, y), size(width, height));
            let (Some(cell), Some(cell_layout)) = (cell, cell_layout) else {
                if let Some(empty) = empty {
                    window.paint_quad(fill(band(frame.width), empty));
                }
                continue;
            };
            let row = &cell.row;
            let line = flat(cell.line);
            if let Some(background) = row.background {
                window.paint_quad(fill(band(frame.width), background));
            }
            if let Some(edge) = row.edge {
                window.paint_quad(fill(band(px(2.)), edge));
            }
            // Selection sits above the add/delete tint but below the glyphs,
            // so the selected text stays readable.
            let code = Bounds::new(
                point(frame.left + geometry.gutter_width, y),
                size((frame.width - geometry.gutter_width).max(px(0.)), height),
            );
            let text_origin: Point<Pixels> =
                point(code.origin.x + geometry.content_left - scroll, y);
            if let Some(sel) = selection {
                match sel.highlight.on_line(line, row.text.len()) {
                    Some(_) if sel.highlight.columns.is_none() => {
                        window.paint_quad(fill(band(frame.width), sel.color));
                    }
                    Some((bytes, past_end)) => paint_characters(
                        cell_layout.lines.first(),
                        bytes,
                        past_end,
                        text_origin,
                        code,
                        line_height,
                        sel.color,
                        window,
                    ),
                    None => {}
                }
                if sel.marked.iter().any(|range| range.contains(&line)) {
                    window.paint_quad(fill(band(px(3.)), sel.mark_color));
                }
            }
            if let Some(gutter) = &cell_layout.gutter {
                _ = gutter.paint(
                    point(frame.left + geometry.gutter_left, y),
                    line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            let mut origin = text_origin;
            window.with_content_mask(Some(ContentMask { bounds: code }), |window| {
                for line in &cell_layout.lines {
                    _ = line.paint_background(
                        origin,
                        line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                    _ = line.paint(origin, line_height, TextAlign::Left, None, window, cx);
                    origin.y += line.size(line_height).height;
                }
            });
        }
        y += height;
    }
}

/// Paint the selected `bytes` of a row's `line` (its text starting at
/// `origin`) inside `code`; with `past_end` the selection goes on to the next
/// line, so it reaches the right edge.
#[allow(clippy::too_many_arguments)]
fn paint_characters(
    line: Option<&WrappedLine>,
    bytes: Range<usize>,
    past_end: bool,
    origin: Point<Pixels>,
    code: Bounds<Pixels>,
    line_height: Pixels,
    color: Hsla,
    window: &mut Window,
) {
    let at = |index: usize| {
        line.and_then(|line| line.position_for_index(index, line_height))
            .unwrap_or_default()
    };
    let (start, end) = (at(bytes.start), at(bytes.end));
    let right = code.right();
    let mut paint = |left: Pixels, right: Pixels, top: Pixels| {
        if right > left {
            let bounds = Bounds::new(point(left, origin.y + top), size(right - left, line_height));
            window.with_content_mask(Some(ContentMask { bounds: code }), |window| {
                window.paint_quad(fill(bounds, color));
            });
        }
    };
    let end_x = |x: Pixels| if past_end { right } else { origin.x + x };
    if start.y == end.y {
        paint(origin.x + start.x, end_x(end.x), start.y);
        return;
    }
    // Wrapped: the rest of the first visual line, whole lines between, the
    // start of the last.
    paint(origin.x + start.x, right, start.y);
    let mut top = start.y + line_height;
    while top < end.y {
        paint(origin.x, right, top);
        top += line_height;
    }
    paint(origin.x, end_x(end.x), end.y);
}

fn paint_plus(bounds: Bounds<Pixels>, add: &GutterAdd, window: &mut Window) {
    window.paint_quad(fill(bounds, add.color).corner_radii(px(4.)));
    let center = bounds.center();
    let (arm, thickness) = (bounds.size.width * 0.3, px(1.5));
    for size in [size(arm * 2., thickness), size(thickness, arm * 2.)] {
        let origin = point(center.x - size.width / 2., center.y - size.height / 2.);
        window.paint_quad(fill(Bounds::new(origin, size), add.glyph));
    }
}

impl DiffRows {
    fn shape(&self) -> Shape {
        Shape {
            columns: self.columns,
            geometry: self.geometry,
            wrap: self.scroll.is_none(),
        }
    }
}

impl Element for DiffRows {
    type RequestLayoutState = LayoutCell;
    /// Selectable or scrolling rows take the pointer through a hitbox, so
    /// something floating above them (a selection pill) keeps its clicks.
    type PrepaintState = Option<gpui_kit::Hitbox>;

    fn id(&self) -> Option<gpui_kit::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, LayoutCell) {
        let cell = self.cell.clone();
        let rows = self.rows.clone();
        let shape = self.shape();
        // The measure closure runs in taffy's layout pass, when the enclosing
        // elements' text styles are no longer on the window: read them now.
        let text = RowTextStyle::capture(window);
        let style = Style {
            size: Size {
                width: relative(1.).into(),
                height: Length::Auto,
            },
            ..Style::default()
        };
        let layout_id = window.request_measured_layout(style, {
            let cell = cell.clone();
            move |known, available, window, _cx| {
                let width = known.width.or(match available.width {
                    AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                });
                let layout = layout_rows(&rows, shape, width, &text, window);
                let measured = size(layout.width, layout.height);
                *cell.borrow_mut() = Some(layout);
                measured
            }
        });
        (layout_id, cell)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut LayoutCell,
        window: &mut Window,
        _: &mut App,
    ) -> Option<gpui_kit::Hitbox> {
        (self.selection.is_some() || self.scroll.is_some())
            .then(|| window.insert_hitbox(bounds, gpui_kit::HitboxBehavior::Normal))
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        cell: &mut LayoutCell,
        hitbox: &mut Option<gpui_kit::Hitbox>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let borrow = cell.borrow();
        let Some(layout) = borrow.as_ref() else {
            return;
        };
        let shape = self.shape();
        let offset = self.scroll.as_ref().map_or(px(0.), HScroll::offset);

        paint_rows(
            &self.rows,
            layout,
            shape,
            self.empty,
            offset,
            bounds,
            self.selection.as_ref(),
            window,
            cx,
        );

        let column_width = bounds.size.width / shape.columns as f32;
        if let Some(scroll) = self.scroll.clone() {
            scroll.note_width(layout.widest);
            let visible = column_width - shape.geometry.gutter_width;
            let line_height = layout.line_height;
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
                let hovered = hitbox
                    .as_ref()
                    .map_or(bounds.contains(&e.position), |h| h.is_hovered(window));
                if phase != DispatchPhase::Bubble || !hovered {
                    return;
                }
                let delta = e.delta.pixel_delta(line_height);
                // Mostly sideways: the rows take it, the list stays put.
                if delta.x.abs() > delta.y.abs() {
                    if scroll.scroll_by(delta.x, visible) {
                        window.refresh();
                    }
                    cx.stop_propagation();
                }
            });
        }

        // Pointer handling for selectable rows. The absolute top of each row
        // (plus a final bottom) lets the listeners below map a pointer y to a
        // row without re-reading the layout at event time.
        if let Some(sel) = &self.selection {
            let mut tops = Vec::with_capacity(layout.rows.len() + 1);
            let mut y = bounds.origin.y;
            for row in &layout.rows {
                tops.push(y);
                y += row.height;
            }
            tops.push(y);
            if let Some(anchor) = &sel.anchor
                && let Some(last) = sel.highlight.lines.end.checked_sub(1)
                && let Some(row) = self.rows.iter().position(|cells| {
                    cells
                        .iter()
                        .flatten()
                        .any(|cell| sel.base_line + cell.line == last)
                })
            {
                anchor.set(Some(Bounds::new(
                    point(bounds.origin.x, tops[row]),
                    size(bounds.size.width, tops[row + 1] - tops[row]),
                )));
            }
            let tops = Rc::new(tops);
            let base = sel.base_line;
            let row_count = layout.rows.len();
            let line_height = layout.line_height;
            let gutter_add = sel.gutter_add.clone();
            let (on_start, on_drag, on_end) = (
                sel.on_start.clone(),
                sel.on_drag.clone(),
                sel.on_end.clone(),
            );
            drop(borrow);
            // The place in the text under a pointer position: its character
            // over text, the whole line over the line numbers.
            let rows = self.rows.clone();
            let columns = shape.columns;
            let line_tops = tops.clone();
            // The shaped text, read when the pointer moves.
            let texts = cell.clone();
            let geometry = shape.geometry;
            let scroll = self.scroll.clone();
            let line_at = Rc::new(move |position: Point<Pixels>| {
                let row = row_at(&line_tops, row_count, position.y);
                let column = (((position.x - bounds.origin.x) / column_width).floor() as usize)
                    .min(columns - 1);
                let cells = rows.get(row)?;
                let line = base + line_of(cells, column)?;
                let left = bounds.origin.x + column_width * column as f32;
                let over_text = cells.get(column).is_some_and(Option::is_some)
                    && position.x >= left + geometry.gutter_width;
                if !over_text {
                    return Some(TextPos::line(line));
                }
                let offset = scroll.as_ref().map_or(px(0.), HScroll::offset);
                let origin = point(
                    left + geometry.gutter_width + geometry.content_left - offset,
                    line_tops[row],
                );
                let texts = texts.borrow();
                let text = texts
                    .as_ref()
                    .and_then(|layout| layout.rows.get(row))
                    .and_then(|row| row.cells.get(column)?.as_ref())
                    .and_then(|cell| cell.lines.first());
                let index = text.map_or(0, |text| {
                    text.closest_index_for_position(position - origin, line_height)
                        .unwrap_or_else(|closest| closest)
                });
                Some(TextPos {
                    line,
                    column: Some(index),
                })
            });

            // The line number under a pointer position, if it has a row: its
            // line and where its "+" sits.
            let plus_at = {
                let (rows, tops) = (self.rows.clone(), tops.clone());
                let gutter_width = shape.geometry.gutter_width;
                Rc::new(move |position: Point<Pixels>| {
                    if !bounds.contains(&position) {
                        return None;
                    }
                    let row = row_at(&tops, row_count, position.y);
                    let column = (((position.x - bounds.origin.x) / column_width).floor() as usize)
                        .min(columns - 1);
                    let left = bounds.origin.x + column_width * column as f32;
                    let cell = rows.get(row)?.get(column)?.as_ref()?;
                    (position.x < left + gutter_width)
                        .then(|| (base + cell.line, plus_bounds(left, tops[row], line_height)))
                })
            };
            let is_over = {
                let hitbox = hitbox.clone();
                move |position: Point<Pixels>, window: &Window| {
                    hitbox
                        .as_ref()
                        .map_or(bounds.contains(&position), |h| h.is_hovered(window))
                }
            };

            let mut painted_plus = None;
            if let Some(add) = gutter_add.as_ref().filter(|add| add.show) {
                let position = window.mouse_position();
                if is_over(position, window)
                    && let Some((line, plus)) = plus_at(position)
                {
                    paint_plus(plus, add, window);
                    painted_plus = Some(line);
                }
            }

            let line_down = line_at.clone();
            let press_over = is_over.clone();
            let press_plus = plus_at.clone();
            let press_add = gutter_add.clone();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble
                    || e.button != MouseButton::Left
                    || !press_over(e.position, window)
                {
                    return;
                }
                if let Some(add) = press_add.as_ref().filter(|add| add.show)
                    && let Some((line, plus)) = press_plus(e.position)
                    && plus.contains(&e.position)
                {
                    (add.on_press)(line, window, cx);
                } else if let Some(pos) = line_down(e.position) {
                    on_start(pos, window, cx);
                }
            });

            let move_add = gutter_add.clone();
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                if e.pressed_button == Some(MouseButton::Left)
                    && bounds.contains(&e.position)
                    && let Some(pos) = line_at(e.position)
                {
                    on_drag(pos, window, cx);
                }
                if let Some(add) = move_add.as_ref().filter(|add| add.show) {
                    let under = is_over(e.position, window)
                        .then(|| plus_at(e.position).map(|(line, _)| line))
                        .flatten();
                    if under != painted_plus {
                        (add.repaint)(window, cx);
                    }
                }
            });

            window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && e.button == MouseButton::Left {
                    on_end(window, cx);
                    if let Some(add) = &gutter_add {
                        (add.on_release)(window, cx);
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{
        Context, IntoElement, ParentElement as _, Render, Styled as _, TestAppContext,
        VisualTestContext, div, red, white,
    };

    #[test]
    fn a_pointer_maps_to_a_row_and_a_cell() {
        // Three rows at tops 0,10,20 with bottom 30.
        let tops = [px(0.), px(10.), px(20.), px(30.)];
        assert_eq!(row_at(&tops, 3, px(5.)), 0);
        assert_eq!(row_at(&tops, 3, px(10.)), 1);
        assert_eq!(row_at(&tops, 3, px(25.)), 2);
        // Above the first row and below the last clamp to the ends.
        assert_eq!(row_at(&tops, 3, px(-5.)), 0);
        assert_eq!(row_at(&tops, 3, px(999.)), 2);
        assert_eq!(row_at(&[px(0.)], 0, px(5.)), 0);

        let cell = |line| {
            Some(RowCell {
                row: rows(&["x"]).pop().unwrap(),
                line,
            })
        };
        assert_eq!(line_of(&[cell(4), cell(9)], 1), Some(9));
        // An empty side stands for the other one.
        assert_eq!(line_of(&[cell(4), None], 1), Some(4));
        assert_eq!(line_of(&[None, cell(9)], 0), Some(9));
        assert_eq!(line_of(&[None, None], 0), None);
    }

    #[test]
    fn sideways_scrolling_stays_within_the_widest_text() {
        let scroll = HScroll::default();
        scroll.note_width(px(300.));
        assert!(scroll.scroll_by(px(-50.), px(200.)));
        assert_eq!(scroll.offset(), px(50.));
        assert!(scroll.scroll_by(px(-500.), px(200.)));
        assert_eq!(scroll.offset(), px(100.));
        assert!(!scroll.scroll_by(px(-1.), px(200.)));
        assert!(scroll.scroll_by(px(500.), px(200.)));
        assert_eq!(scroll.offset(), px(0.));
    }

    #[test]
    fn row_runs_cover_the_text_exactly() {
        let style = TextStyle::default();
        let red_style = HighlightStyle {
            color: Some(red()),
            ..Default::default()
        };
        let runs = row_runs(10, &style, &[(2..4, red_style), (4..7, red_style)]);
        assert_eq!(
            runs.iter().map(|r| r.len).collect::<Vec<_>>(),
            vec![2, 2, 3, 3]
        );
        assert_eq!(runs[1].color, red());
        assert_eq!(runs[3].color, style.color);

        // Out-of-range and overlapping highlights are clipped, never counted twice.
        let runs = row_runs(5, &style, &[(3..9, red_style), (2..4, red_style)]);
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), 5);
        assert!(row_runs(0, &style, &[]).is_empty());
    }

    struct Root;

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    fn rows(texts: &[&str]) -> Vec<DiffRow> {
        texts
            .iter()
            .map(|text| DiffRow {
                text: SharedString::from(text.to_string()),
                highlights: Vec::new(),
                background: Some(red()),
                edge: None,
                color: white(),
                gutter: Some(("12".into(), white())),
            })
            .collect()
    }

    const GEOMETRY: RowGeometry = RowGeometry {
        gutter_width: px(30.),
        gutter_left: px(6.),
        content_left: px(4.),
        content_right: px(12.),
    };

    #[gpui_kit::test]
    fn rows_shape_with_the_enclosing_text_style(cx: &mut TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| Root);
        let cx: &mut VisualTestContext = cx;
        let element = DiffRows::new(rows(&["abc"]), GEOMETRY);
        let cell = element.layout_cell();
        // The measure closure runs during taffy's layout pass, after the
        // ancestors' text styles were popped; the rows must have captured
        // them in `request_layout`.
        cx.draw(point(px(0.), px(0.)), size(px(600.), px(400.)), |_, _| {
            div().text_size(px(10.)).line_height(px(15.)).child(element)
        });
        let layout = cell.borrow();
        let layout = layout.as_ref().expect("measured");
        assert_eq!(layout.line_height, px(15.));
        let cell = layout.rows[0].cells[0].as_ref().unwrap();
        assert_eq!(cell.lines[0].unwrapped_layout.font_size, px(10.));
    }

    #[gpui_kit::test]
    fn rows_take_one_line_each_and_wrap_when_narrow(cx: &mut TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| Root);
        let cx: &mut VisualTestContext = cx;
        let long = "x".repeat(200);
        let (cell, _) = cx.draw(point(px(0.), px(0.)), size(px(600.), px(400.)), |_, _| {
            DiffRows::new(rows(&["short", "another"]), GEOMETRY)
        });
        {
            let layout = cell.borrow();
            let layout = layout.as_ref().expect("measured");
            assert_eq!(layout.rows.len(), 2);
            assert!(layout.rows.iter().all(|row| row.line_count() == 1));
            assert_eq!(layout.height, layout.line_height * 2.);
            assert_eq!(layout.width, px(600.));
        }

        let (cell, _) = cx.draw(point(px(0.), px(0.)), size(px(120.), px(400.)), |_, _| {
            DiffRows::new(rows(&[long.as_str()]), GEOMETRY)
        });
        let layout = cell.borrow();
        let layout = layout.as_ref().expect("measured");
        let lines = layout.rows[0].line_count();
        assert!(lines > 1, "{lines} lines");
        assert_eq!(layout.height, layout.line_height * lines as f32);
    }

    #[gpui_kit::test]
    fn unwrapped_rows_keep_one_line_and_split_rows_take_the_taller_cell(cx: &mut TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| Root);
        let cx: &mut VisualTestContext = cx;
        let long = "x".repeat(200);
        let (cell, _) = cx.draw(point(px(0.), px(0.)), size(px(120.), px(400.)), |_, _| {
            DiffRows::new(rows(&[long.as_str()]), GEOMETRY).unwrapped(HScroll::default())
        });
        {
            let layout = cell.borrow();
            let layout = layout.as_ref().expect("measured");
            assert_eq!(layout.rows[0].line_count(), 1);
            assert!(layout.widest > px(120.));
        }

        let pair = |left: &str, right: &str| {
            let mut texts = rows(&[left, right]);
            let right = texts.pop().unwrap();
            let left = texts.pop().unwrap();
            [
                Some(RowCell { row: left, line: 0 }),
                Some(RowCell {
                    row: right,
                    line: 1,
                }),
            ]
        };
        let (cell, _) = cx.draw(point(px(0.), px(0.)), size(px(240.), px(400.)), |_, _| {
            DiffRows::split(vec![pair("short", long.as_str())], GEOMETRY, white())
        });
        let layout = cell.borrow();
        let layout = layout.as_ref().expect("measured");
        let right = layout.rows[0].cells[1].as_ref().unwrap();
        let wrapped: usize = right
            .lines
            .iter()
            .map(|l| l.wrap_boundaries.len() + 1)
            .sum();
        assert!(wrapped > 1);
        assert_eq!(layout.rows[0].height, layout.line_height * wrapped as f32);
    }

    /// Rows `texts`, selectable; every reported place lands in `seen`.
    struct Pick {
        texts: Vec<&'static str>,
        seen: Rc<RefCell<Vec<TextPos>>>,
        cell: Rc<RefCell<Option<LayoutCell>>>,
    }

    impl Render for Pick {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let record = |seen: &Rc<RefCell<Vec<TextPos>>>| -> PosCallback {
                let seen = seen.clone();
                Rc::new(move |pos, _, _| seen.borrow_mut().push(pos))
            };
            let element = DiffRows::new(rows(&self.texts), GEOMETRY).selectable(RowSelection {
                base_line: 0,
                highlight: Span::default(),
                color: red(),
                marked: Vec::new(),
                mark_color: red(),
                anchor: None,
                gutter_add: None,
                on_start: record(&self.seen),
                on_drag: record(&self.seen),
                on_end: Rc::new(|_, _| {}),
            });
            *self.cell.borrow_mut() = Some(element.layout_cell());
            div().size_full().child(element)
        }
    }

    #[gpui_kit::test]
    fn a_drag_over_the_text_reports_characters_and_the_numbers_whole_lines(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::{Modifiers, MouseButton};
        let seen = Rc::new(RefCell::new(Vec::new()));
        let cell = Rc::new(RefCell::new(None));
        let (_, cx) = cx.add_window_view(|_, _| Pick {
            texts: vec!["let value = 1;", "second"],
            seen: seen.clone(),
            cell: cell.clone(),
        });
        let cx: &mut VisualTestContext = cx;
        cx.run_until_parked();
        // Where character `index` of row `row` sits, from the rows' own layout.
        let at = |row: usize, index: usize| {
            let cell = cell.borrow();
            let layout = cell.as_ref().unwrap().borrow();
            let layout = layout.as_ref().expect("measured");
            let line_height = layout.line_height;
            let line = &layout.rows[row].cells[0].as_ref().unwrap().lines[0];
            let x = line.position_for_index(index, line_height).unwrap().x;
            point(
                GEOMETRY.gutter_width + GEOMETRY.content_left + x + px(1.),
                line_height * (row as f32 + 0.5),
            )
        };
        let (from, to) = (at(0, 4), at(1, 3));
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        let gutter = point(px(10.), from.y);
        cx.simulate_mouse_down(gutter, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(gutter, MouseButton::Left, Modifiers::none());

        let pos = |line, column| TextPos {
            line,
            column: Some(column),
        };
        assert_eq!(
            *seen.borrow(),
            vec![pos(0, 4), pos(1, 3), TextPos::line(0)],
            "a press and drag over the text, then a press on the numbers"
        );
    }
}
