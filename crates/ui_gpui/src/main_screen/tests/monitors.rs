//! Monitors and finished background jobs: a running monitor keeps its
//! session scheduled and shows in the panel above the input (and with an
//! eye in the sidebar), and their notifications are no messages from the
//! user.

use crate::test_support::{MainScreenTest, TestCore};
use code_assistant_core::mocks::{MockLLMProvider, create_test_response_text};
use code_assistant_core::session::lifecycle::SessionStatus;
use code_assistant_core::session::monitor::{
    ActiveMonitorInfo, job_exited_message, monitor_event_message,
};
use code_assistant_core::ui::UiEvent;
use gpui_kit::{TestAppContext, px, size};
use llm::Message;

fn metadata(session_id: &str) -> code_assistant_core::persistence::ChatMetadata {
    let now = std::time::SystemTime::now();
    code_assistant_core::persistence::ChatMetadata {
        id: session_id.to_string(),
        name: "s".into(),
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

fn active(test: &mut MainScreenTest, session_id: &str, monitors: Vec<ActiveMonitorInfo>) {
    test.receive(
        session_id,
        UiEvent::UpdateActiveMonitors {
            session_id: session_id.to_string(),
            monitors,
        },
    );
}

#[gpui_kit::test]
fn a_running_monitor_shows_in_the_sidebar_and_above_the_input(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.push(UiEvent::UpdateChatList {
        sessions: vec![metadata("viewed"), metadata("other")],
    });
    test.view_session("viewed");
    let status = |test: &mut MainScreenTest, id: &str| {
        test.main_screen.read_with(&test.cx, |screen, cx| {
            screen.project_sidebar.read(cx).session_status(id, cx)
        })
    };
    let shown = |test: &mut MainScreenTest| {
        let view = test.gpui.messages_view.lock().unwrap().clone().unwrap();
        test.cx
            .update(|_, cx| view.read(cx).active_monitors().len())
    };
    let now = chrono::Utc::now();
    let monitor = ActiveMonitorInfo {
        id: 1,
        description: "CI of PR #42".into(),
        command_line: "watch-ci 42".into(),
        started_at: now,
        ends_at: now + chrono::Duration::hours(1),
        ..Default::default()
    };

    active(&mut test, "other", vec![monitor.clone()]);
    assert_eq!(status(&mut test, "other"), Some(SessionStatus::Scheduled));
    assert_eq!(status(&mut test, "viewed"), Some(SessionStatus::Ready));
    // The other session's row carries the eye.
    assert!(test.shows("session-monitors-badge"));
    // Another session's monitors don't show above this input.
    assert_eq!(shown(&mut test), 0);
    assert!(!test.shows("monitors-panel-header"));

    active(&mut test, "viewed", vec![monitor]);
    assert_eq!(status(&mut test, "viewed"), Some(SessionStatus::Scheduled));
    assert_eq!(shown(&mut test), 1);
    assert!(test.shows("monitors-panel-header"));
    // Collapsed: only the summary.
    assert!(!test.shows("active-monitor"));
    test.click("monitors-panel-header");
    assert!(test.shows("active-monitor"));
    assert!(test.shows("stop-monitor-button"));

    // Ended or stopped.
    active(&mut test, "viewed", Vec::new());
    assert_eq!(status(&mut test, "viewed"), Some(SessionStatus::Ready));
    assert_eq!(shown(&mut test), 0);
    assert!(!test.shows("monitors-panel-header"));
    active(&mut test, "other", Vec::new());
    assert!(!test.shows("session-monitors-badge"));
}

#[gpui_kit::test]
fn a_monitor_shows_while_the_agent_works(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("viewed");
    test.receive(
        "viewed",
        UiEvent::UpdateSessionActivityState {
            session_id: "viewed".into(),
            activity_state:
                code_assistant_core::session::instance::SessionActivityState::AgentRunning,
        },
    );
    active(
        &mut test,
        "viewed",
        vec![ActiveMonitorInfo {
            id: 3,
            description: "server log errors".into(),
            command_line: "tail -f server.log | grep ERROR".into(),
            ..Default::default()
        }],
    );
    // Unlike the wakeup line below the transcript, the panel stays.
    assert!(test.shows("monitors-panel-header"));
}

// The monitor's command is a POSIX shell line.
#[cfg(unix)]
#[gpui_kit::test]
fn the_panel_shows_events_and_recent_output_and_stops_a_monitor(cx: &mut TestAppContext) {
    let llm = MockLLMProvider::new(vec![Ok(create_test_response_text("Noted."))]);
    let mut test = MainScreenTest::with_core(cx, TestCore::with_monitors(llm.into_factory()));
    let session_id = test.open_new_session();
    test.wait_until("the session is shown", |test| {
        test.gpui.get_current_session_id().as_deref() == Some(session_id.as_str())
    });
    test.core().start_monitor(
        &session_id,
        "build of main",
        "echo build started; echo build ok; sleep 60",
    );

    let view = test.gpui.messages_view.lock().unwrap().clone().unwrap();
    test.wait_until("the event is counted", |test| {
        test.cx.update(|_, cx| {
            view.read(cx)
                .active_monitors()
                .first()
                .is_some_and(|monitor| monitor.events_delivered == 1)
        })
    });
    let monitor = test
        .cx
        .update(|_, cx| view.read(cx).active_monitors()[0].clone());
    assert_eq!(monitor.lines_seen, 2);
    assert_eq!(monitor.last_event.unwrap().text, "build ok");

    test.click("monitors-panel-header");
    test.click("monitor-output-button");
    let panel = test
        .main_screen
        .read_with(&test.cx, |screen, _| screen.monitors_panel.clone());
    test.wait_until("the output is shown", |test| {
        panel
            .read_with(&test.cx, |panel, _| panel.shown_output())
            .is_some()
    });
    assert_eq!(
        panel.read_with(&test.cx, |panel, _| panel.shown_output()),
        Some(vec!["build started".to_string(), "build ok".to_string()])
    );
    assert!(test.shows("monitor-output"));

    test.click("stop-monitor-button");
    test.wait_until("the monitor is gone", |test| {
        !test.shows("monitors-panel-header")
    });
    assert_eq!(
        panel.read_with(&test.cx, |panel, _| panel.shown_output()),
        None
    );
}

#[gpui_kit::test]
fn notifications_show_as_notifications(cx: &mut TestAppContext) {
    let core = TestCore::new(MockLLMProvider::new(Vec::new()).into_factory());
    let session_id = core.create_session();
    let event = monitor_event_message(1, "CI of PR #42", &["checks: 3 pass".into()], 0);
    let job = job_exited_message(12345, "cargo build", Some(0));
    core.store()
        .update_entry(&session_id, |session| {
            session.add_message(Message::new_user("watch the PR"));
            session.add_message(Message::new_assistant("Watching."));
            session.add_message(Message::new_user(&event));
            session.add_message(Message::new_assistant("Checks pass."));
            // Queued while a turn ran: several in one message.
            session.add_message(Message::new_user(format!("{event}\n\n{job}")));
            session.add_message(Message::new_user("thanks"));
            Ok(())
        })
        .unwrap();

    let mut test = MainScreenTest::with_core(cx, core);
    test.gpui.cmd_load_session(session_id, None);
    test.wait_until("the transcript is shown", |test| {
        test.transcript().len() >= 5
    });
    assert_eq!(
        test.transcript(),
        vec![
            "user: watch the PR",
            "assistant: Watching.",
            "notification: Monitor #1 · CI of PR #42",
            "assistant: Checks pass.",
            "notification: Monitor #1 · CI of PR #42 | Background job finished · cargo build",
            "user: thanks",
        ]
    );
}

#[gpui_kit::test]
fn a_long_notification_stays_aligned_with_the_composer_as_panels_close(cx: &mut TestAppContext) {
    let core = TestCore::new(MockLLMProvider::new(Vec::new()).into_factory());
    let session_id = core.create_session();
    let job = job_exited_message(12345, &"docker pull postgres ".repeat(40), Some(0));
    core.store()
        .update_entry(&session_id, |session| {
            session.add_message(Message::new_user(job.as_str()));
            Ok(())
        })
        .unwrap();

    let mut test = MainScreenTest::with_core(cx, core);
    test.gpui.cmd_load_session(session_id, None);
    test.wait_until("the notification is shown", |test| {
        test.shows("notification-label")
    });

    for (width, left_open, right_open, expected) in [
        (1400., true, true, 668.),
        (1400., true, false, 942.),
        (1400., false, false, 1190.),
        (1800., false, false, 1200.),
        (700., false, false, 700.),
    ] {
        test.cx.simulate_resize(size(px(width), px(900.)));
        test.main_screen.update(&mut test.cx, |screen, cx| {
            screen.sidebar_collapsed = !left_open;
            screen.right_sidebar_collapsed = !right_open;
            cx.notify();
        });
        test.settle();
        let row = test.cx.debug_bounds("transcript-column").unwrap();
        let composer = test.cx.debug_bounds("composer-column").unwrap();
        assert_eq!(row.size.width, px(expected), "window width {width}");
        assert_eq!(row.left(), composer.left());
        assert_eq!(row.right(), composer.right());

        let label = test.cx.debug_bounds("notification-label").unwrap();
        assert!(label.left() >= row.left() && label.right() <= row.right());
        assert!(label.size.height < px(30.));
    }
}
