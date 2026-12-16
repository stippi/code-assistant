//! Renaming the viewed session from its name in the title bar.

use crate::test_support::{MainScreenTest, TestCore};
use code_assistant_core::mocks::MockLLMProvider;
use code_assistant_core::persistence::ChatSession;
use gpui_kit::TestAppContext;

fn screen(cx: &mut TestAppContext) -> MainScreenTest {
    let llm = MockLLMProvider::new(vec![]).streaming().into_factory();
    MainScreenTest::with_core(cx, TestCore::new(llm))
}

fn stored(test: &MainScreenTest, session_id: &str) -> ChatSession {
    let core = test.core.as_ref().expect("a test with a core");
    core.store()
        .load_chat_session(session_id)
        .unwrap()
        .expect("the session is stored")
}

#[gpui_kit::test]
fn enter_renames_the_session(cx: &mut TestAppContext) {
    let mut test = screen(cx);
    let session_id = test.open_new_session();

    let title = test.cx.debug_bounds("session-title").unwrap();
    test.click("session-title");
    // The field lies where the title was, as wide as its text.
    let field = test.cx.debug_bounds("session-title-input").unwrap();
    assert_eq!(field.origin, title.origin);
    assert_eq!(field.size.height, title.size.height);
    // The field opens with the old name selected; typing replaces it.
    test.cx.simulate_input("Chosen name");
    let grown = test.cx.debug_bounds("session-title-input").unwrap();
    assert!(grown.size.width > field.size.width);
    test.cx.simulate_keystrokes("enter");
    test.wait_until("the name is stored", |test| {
        stored(test, &session_id).name == "Chosen name"
    });

    assert!(stored(&test, &session_id).name_set_by_user);
    assert!(!test.shows("session-title-input"));
    assert!(test.shows("session-title"));
}

#[gpui_kit::test]
fn escape_keeps_the_old_name(cx: &mut TestAppContext) {
    let mut test = screen(cx);
    let session_id = test.open_new_session();

    test.click("session-title");
    test.cx.simulate_input("Discarded");
    test.cx.simulate_keystrokes("escape");
    test.settle();

    assert!(!test.shows("session-title-input"));
    let session = stored(&test, &session_id);
    assert_eq!(session.name, "");
    assert!(!session.name_set_by_user);
}

/// Press at `from`, drag to `to` in a few steps, release.
fn drag(
    test: &mut MainScreenTest,
    from: gpui_kit::Point<gpui_kit::Pixels>,
    to: gpui_kit::Point<gpui_kit::Pixels>,
) {
    let (left, none) = (gpui_kit::MouseButton::Left, gpui_kit::Modifiers::none());
    test.cx.simulate_mouse_down(from, left, none);
    for step in 1..=4 {
        let x = from.x + (to.x - from.x) * (step as f32 / 4.);
        test.cx
            .simulate_mouse_move(gpui_kit::point(x, from.y), left, none);
    }
    test.cx.simulate_mouse_up(to, left, none);
    test.settle();
}

#[gpui_kit::test]
fn dragging_in_the_field_selects_text_instead_of_moving_the_window(cx: &mut TestAppContext) {
    let mut test = screen(cx);
    let session_id = test.open_new_session();

    test.click("session-title");
    test.cx.simulate_input("A rather long name");
    // From inside the field's text to its end. Moving the window here would
    // panic: the test window cannot move.
    let field = test.cx.debug_bounds("session-title-input").unwrap();
    let y = field.center().y;
    drag(
        &mut test,
        gpui_kit::point(field.left() + gpui_kit::px(20.), y),
        gpui_kit::point(field.right() - gpui_kit::px(4.), y),
    );
    assert!(test.shows("session-title-input"), "still renaming");

    // The drag selected the end of the name; typing replaces it.
    test.cx.simulate_input("X");
    test.cx.simulate_keystrokes("enter");
    test.wait_until("the name is stored", |test| {
        stored(test, &session_id).name_set_by_user
    });
    let name = stored(&test, &session_id).name;
    assert!(name.starts_with('A') && name.ends_with('X'), "{name:?}");
    assert!(name.len() < "A rather long nameX".len(), "{name:?}");
}

#[gpui_kit::test]
#[should_panic(expected = "not implemented")]
fn dragging_empty_title_bar_space_moves_the_window(cx: &mut TestAppContext) {
    let mut test = screen(cx);
    test.open_new_session();
    // The test window cannot move: the attempt panics, which proves it.
    let title = test.cx.debug_bounds("session-title").unwrap();
    let empty = gpui_kit::point(title.right() + gpui_kit::px(40.), title.center().y);
    drag(
        &mut test,
        empty,
        gpui_kit::point(empty.x + gpui_kit::px(30.), empty.y),
    );
}
