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
