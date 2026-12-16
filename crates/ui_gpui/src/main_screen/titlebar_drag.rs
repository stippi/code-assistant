//! Moving the window by its title bar.
//!
//! The window draws its own title bar, and the session's name in it turns
//! into a text field for renaming. Left to macOS, a press anywhere in the
//! title bar area moves the window, so selecting the name with the mouse
//! dragged the window instead. The window therefore tells macOS to leave
//! the title bar alone (`app_owns_titlebar_drag`) and moves itself here: a
//! press on empty title bar space followed by a drag of a few pixels moves
//! the window, and a double-click zooms or minimizes it, as the system
//! setting says. A press that a control already handled (the text field
//! marks its presses so) never moves the window.

use gpui_kit::{
    App, DispatchPhase, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    Window,
};
use std::cell::Cell;
use std::rc::Rc;

/// How far the pointer must travel with the button held before the window
/// moves, so a slightly unsteady click on a button stays a click.
const MOVE_THRESHOLD: f32 = 3.;

/// Where a press on empty title bar space happened, while the button is
/// still held.
pub type Press = Rc<Cell<Option<Point<Pixels>>>>;

/// Whether the pointer at `now` has moved far enough from the press at
/// `from` to move the window.
fn moved_enough(from: Point<Pixels>, now: Point<Pixels>) -> bool {
    let (dx, dy) = (f32::from(now.x - from.x), f32::from(now.y - from.y));
    dx * dx + dy * dy >= MOVE_THRESHOLD * MOVE_THRESHOLD
}

/// A press on the title bar (the bubble phase reaches it after every
/// control on top of it).
pub fn on_press(press: &Press, event: &MouseDownEvent, window: &mut Window) {
    if window.default_prevented() {
        press.set(None);
        return;
    }
    if event.click_count == 2 {
        press.set(None);
        window.titlebar_double_click();
        return;
    }
    press.set(Some(event.position));
}

/// Window-wide pointer listeners: once a held press on the title bar has
/// moved far enough, the window moves; a release ends it.
pub fn track(press: Press, window: &mut Window) {
    let moving = press.clone();
    window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, _: &mut App| {
        if phase != DispatchPhase::Capture {
            return;
        }
        let Some(from) = moving.get() else {
            return;
        };
        if e.pressed_button != Some(MouseButton::Left) {
            moving.set(None);
        } else if moved_enough(from, e.position) {
            moving.set(None);
            window.start_window_move();
        }
    });
    window.on_mouse_event(move |e: &MouseUpEvent, phase, _, _: &mut App| {
        if phase == DispatchPhase::Capture && e.button == MouseButton::Left {
            press.set(None);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::moved_enough;
    use gpui_kit::{point, px};

    #[test]
    fn a_small_wobble_is_still_a_click() {
        let from = point(px(10.), px(10.));
        assert!(!moved_enough(from, point(px(11.), px(11.))));
        assert!(moved_enough(from, point(px(13.), px(10.))));
        assert!(moved_enough(from, point(px(10.), px(6.))));
    }
}
