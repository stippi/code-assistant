//! The conversation's column while the sidebars move.

use crate::test_support::{MainScreenTest, TestCore};
use code_assistant_core::mocks::MockLLMProvider;
use gpui_kit::{Pixels, TestAppContext, px, size};
use llm::Message;
use std::time::Duration;

/// The width of the conversation's rows.
fn column_width(test: &mut MainScreenTest) -> Pixels {
    test.cx
        .debug_bounds("transcript-column")
        .unwrap()
        .size
        .width
}

/// The width of the rows once everything rests; the composer lines up with
/// them then (while a sidebar slides, it fits the space it has).
fn resting_column_width(test: &mut MainScreenTest) -> Pixels {
    test.settle();
    let row = test.cx.debug_bounds("transcript-column").unwrap();
    let composer = test.cx.debug_bounds("composer-column").unwrap();
    assert_eq!(
        (row.left(), row.right()),
        (composer.left(), composer.right())
    );
    row.size.width
}

/// A sliding sidebar must not change the column on every frame: every row
/// would wrap its text again in each of them. The column takes the width the
/// sidebars rest at, once.
#[gpui_kit::test]
fn the_column_takes_its_width_once_while_a_sidebar_slides(cx: &mut TestAppContext) {
    let core = TestCore::new(MockLLMProvider::new(Vec::new()).into_factory());
    let session_id = core.create_session();
    core.store()
        .update_entry(&session_id, |session| {
            session.add_message(Message::new_user("a question ".repeat(60).as_str()));
            Ok(())
        })
        .unwrap();
    let mut test = MainScreenTest::with_core(cx, core);
    test.gpui.cmd_load_session(session_id, None);
    test.wait_until("the message is shown", |test| {
        test.shows("transcript-column")
    });

    test.cx.simulate_resize(size(px(1400.), px(900.)));
    test.main_screen.update(&mut test.cx, |screen, cx| {
        screen.sidebar_collapsed = false;
        screen.right_sidebar_collapsed = false;
        cx.notify();
    });
    assert_eq!(resting_column_width(&mut test), px(668.));

    for (toggle_left, expected) in [(false, 942.), (true, 1190.), (true, 942.), (false, 668.)] {
        test.main_screen.update(&mut test.cx, |screen, cx| {
            if toggle_left {
                screen.toggle_project_sidebar(cx);
            } else {
                screen.toggle_right_sidebar(cx);
            }
        });
        // Frames in the middle of the animation.
        for _ in 0..3 {
            test.cx.executor().advance_clock(Duration::from_millis(50));
            test.cx.update(|window, cx| window.simulate_next_frame(cx));
            test.cx.run_until_parked();
            assert!(test.main_screen.read_with(&test.cx, |screen, _| {
                screen.left_animator.is_animating() || screen.right_animator.is_animating()
            }));
            assert_eq!(column_width(&mut test), px(expected));
        }
        assert_eq!(resting_column_width(&mut test), px(expected));
    }
}

/// Dragging the review panel's edge keeps the column until the handle is
/// let go.
#[gpui_kit::test]
fn the_column_keeps_its_width_while_the_review_panel_is_dragged(cx: &mut TestAppContext) {
    let core = TestCore::new(MockLLMProvider::new(Vec::new()).into_factory());
    let session_id = core.create_session();
    core.store()
        .update_entry(&session_id, |session| {
            session.add_message(Message::new_user("a question ".repeat(60).as_str()));
            Ok(())
        })
        .unwrap();
    let mut test = MainScreenTest::with_core(cx, core);
    test.gpui.cmd_load_session(session_id, None);
    test.wait_until("the message is shown", |test| {
        test.shows("transcript-column")
    });

    test.cx.simulate_resize(size(px(1400.), px(900.)));
    test.main_screen.update(&mut test.cx, |screen, cx| {
        screen.sidebar_collapsed = true;
        screen.right_sidebar_collapsed = false;
        cx.notify();
    });
    let before = resting_column_width(&mut test);

    test.main_screen.update(&mut test.cx, |screen, cx| {
        screen.right_sidebar_resizing = true;
        screen.right_sidebar_width += px(200.);
        cx.notify();
    });
    test.settle();
    assert_eq!(column_width(&mut test), before);

    test.main_screen.update(&mut test.cx, |screen, cx| {
        screen.right_sidebar_resizing = false;
        cx.notify();
    });
    assert!(resting_column_width(&mut test) < before);
}
