//! The composer: drafts, prepared handoffs and message edits, with the core
//! played by the test.

use crate::test_support::MainScreenTest;
use code_assistant_core::persistence::MessageEdit;
use code_assistant_core::ui::UiEvent;
use gpui_kit::TestAppContext;
use std::io::ErrorKind;

fn handoff(prompt: &str) -> UiEvent {
    UiEvent::HandoffPrepared {
        prompt: prompt.into(),
    }
}

fn edit_ready(content: &str, edit: MessageEdit) -> UiEvent {
    UiEvent::MessageEditReady {
        content: content.into(),
        attachments: Vec::new(),
        edit,
        messages: Vec::new(),
        tool_results: Vec::new(),
    }
}

// --- Drafts ---------------------------------------------------------------

#[gpui_kit::test]
fn typed_text_is_kept_per_session(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("a");
    test.type_text("for a");
    test.view_session("b");
    assert_eq!(test.input_text(), "");

    test.type_text("for b");
    test.view_session("a");
    assert_eq!(test.input_text(), "for a");
    assert_eq!(test.stores.drafts.stored("b").unwrap().message, "for b");
}

#[gpui_kit::test]
fn a_draft_stays_while_its_writes_fail(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.stores.drafts.fail_writes(Some(ErrorKind::StorageFull));
    test.view_session("a");
    test.type_text("unsaved");
    test.view_session("b");
    test.view_session("a");

    assert_eq!(test.input_text(), "unsaved");
    assert!(test.stores.drafts.stored("a").is_none());
}

#[gpui_kit::test]
fn a_draft_stays_while_its_reads_fail(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("a");
    test.type_text("typed before");
    test.stores
        .drafts
        .fail_reads(Some(ErrorKind::PermissionDenied));
    test.view_session("b");
    test.view_session("a");

    assert_eq!(test.input_text(), "typed before");
}

#[gpui_kit::test]
fn pending_attachments_are_readable_and_a_clear_beats_the_timer(cx: &mut TestAppContext) {
    use code_assistant_core::persistence::DraftAttachment;
    let mut test = MainScreenTest::new(cx);
    test.view_session("a");
    let attachments = vec![DraftAttachment::Text {
        content: "attached".into(),
    }];
    for text in ["one", "two"] {
        test.gpui
            .save_draft_for_session("a", text, &attachments, None);
    }
    test.cx.run_until_parked();
    assert!(test.stores.drafts.stored("a").is_none());
    let latest = test.gpui.load_draft_for_session("a").unwrap();
    assert_eq!(latest.message, "two");
    assert_eq!(latest.attachments, attachments);
    test.gpui.flush_drafts();
    assert_eq!(test.stores.drafts.stored("a"), Some(latest));
    test.gpui
        .save_draft_for_session("a", "three", &attachments, None);
    test.gpui.clear_draft_for_session("a");
    assert!(test.gpui.load_draft_for_session("a").is_none());
    test.settle();
    assert!(test.stores.drafts.stored("a").is_none());
}

// --- Returned messages ----------------------------------------------------

fn returned(text: &str) -> UiEvent {
    UiEvent::DraftReturned {
        text: text.into(),
        attachments: Vec::new(),
    }
}

#[gpui_kit::test]
fn a_returned_message_fills_the_empty_composer(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("a");
    test.receive("a", returned("/handoff focus on tests"));

    assert_eq!(test.input_text(), "/handoff focus on tests");
    assert_eq!(
        test.stores.drafts.stored("a").unwrap().message,
        "/handoff focus on tests"
    );
}

#[gpui_kit::test]
fn a_returned_message_goes_in_front_of_typed_text(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("a");
    test.type_text("typed since");
    test.receive("a", returned("/handoff"));

    assert_eq!(test.input_text(), "/handoff\n\ntyped since");
}

#[gpui_kit::test]
fn a_message_returned_in_the_background_joins_its_draft(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("b");
    test.type_text("left here");
    test.view_session("a");
    test.receive("b", returned("/handoff"));

    test.view_session("b");
    assert_eq!(test.input_text(), "/handoff\n\nleft here");
}

// --- Prepared handoffs ----------------------------------------------------

#[gpui_kit::test]
fn a_handoff_offered_in_the_viewed_session_survives_a_switch(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("a");
    test.receive("a", handoff("Next step"));
    assert_eq!(test.input_text(), "/new Next step");

    test.view_session("b");
    test.view_session("a");
    assert_eq!(test.input_text(), "/new Next step");
}

#[gpui_kit::test]
fn a_handoff_does_not_replace_typed_text(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("a");
    test.type_text("my own words");
    test.receive("a", handoff("Next step"));

    assert_eq!(test.input_text(), "my own words");
    assert_eq!(
        test.stores.drafts.stored("a").unwrap().message,
        "my own words"
    );
}

#[gpui_kit::test]
fn a_handoff_prepared_in_the_background_waits_in_its_draft(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("a");
    test.receive("b", handoff("Next step"));
    assert_eq!(test.input_text(), "");
    assert_eq!(
        test.stores.drafts.stored("b").unwrap().message,
        "/new Next step"
    );

    test.view_session("b");
    assert_eq!(test.input_text(), "/new Next step");
}

#[gpui_kit::test]
fn a_handoff_prepared_in_the_background_keeps_its_draft(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("b");
    test.type_text("left here");
    test.view_session("a");
    test.receive("b", handoff("Next step"));

    test.view_session("b");
    assert_eq!(test.input_text(), "left here");
}

// --- Message edits --------------------------------------------------------

#[gpui_kit::test]
fn a_started_edit_survives_a_switch(cx: &mut TestAppContext) {
    let mut test = MainScreenTest::new(cx);
    test.view_session("a");
    let edit = MessageEdit {
        node_id: 7,
        in_place: false,
    };
    test.push(edit_ready("original message", edit));
    assert!(test.is_editing());
    assert_eq!(test.input_text(), "original message");

    test.view_session("b");
    assert!(!test.is_editing(), "the edit banner stays with its session");

    test.view_session("a");
    assert!(test.is_editing());
    assert_eq!(test.input_text(), "original message");
    let stored = test.stores.drafts.stored("a").unwrap();
    assert_eq!(stored.editing, Some(edit));
}
