//! The main screen in front of the real session core, with a scripted LLM.

use crate::test_support::{MainScreenTest, TestCore};
use code_assistant_core::mocks::{
    MockLLMProvider, PendingLLMProvider, create_test_response, create_test_response_text,
};
use gpui_kit::TestAppContext;
use tools_core::PermissionTier;

/// Agent runs answering with `replies`, one per run, in order.
fn replying(replies: &[&str]) -> TestCore {
    let responses = replies
        .iter()
        .rev()
        .map(|text| Ok(create_test_response_text(text)))
        .collect();
    TestCore::new(MockLLMProvider::new(responses).streaming().into_factory())
}

#[gpui_kit::test]
fn a_sent_message_gets_the_agents_reply(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::with_core(cx, replying(&["Hello back"]));
    let session_id = test.open_new_session();

    test.send("Hello");
    test.wait_until("the agent replied and stopped", |test| {
        !test.agent_is_running() && test.transcript().len() == 2
    });

    assert_eq!(test.transcript(), ["user: Hello", "assistant: Hello back"]);
    assert_eq!(test.input_text(), "");
    assert!(test.stores.drafts.stored(&session_id).is_none());
}

#[gpui_kit::test]
fn editing_a_rejected_message_replaces_it(cx: &mut TestAppContext) {
    // Responses are taken from the end: the first request is rejected.
    let llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Gladly")),
        Err(anyhow::anyhow!("blocked by the content filter")),
    ]);
    let mut test = MainScreenTest::with_core(cx, TestCore::new(llm.streaming().into_factory()));
    let session_id = test.open_new_session();
    test.send("rejected");
    // Not `!agent_is_running()`: that also holds before the run started.
    test.wait_until("the request failed", |test| {
        !test.agent_is_running() && test.shows("edit-message-btn")
    });

    test.click("edit-message-btn");
    test.wait_until("the edit started", |test| test.is_editing());
    assert_eq!(test.input_text(), "rejected");
    assert!(test.transcript().is_empty());

    test.focus_input();
    test.cx.simulate_keystrokes("end");
    test.type_text(" and rephrased");
    test.cx.simulate_keystrokes("enter");
    test.wait_until("the agent replied", |test| {
        !test.agent_is_running() && test.transcript().len() == 2
    });

    assert_eq!(
        test.transcript(),
        ["user: rejected and rephrased", "assistant: Gladly"]
    );
    assert!(!test.shows("branch-switcher"), "no branch was started");
    let core = test.core.as_ref().unwrap();
    let session = core
        .store()
        .load_chat_session(&session_id)
        .unwrap()
        .unwrap();
    assert_eq!(session.message_nodes.len(), 2);
}

/// Agent runs that wait on the model until stopped.
fn waiting_for_the_model() -> TestCore {
    TestCore::new(PendingLLMProvider::default().into_factory())
}

#[gpui_kit::test]
fn a_message_sent_while_the_agent_works_waits_for_it(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::with_core(cx, waiting_for_the_model());
    test.open_new_session();
    test.send("first");
    // Not just running: until its request is sent, the agent takes a waiting
    // message into it.
    test.wait_until("the model is asked", |test| {
        test.agent_waits_for_the_model()
    });

    test.send("second");
    test.wait_until("the message waits", |test| test.pending_message().is_some());
    assert_eq!(test.pending_message().as_deref(), Some("second"));
    assert_eq!(test.input_text(), "");
    assert_eq!(test.transcript(), ["user: first"]);
}

#[gpui_kit::test]
fn escape_stops_the_working_agent(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::with_core(cx, waiting_for_the_model());
    test.open_new_session();
    assert!(test.shows("send-btn"));
    assert!(!test.shows("cancel-btn"));
    test.send("work on this");
    test.wait_until("the agent works", |test| {
        test.agent_is_running() && test.shows("cancel-btn")
    });
    assert!(test.shows("send-btn"));

    test.cx.simulate_keystrokes("escape");
    test.wait_until("the agent stopped", |test| {
        !test.agent_is_running() && !test.shows("cancel-btn")
    });
}

#[gpui_kit::test]
fn a_tool_waits_for_the_users_permission(cx: &mut TestAppContext) {
    let tool_call = create_test_response(
        "tool-1",
        "delete_files",
        serde_json::json!({ "project": "test", "paths": ["notes.txt"] }),
        "Deleting the notes.",
    );
    let llm = MockLLMProvider::new(vec![Ok(create_test_response_text("Done")), Ok(tool_call)]);
    let mut test = MainScreenTest::with_core(cx, TestCore::new(llm.streaming().into_factory()));
    let session_id = test.open_new_session();
    let core = test.core.as_ref().unwrap();
    core.block_on(
        core.service
            .change_permission_tier(session_id.clone(), PermissionTier::WriteTools),
    )
    .unwrap();

    test.send("Delete the notes");
    test.wait_until("the permission is asked", |test| {
        test.shows("permission-option-0")
    });
    assert!(test.agent_is_running(), "the agent waits for the answer");

    test.click("permission-option-0");
    test.wait_until("the agent finished", |test| {
        !test.agent_is_running()
            && test.transcript().last().map(String::as_str) == Some("assistant: Done")
    });
    assert!(!test.shows("permission-option-0"));
    assert!(
        test.gpui
            .get_pending_permission_requests(&session_id)
            .is_empty()
    );
}

#[gpui_kit::test]
fn deleting_the_viewed_session_keeps_the_prompts_of_the_others(cx: &mut TestAppContext) {
    use code_assistant_core::session::permissions::ToolPermissionRequestData;
    use code_assistant_core::session::questions::UserQuestionRequest;
    use code_assistant_core::ui::UiEvent;

    let permission = |id: &str| ToolPermissionRequestData {
        request_id: id.to_string(),
        tool_id: None,
        tool_name: "delete_files".to_string(),
        summary: String::new(),
        metadata: serde_json::Value::Null,
        options: Vec::new(),
    };
    let mut test = MainScreenTest::with_core(cx, replying(&[]));
    let viewed = test.open_new_session();
    // Asked in a session that is not viewed.
    let other = "elsewhere";
    for session_id in [other, viewed.as_str()] {
        test.receive(
            session_id,
            UiEvent::RequestToolPermission {
                request: permission(&format!("permission-{session_id}")),
            },
        );
        test.receive(
            session_id,
            UiEvent::RequestUserQuestions {
                request: UserQuestionRequest::new(None, Vec::new()),
            },
        );
    }

    *test.gpui.pending_new_context_target.lock().unwrap() = Some((
        other.to_string(),
        code_assistant_core::session::new_context::NewContextTargetRequest {
            request_id: "target".to_string(),
            options: Vec::new(),
        },
    ));

    test.gpui.cmd_delete_session(viewed.clone());
    test.wait_until("the deleted session is left", |test| {
        test.gpui.get_current_session_id().is_none()
    });

    let permissions = |test: &MainScreenTest, session_id: &str| -> Vec<String> {
        test.gpui
            .get_pending_permission_requests(session_id)
            .into_iter()
            .map(|request| request.request_id)
            .collect()
    };
    assert_eq!(permissions(&test, other), ["permission-elsewhere"]);
    assert!(test.gpui.get_pending_user_question(other).is_some());
    assert!(test.gpui.get_pending_new_context_target(other).is_some());
    assert!(permissions(&test, &viewed).is_empty());
    assert!(test.gpui.get_pending_user_question(&viewed).is_none());
}
