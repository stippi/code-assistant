//! The session sidebar as the main screen feeds it.

use crate::test_support::MainScreenTest;
use code_assistant_core::ui::UiEvent;
use gpui_kit::TestAppContext;

#[gpui_kit::test]
fn saved_projects_show_before_the_first_session_exists(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    // Replace what the machine's projects.json holds.
    *test.gpui.persisted_projects.lock().unwrap() = ["proj".to_string()].into();

    // A fresh store: the listing arrives, and it is empty.
    test.push(UiEvent::UpdateChatList {
        sessions: Vec::new(),
    });

    let folders = test.main_screen.read_with(&test.cx, |screen, cx| {
        screen.project_sidebar.read(cx).folder_projects()
    });
    assert_eq!(folders, vec![Some("proj".to_string())]);
}

fn session(id: &str, age_secs: u64) -> code_assistant_core::persistence::ChatMetadata {
    let at = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
    code_assistant_core::persistence::ChatMetadata {
        id: id.to_string(),
        name: id.into(),
        created_at: at,
        updated_at: at,
        message_count: 1,
        total_usage: Default::default(),
        last_usage: Default::default(),
        tokens_limit: None,
        tool_syntax: code_assistant_core::types::ToolSyntax::Native,
        initial_project: "proj".to_string(),
        branch: None,
        plan_collapsed: false,
        is_resumable: false,
    }
}

#[gpui_kit::test]
fn active_sessions_keep_the_order_the_user_drags_them_into(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    let list = |sessions| UiEvent::UpdateChatList { sessions };
    test.push(list(vec![
        session("old", 30),
        session("mid", 20),
        session("new", 10),
    ]));
    let inbox = |test: &MainScreenTest| {
        test.main_screen.read_with(&test.cx, |screen, cx| {
            screen.project_sidebar.read(cx).inbox_ids(cx)
        })
    };
    assert_eq!(inbox(&test), ["new", "mid", "old"], "newest first");

    // Drag the last row ("old") onto the first ("new").
    let from = test
        .cx
        .debug_bounds("inbox-row-2")
        .expect("third row")
        .center();
    let to = test
        .cx
        .debug_bounds("inbox-row-0")
        .expect("first row")
        .center();
    let none = gpui_kit::Modifiers::none();
    test.cx
        .simulate_mouse_down(from, gpui_kit::MouseButton::Left, none);
    for step in 1..=4 {
        let y = from.y + (to.y - from.y) * (step as f32 / 4.);
        test.cx.simulate_mouse_move(
            gpui_kit::point(from.x, y),
            gpui_kit::MouseButton::Left,
            none,
        );
    }
    test.cx
        .simulate_mouse_up(to, gpui_kit::MouseButton::Left, none);
    test.settle();
    assert_eq!(inbox(&test), ["old", "new", "mid"], "moved by the user");

    // A new session comes on top; the arranged ones keep their order.
    test.push(list(vec![
        session("old", 30),
        session("mid", 20),
        session("new", 10),
        session("newest", 1),
    ]));
    assert_eq!(inbox(&test), ["newest", "old", "new", "mid"]);
}
