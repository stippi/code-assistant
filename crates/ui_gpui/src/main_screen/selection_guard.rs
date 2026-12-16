//! Keep a text selection on the side of the window where it started, and
//! tidy tables in what is copied.
//!
//! The window has one text selection, which runs through every selectable
//! text in document order. A drag that starts in the chat and slips over the
//! right panel therefore goes on selecting the Markdown shown in the Files
//! view, and the other way round. [`fence`] covers the right panel: while a
//! text selection drag that started on one side is over the other, the
//! pointer moves do not reach the selection, so it stays where the drag
//! began. Other drags (resizing the panel, dragging a file into the chat)
//! do not start on selectable text and pass unchanged.
//!
//! [`copy_tidied`] catches the copy shortcut before the text views do: when
//! the selection holds parts of a Markdown table, the copy keeps only the
//! selected cells (see [`crate::shared::copied_tables`]).

use crate::shared::copied_tables;
use gpui_kit::base::TextSelection;
use gpui_kit::{
    App, Bounds, ClipboardItem, DispatchPhase, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Styled, Window, canvas,
};
use std::cell::Cell;
use std::rc::Rc;

/// Where the current text selection drag started: `Some(true)` inside the
/// fenced area, `Some(false)` outside it, `None` without such a drag.
pub type DragOrigin = Rc<Cell<Option<bool>>>;

/// Whether a move to a point `inside` (or not) the fenced area must be held
/// back from a selection drag that started at `origin`.
fn crosses(origin: Option<bool>, inside: bool) -> bool {
    origin.is_some_and(|started_inside| started_inside != inside)
}

/// An empty layer over its parent (which must be positioned) that fences
/// it off from text selection drags started outside it, and fences the
/// rest of the window off from those started inside. The strip of
/// `skip_left` at its left edge (a resize handle) is not fenced.
pub fn fence(origin: DragOrigin, skip_left: Pixels) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds: Bounds<Pixels>, _, window: &mut Window, _: &mut App| {
            let inside = move |position: Point<Pixels>| bounds.contains(&position);
            let on_handle = move |position: Point<Pixels>| {
                inside(position) && position.x < bounds.left() + skip_left
            };
            let down = origin.clone();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Capture || e.button != MouseButton::Left {
                    return;
                }
                let selecting = !on_handle(e.position)
                    && TextSelection::is_selectable_at(e.position, window, cx);
                down.set(selecting.then(|| inside(e.position)));
            });
            let moving = origin.clone();
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                if e.pressed_button != Some(MouseButton::Left) {
                    moving.set(None);
                } else if crosses(moving.get(), inside(e.position)) {
                    cx.stop_propagation();
                }
            });
            window.on_mouse_event(move |e: &MouseUpEvent, phase, _, _| {
                if phase == DispatchPhase::Capture && e.button == MouseButton::Left {
                    origin.set(None);
                }
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// The copy shortcut: when the window's text selection holds parts of a
/// Markdown table, copy only the selected cells. Anything else (nothing
/// selected, no table, a text field in focus) goes on to the usual copy.
pub fn copy_tidied(window: &mut Window, cx: &mut App) {
    let in_text_field = window
        .context_stack()
        .iter()
        .any(|context| context.contains("Input"));
    if in_text_field {
        return;
    }
    let text = TextSelection::selected_text(window, cx).trim().to_owned();
    if text.is_empty() {
        return;
    }
    let tidied = copied_tables::tidy(&text);
    if tidied != text {
        cx.write_to_clipboard(ClipboardItem::new_string(tidied));
        cx.stop_propagation();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::AppContext as _;
    use gpui_kit::component::text::TextView;
    use gpui_kit::prelude::FluentBuilder as _;
    use gpui_kit::{
        Context, InteractiveElement as _, Modifiers, ParentElement as _, Render, TestAppContext,
        VisualTestContext, div, px,
    };

    /// Text on the left, more text on the right, the right side fenced off
    /// (or not).
    struct Sides {
        fenced: bool,
        origin: DragOrigin,
    }

    impl Render for Sides {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let side = |id: &'static str, text: &'static str| {
                div()
                    .debug_selector(move || id.to_owned())
                    .child(TextView::markdown(id, text).selectable(true))
            };
            div()
                .size_full()
                .flex()
                .child(div().w(px(300.)).child(side("left", "Words in the chat")))
                .child(
                    div()
                        .relative()
                        .w(px(300.))
                        .child(side("right", "Words in the files"))
                        .when(self.fenced, |d| d.child(fence(self.origin.clone(), px(6.)))),
                )
        }
    }

    /// The selected text after a drag from the left text to the right one.
    fn drag_across(fenced: bool, cx: &mut TestAppContext) -> String {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| {
            let sides = cx.new(|_| Sides {
                fenced,
                origin: DragOrigin::default(),
            });
            gpui_kit::component::Root::new(sides, window, cx)
        });
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let left = cx.debug_bounds("left").expect("left text");
        let right = cx.debug_bounds("right").expect("right text");
        let from = gpui_kit::point(left.left() + px(4.), left.center().y);
        let to = gpui_kit::point(right.left() + px(60.), right.center().y);
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        let edge = gpui_kit::point(left.right() - px(2.), left.center().y);
        cx.simulate_mouse_move(edge, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.update(TextSelection::selected_text)
    }

    #[gpui_kit::test]
    fn a_drag_from_the_chat_does_not_select_in_the_panel(cx: &mut TestAppContext) {
        let fenced = drag_across(true, cx);
        assert!(
            fenced.starts_with("Words in the chat"),
            "selected: {fenced:?}"
        );
        assert_eq!(fenced.matches("Words").count(), 1, "selected: {fenced:?}");
    }

    #[gpui_kit::test]
    fn without_the_fence_the_drag_runs_into_the_panel(cx: &mut TestAppContext) {
        // The window-wide selection this guards against.
        let open = drag_across(false, cx);
        assert_eq!(open.matches("Words").count(), 2, "selected: {open:?}");
    }

    #[test]
    fn only_a_selection_drag_that_changed_sides_is_held_back() {
        assert!(!crosses(None, true), "no selection drag");
        assert!(!crosses(Some(false), false), "chat drag over the chat");
        assert!(crosses(Some(false), true), "chat drag over the panel");
        assert!(crosses(Some(true), false), "panel drag over the chat");
        assert!(!crosses(Some(true), true), "panel drag over the panel");
    }
}
