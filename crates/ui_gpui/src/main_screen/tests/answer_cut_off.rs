//! An answer cut off at a token limit: the banner says so once the run has
//! ended, without putting the session into an error state.

use crate::test_support::MainScreenTest;
use code_assistant_core::session::instance::SessionActivityState;
use code_assistant_core::ui::UiEvent;
use gpui_kit::TestAppContext;

fn activity(test: &mut MainScreenTest, session_id: &str, activity_state: SessionActivityState) {
    test.receive(
        session_id,
        UiEvent::UpdateSessionActivityState {
            session_id: session_id.to_string(),
            activity_state,
        },
    );
}

#[gpui_kit::test]
fn the_banner_tells_why_the_answer_stops_after_the_run(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("viewed");
    activity(&mut test, "viewed", SessionActivityState::AgentRunning);

    test.receive(
        "viewed",
        UiEvent::AnswerCutOff {
            message: "The model's answer was cut off: it reached the output limit.".into(),
        },
    );
    activity(&mut test, "viewed", SessionActivityState::Idle);

    assert_eq!(
        test.gpui.get_current_error().as_deref(),
        Some("The model's answer was cut off: it reached the output limit.")
    );

    // The next run starts without it.
    activity(&mut test, "viewed", SessionActivityState::AgentRunning);
    activity(&mut test, "viewed", SessionActivityState::Idle);
    assert_eq!(test.gpui.get_current_error(), None);
}

#[gpui_kit::test]
fn a_notice_of_another_session_is_not_shown(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("viewed");

    test.receive(
        "other",
        UiEvent::AnswerCutOff {
            message: "cut off".into(),
        },
    );
    activity(&mut test, "viewed", SessionActivityState::Idle);

    assert_eq!(test.gpui.get_current_error(), None);
}
