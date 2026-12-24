//! Text selection over [`DiffRows`](crate::diff::rows::DiffRows) chunks,
//! shared by the right panel's views. A view keeps one [`LineSelection`] and
//! builds each chunk's [`RowSelection`] with [`row_selection`]; the element
//! reports pointer positions as [`TextPos`]es (flat line, character), which
//! `key` ties to one file. A selection never spans files.
//!
//! A drag over the text selects characters; a click, or a drag over the
//! line numbers, selects whole lines.

use crate::diff::rows::{EndCallback, PosCallback, RowSelection, Span, TextPos};
use gpui_kit::{App, Context, FocusHandle, Hsla, Window};

use std::ops::Range;
use std::rc::Rc;

/// A selection from `anchor` to `head` (either may come first) in the file
/// named by `key`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selected<K> {
    pub key: K,
    pub anchor: TextPos,
    pub head: TextPos,
}

impl<K> Selected<K> {
    /// Inclusive `(low, high)` line range.
    pub fn range(&self) -> (usize, usize) {
        let (a, h) = (self.anchor.line, self.head.line);
        (a.min(h), a.max(h))
    }

    /// What the selection covers: characters, or whole lines after a
    /// click or with an end on the line numbers.
    pub fn span(&self) -> Span {
        Span::between(self.anchor, self.head)
    }
}

/// The selection state of one view.
#[derive(Debug)]
pub(crate) struct LineSelection<K> {
    selected: Option<Selected<K>>,
    /// Whether the pointer button is down for an in-progress drag.
    dragging: bool,
}

impl<K> Default for LineSelection<K> {
    fn default() -> Self {
        Self {
            selected: None,
            dragging: false,
        }
    }
}

impl<K: Clone + PartialEq> LineSelection<K> {
    pub fn get(&self) -> Option<&Selected<K>> {
        self.selected.as_ref()
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn clear(&mut self) {
        self.selected = None;
        self.dragging = false;
    }

    /// Drop the selection when `keep` rejects its file.
    pub fn retain(&mut self, keep: impl FnOnce(&K) -> bool) {
        if self.selected.as_ref().is_some_and(|s| !keep(&s.key)) {
            self.clear();
        }
    }

    /// Start a selection at `pos` of `key`, replacing any previous one.
    /// With `extend` (shift held) and a selection in the same file, move its
    /// head instead.
    pub fn begin(&mut self, key: K, pos: TextPos, extend: bool) {
        match &mut self.selected {
            Some(sel) if extend && sel.key == key => sel.head = pos,
            _ => {
                self.selected = Some(Selected {
                    key,
                    anchor: pos,
                    head: pos,
                })
            }
        }
        self.dragging = true;
    }

    /// Move the head to `pos` while a drag in `key` is in progress; returns
    /// whether anything changed.
    pub fn extend(&mut self, key: &K, pos: TextPos) -> bool {
        if !self.dragging {
            return false;
        }
        match &mut self.selected {
            Some(sel) if &sel.key == key && sel.head != pos => {
                sel.head = pos;
                true
            }
            _ => false,
        }
    }

    /// End the drag; the selection itself stays.
    pub fn end(&mut self) {
        self.dragging = false;
    }

    /// What of `key` to paint as selected.
    pub fn highlight(&self, key: &K) -> Span {
        self.selected
            .as_ref()
            .filter(|s| &s.key == key)
            .map(Selected::span)
            .unwrap_or_default()
    }
}

/// A view that owns a [`LineSelection`].
pub(crate) trait SelectsLines: 'static + Sized {
    type Key: Clone + PartialEq + 'static;

    fn line_selection(&mut self) -> &mut LineSelection<Self::Key>;
}

/// How a chunk paints: the selected flat lines (from
/// [`LineSelection::highlight`]) and the commented ones.
pub(crate) struct ChunkMarks {
    pub highlight: Span,
    pub color: Hsla,
    pub marked: Vec<Range<usize>>,
    pub mark_color: Hsla,
    /// Set for the chunk holding the selection's last row; see
    /// [`RowSelection::anchor`].
    pub anchor: Option<Rc<std::cell::Cell<Option<gpui_kit::Bounds<gpui_kit::Pixels>>>>>,
}

/// The [`RowSelection`] for one chunk of `key`'s rows starting at flat line
/// `base_line`, wired to the view's [`LineSelection`]. Pressing focuses
/// `focus` (so copy shortcuts reach the view); shift-press extends the
/// selection.
pub(crate) fn row_selection<V: SelectsLines>(
    key: V::Key,
    base_line: usize,
    marks: ChunkMarks,
    focus: FocusHandle,
    cx: &Context<V>,
) -> RowSelection {
    // The element's closures are 'static: they reach the view through a weak
    // handle, so they never keep it alive.
    let entity = cx.entity().downgrade();
    let on_start: PosCallback = {
        let entity = entity.clone();
        let key = key.clone();
        Rc::new(move |pos, window: &mut Window, cx: &mut App| {
            window.focus(&focus, cx);
            let extend = window.modifiers().shift;
            entity
                .update(cx, |view, cx| {
                    view.line_selection().begin(key.clone(), pos, extend);
                    cx.notify();
                })
                .ok();
        })
    };
    let on_drag: PosCallback = {
        let entity = entity.clone();
        Rc::new(move |pos, _window, cx| {
            entity
                .update(cx, |view, cx| {
                    if view.line_selection().extend(&key, pos) {
                        cx.notify();
                    }
                })
                .ok();
        })
    };
    let on_end: EndCallback = Rc::new(move |_window, cx| {
        entity
            .update(cx, |view, cx| {
                view.line_selection().end();
                cx.notify();
            })
            .ok();
    });
    RowSelection {
        base_line,
        highlight: marks.highlight,
        color: marks.color,
        marked: marks.marked,
        mark_color: marks.mark_color,
        anchor: marks.anchor,
        gutter_add: None,
        on_start,
        on_drag,
        on_end,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(line: usize, column: usize) -> TextPos {
        TextPos {
            line,
            column: Some(column),
        }
    }

    #[test]
    fn begin_extend_and_highlight() {
        let mut sel = LineSelection::default();
        sel.begin("a", TextPos::line(5), false);
        assert!(sel.extend(&"a", TextPos::line(8)));
        assert!(
            !sel.extend(&"b", TextPos::line(9)),
            "a drag never crosses files"
        );
        sel.end();
        assert!(!sel.extend(&"a", TextPos::line(2)), "no drag after release");
        assert_eq!(sel.get().unwrap().range(), (5, 8));
        assert_eq!(sel.highlight(&"a"), Span::lines(5..9));
        assert_eq!(sel.highlight(&"b"), Span::default());
    }

    #[test]
    fn shift_press_extends_in_the_same_file_only() {
        let mut sel = LineSelection::default();
        sel.begin("a", TextPos::line(5), false);
        sel.end();
        sel.begin("a", TextPos::line(9), true);
        assert_eq!(sel.get().unwrap().range(), (5, 9));
        sel.begin("b", TextPos::line(3), true);
        assert_eq!(sel.get().unwrap().range(), (3, 3));
        sel.retain(|k| *k == "a");
        assert!(sel.get().is_none());
    }

    #[test]
    fn a_drag_over_text_selects_characters() {
        let mut sel = LineSelection::default();
        // Backwards, from line 4 to line 2.
        sel.begin("a", at(4, 3), false);
        sel.extend(&"a", at(2, 7));
        let span = sel.highlight(&"a");
        assert_eq!(span.lines, 2..5);
        assert_eq!(span.columns, Some((7, 3)));
        assert_eq!(span.slice(2, "let value = 1;"), "ue = 1;");
        assert_eq!(span.slice(3, "middle"), "middle");
        assert_eq!(span.slice(4, "end of it"), "end");

        // Within one line.
        sel.begin("a", at(1, 4), false);
        sel.extend(&"a", at(1, 9));
        assert_eq!(sel.highlight(&"a").slice(1, "let value = 1;"), "value");
    }

    #[test]
    fn a_click_or_the_line_numbers_select_whole_lines() {
        let mut sel = LineSelection::default();
        sel.begin("a", at(3, 5), false);
        assert_eq!(sel.highlight(&"a"), Span::lines(3..4), "a click");
        sel.extend(&"a", TextPos::line(6));
        assert_eq!(
            sel.highlight(&"a"),
            Span::lines(3..7),
            "dragged to the numbers"
        );
    }
}
