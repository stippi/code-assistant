//! Answering a conversation's open `ask_question` request from the core
//! (voice mode, another agent) instead of the frontend's form.

use super::tests::test_service_with_llm;
use super::*;
use crate::mocks::{MockLLMProvider, create_test_response, create_test_response_text};
use crate::session::event_stream::{EventPayload, Subscription};
use crate::session::manager::RegistryRequest;
use crate::session::questions::{QuestionAnswer, UserQuestionRequest};
use crate::session::{TurnDispatch, TurnRequest, TurnStatus};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);

/// A service whose agent asks one round of questions (a database, single
/// choice; targets, several) and then answers "done".
fn asking_service(
    root: &std::path::Path,
) -> (SessionService, Arc<Mutex<SessionManager>>, MockLLMProvider) {
    let llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("done")),
        Ok(create_test_response(
            "ask-1",
            "ask_question",
            serde_json::json!({
                "questions": [
                    {
                        "question": "Which database?",
                        "header": "Database",
                        "options": [{ "label": "Postgres" }, { "label": "SQLite" }]
                    },
                    {
                        "question": "Which targets?",
                        "options": [{ "label": "macOS" }, { "label": "Linux" }],
                        "multi_select": true
                    }
                ]
            }),
            "I need to know a few things.",
        )),
    ]);
    let (service, manager) = test_service_with_llm(root, llm.clone().into_factory());
    (service, manager, llm)
}

async fn with_questions_tool(manager: &Arc<Mutex<SessionManager>>) {
    let mut registry = crate::tools::core::ToolRegistry::new();
    crate::tools::register_default_tools(&mut registry, &Default::default());
    crate::tools::register_interactive_tools(&mut registry);
    let registry = Arc::new(registry);
    manager
        .lock()
        .await
        .set_tool_registry_provider(Arc::new(move |_: RegistryRequest| {
            let registry = registry.clone();
            Box::pin(async move { registry })
        }));
}

async fn next_question_request(events: &mut Subscription) -> UserQuestionRequest {
    tokio::time::timeout(WAIT, async {
        loop {
            if let EventPayload::Ui(UiEvent::RequestUserQuestions { request }) =
                events.recv().await.unwrap().payload
            {
                return request;
            }
        }
    })
    .await
    .expect("no question request")
}

fn answer(selected: &[&str], comment: &str) -> QuestionAnswer {
    QuestionAnswer {
        selected: selected.iter().map(|s| s.to_string()).collect(),
        comment: comment.to_string(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn open_questions_are_read_and_answered_and_the_agent_continues() {
    let tmp = tempfile::tempdir().unwrap();
    let (service, manager, llm) = asking_service(tmp.path());
    with_questions_tool(&manager).await;
    let id = service.create_session(None, None).await.unwrap();
    let mut events = service.subscribe();
    let TurnDispatch::Started(handle) = service
        .start_turn_if_idle(id.clone(), TurnRequest::text("set it up"))
        .await
        .unwrap()
    else {
        panic!("busy")
    };
    let asked = next_question_request(&mut events).await;

    let pending = service.pending_questions(id.clone()).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].request_id, asked.request_id);
    assert_eq!(pending[0].tool_id.as_deref(), Some("ask-1"));
    assert_eq!(pending[0].questions[0].question, "Which database?");
    assert!(pending[0].questions[1].multi_select);
    let request_id = pending[0].request_id.clone();

    // Answers that do not fit are refused and leave the question open.
    for wrong in [
        vec![answer(&["SQLite"], "")],
        vec![answer(&["MySQL"], ""), answer(&["Linux"], "")],
        vec![answer(&["Postgres", "SQLite"], ""), answer(&["Linux"], "")],
        vec![answer(&[], ""), answer(&["Linux"], "")],
    ] {
        assert!(
            service
                .answer_pending_questions(id.clone(), request_id.clone(), wrong.clone())
                .await
                .is_err(),
            "accepted {wrong:?}"
        );
    }
    let error = service
        .answer_pending_questions(id.clone(), "question-unknown".into(), vec![])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no longer open"), "{error}");
    assert_eq!(
        service.pending_questions(id.clone()).await.unwrap().len(),
        1
    );

    service
        .answer_pending_questions(
            id.clone(),
            request_id.clone(),
            vec![
                answer(&[], "an embedded one, but not SQLite"),
                answer(&["Linux", "macOS"], ""),
            ],
        )
        .await
        .unwrap();

    // Every view closes its card, as for an answer given there.
    tokio::time::timeout(WAIT, async {
        loop {
            if let EventPayload::Ui(UiEvent::UserQuestionsResolved { request_id: rid }) =
                events.recv().await.unwrap().payload
                && rid == request_id
            {
                break;
            }
        }
    })
    .await
    .expect("the question card stayed open");

    let outcome = tokio::time::timeout(WAIT, handle.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert!(
        service
            .pending_questions(id.clone())
            .await
            .unwrap()
            .is_empty()
    );

    // The agent got the answers as the tool result, selections in option order.
    let requests = llm.get_requests();
    let last = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert!(
        last.contains("Comment: an embedded one, but not SQLite"),
        "{last}"
    );
    assert!(last.contains("Selected: macOS, Linux"), "{last}");

    // Answering again fails: the question is no longer open.
    let error = service
        .answer_pending_questions(id, request_id, vec![answer(&["SQLite"], "")])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no longer open"), "{error}");
}

#[tokio::test]
async fn a_conversation_that_is_not_loaded_has_no_open_questions() {
    let tmp = tempfile::tempdir().unwrap();
    let (service, _, _) = asking_service(tmp.path());
    assert!(
        service
            .pending_questions("nowhere".into())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        service
            .answer_pending_questions("nowhere".into(), "question-1".into(), vec![])
            .await
            .is_err()
    );
}
