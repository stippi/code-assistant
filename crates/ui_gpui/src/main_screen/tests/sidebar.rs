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

fn inbox(test: &MainScreenTest) -> Vec<String> {
    test.main_screen.read_with(&test.cx, |screen, cx| {
        screen.project_sidebar.read(cx).inbox_ids(cx)
    })
}

#[gpui_kit::test]
fn the_stored_order_survives_a_session_shown_before_the_first_listing(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    // What ui-settings.json holds from the last run: arranged by the user.
    test.main_screen.update(&mut test.cx, |screen, cx| {
        screen.project_sidebar.update(cx, |sidebar, _| {
            sidebar.set_stored_inbox_order(["old", "new", "mid"].map(String::from).to_vec())
        })
    });

    // At startup the latest session is loaded before the listing arrives.
    test.push(UiEvent::UpdateSessionMetadata {
        metadata: session("mid", 20),
    });
    assert_eq!(inbox(&test), ["mid"], "the loaded session shows at once");

    test.push(UiEvent::UpdateChatList {
        sessions: vec![session("old", 30), session("mid", 20), session("new", 10)],
    });
    assert_eq!(
        inbox(&test),
        ["old", "new", "mid"],
        "as the user arranged it"
    );
}

#[gpui_kit::test]
fn a_session_gone_from_a_listing_leaves_the_order(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    let list = |sessions| UiEvent::UpdateChatList { sessions };
    test.push(list(vec![
        session("a", 30),
        session("b", 20),
        session("c", 10),
    ]));
    assert_eq!(inbox(&test), ["c", "b", "a"]);

    // "b" was deleted; when a session with its id shows up again, it is new.
    test.push(list(vec![session("a", 30), session("c", 10)]));
    assert_eq!(inbox(&test), ["c", "a"]);
    test.push(list(vec![
        session("a", 30),
        session("b", 20),
        session("c", 10),
    ]));
    assert_eq!(inbox(&test), ["b", "c", "a"], "back on top");
}

fn named(id: &str, name: &str) -> code_assistant_core::persistence::ChatMetadata {
    let now = std::time::SystemTime::now();
    code_assistant_core::persistence::ChatMetadata {
        id: id.to_string(),
        name: name.into(),
        created_at: now,
        updated_at: now,
        message_count: 1,
        total_usage: Default::default(),
        last_usage: Default::default(),
        tokens_limit: None,
        tool_syntax: code_assistant_core::types::ToolSyntax::Native,
        initial_project: String::new(),
        branch: None,
        plan_collapsed: false,
        is_resumable: false,
    }
}

#[gpui_kit::test]
fn long_session_names_wrap_onto_two_lines(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    let long = "Investigate why the browser automation hangs while listing profiles \
                and tabs, then add a heartbeat and time limits everywhere";
    test.push(UiEvent::UpdateChatList {
        sessions: vec![named("short", "Fix it"), named("long", long)],
    });
    let height = |test: &mut MainScreenTest, id: &'static str| {
        test.cx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("no {id}"))
            .size
            .height
    };
    let one = height(&mut test, "session-title-short");
    let two = height(&mut test, "session-title-long");
    assert!(two > one * 1.5, "two lines: {two:?} vs {one:?}");
    assert!(two < one * 2.5, "at most two lines: {two:?} vs {one:?}");
}
