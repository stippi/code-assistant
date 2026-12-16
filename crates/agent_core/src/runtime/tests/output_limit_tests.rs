//! Answers that end at a token limit: a cut-off tool call is not run, cut
//! text ends the turn with a notice, an answer without content fails.

use super::dispatch_tests::{fixture, request};
use super::*;
use llm::StopReason;

/// LLM provider answering from a script of whole responses.
#[derive(Clone, Default)]
struct Scripted {
    responses: Arc<Mutex<std::collections::VecDeque<llm::LLMResponse>>>,
    requests: Arc<Mutex<Vec<LLMRequest>>>,
}

#[async_trait::async_trait]
impl LLMProvider for Scripted {
    async fn send_message(
        &mut self,
        request: LLMRequest,
        _: Option<&StreamingCallback>,
    ) -> Result<llm::LLMResponse> {
        self.requests.lock().unwrap().push(request);
        Ok(self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("an unscripted LLM call"))
    }
}

fn answer(content: Vec<ContentBlock>, stop_reason: StopReason) -> llm::LLMResponse {
    llm::LLMResponse {
        content,
        stop_reason: Some(stop_reason),
        ..Default::default()
    }
}

/// A UI that keeps the loop's events.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<AgentUiEvent>>>);

impl Recorder {
    fn notices(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                AgentUiEvent::AnswerCutOff { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl AgentUi for Recorder {
    async fn send_event(&self, event: AgentUiEvent) -> Result<(), UIError> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }

    fn display_fragment(&self, _: &DisplayFragment) -> Result<(), UIError> {
        Ok(())
    }

    fn should_streaming_continue(&self) -> bool {
        true
    }

    fn notify_rate_limit(&self, _: u64) {}

    fn clear_rate_limit(&self) {}
}

/// A runtime with the probe tool, answering from `responses`, after the
/// user asked something.
fn agent(responses: Vec<llm::LLMResponse>) -> (super::dispatch_tests::Fixture, Scripted, Recorder) {
    let mut f = fixture(&[]);
    // `fixture` opens with an assistant message for dispatch tests; this
    // conversation starts with the user.
    f.agent.conversation = Conversation::default();
    f.agent.append_message(Message::new_user("Go")).unwrap();
    let llm = Scripted {
        responses: Arc::new(Mutex::new(responses.into())),
        ..Default::default()
    };
    f.agent.llm_provider = Box::new(llm.clone());
    let ui = Recorder::default();
    f.agent.ui = Arc::new(ui.clone());
    (f, llm, ui)
}

fn tool_use(id: &str) -> ContentBlock {
    let request = request(id, false);
    ContentBlock::new_tool_use(&request.id, &request.name, request.input)
}

/// The tool results of `message`: id, text, error flag.
fn tool_results(message: &Message) -> Vec<(String, String, bool)> {
    match &message.content {
        MessageContent::Structured(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => Some((
                    tool_use_id.clone(),
                    content.text_content().to_string(),
                    is_error.unwrap_or(false),
                )),
                _ => None,
            })
            .collect(),
        MessageContent::Text(_) => Vec::new(),
    }
}

#[tokio::test]
async fn a_tool_call_cut_off_at_the_output_limit_is_not_run() {
    let (mut f, llm, _) = agent(vec![
        answer(
            vec![
                ContentBlock::new_text("Writing both files."),
                tool_use("complete"),
                tool_use("cut"),
            ],
            StopReason::OutputLimit,
        ),
        answer(vec![ContentBlock::new_text("Done.")], StopReason::Finished),
    ]);

    f.agent.run_single_iteration().await.unwrap();

    // The complete call earlier in the answer ran, the last one did not.
    assert_eq!(*f.calls.lock().unwrap(), vec!["complete".to_string()]);
    let cut = f
        .agent
        .journal
        .find("cut")
        .expect("the cut call is recorded");
    assert!(!cut.result.is_success());
    let saved = f.saved.saved();
    assert!(
        saved
            .executions
            .iter()
            .any(|execution| execution.tool_request.id == "cut"),
        "the record is persisted"
    );

    // The next request answers every tool call; the cut one says why it
    // did not run.
    let requests = llm.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let follow_up = &requests[1].messages;
    let results = tool_results(follow_up.last().unwrap());
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results[0].0, "complete");
    assert!(!results[0].2);
    assert_eq!(results[1].0, "cut");
    assert!(results[1].2, "the cut call is an error");
    assert!(
        results[1].1.contains("output limit") && results[1].1.contains("not run"),
        "{}",
        results[1].1
    );
}

/// A call cut off in its arguments arrives with them as text (they do not
/// parse); after reasoning, it is recorded as not run, and the next request
/// carries the call and its result.
#[tokio::test]
async fn a_tool_call_with_cut_arguments_after_reasoning_is_not_run() {
    let mut cut = tool_use("cut");
    if let ContentBlock::ToolUse { input, .. } = &mut cut {
        *input = serde_json::Value::String(r#"{"path": "a.txt", "content": "hel"#.into());
    }
    let (mut f, llm, _) = agent(vec![
        answer(
            vec![
                ContentBlock::new_redacted_thinking("rs_1", vec!["Plan"], "enc"),
                cut.clone(),
            ],
            StopReason::OutputLimit,
        ),
        answer(vec![ContentBlock::new_text("Done.")], StopReason::Finished),
    ]);

    f.agent.run_single_iteration().await.unwrap();

    assert!(f.calls.lock().unwrap().is_empty());
    let requests = llm.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let follow_up = &requests[1].messages;
    let call = &follow_up[follow_up.len() - 2];
    assert_eq!(call.role, MessageRole::Assistant);
    match &call.content {
        MessageContent::Structured(blocks) => assert_eq!(blocks.last(), Some(&cut)),
        MessageContent::Text(text) => panic!("the call is gone: {text}"),
    }
    let results = tool_results(follow_up.last().unwrap());
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].0, "cut");
    assert!(results[0].2, "the cut call is an error");
    assert!(results[0].1.contains("not run"), "{}", results[0].1);
}

#[tokio::test]
async fn a_tool_call_followed_by_text_cut_off_at_the_limit_runs() {
    let (mut f, _, ui) = agent(vec![
        answer(
            vec![
                tool_use("complete"),
                ContentBlock::new_text("And then I wi"),
            ],
            StopReason::OutputLimit,
        ),
        answer(vec![ContentBlock::new_text("Done.")], StopReason::Finished),
    ]);

    f.agent.run_single_iteration().await.unwrap();

    assert_eq!(*f.calls.lock().unwrap(), vec!["complete".to_string()]);
    assert!(ui.notices().is_empty(), "the turn went on");
}

#[tokio::test]
async fn text_cut_off_at_the_output_limit_ends_the_turn_with_a_notice() {
    let (mut f, llm, ui) = agent(vec![answer(
        vec![ContentBlock::new_text("The answer is a long sen")],
        StopReason::OutputLimit,
    )]);

    f.agent.run_single_iteration().await.unwrap();

    assert_eq!(llm.requests.lock().unwrap().len(), 1, "no continuation");
    let last = f.agent.message_history().pop().unwrap();
    assert!(
        matches!(&last.content, MessageContent::Structured(blocks)
            if matches!(&blocks[..], [ContentBlock::Text { text, .. }] if text == "The answer is a long sen")),
        "the answer so far is kept: {last:?}"
    );
    let notices = ui.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("output limit"), "{}", notices[0]);
    assert_eq!(f.agent.last_stop_reason(), Some(&StopReason::OutputLimit));
}

#[tokio::test]
async fn a_finished_answer_has_no_notice() {
    let (mut f, _, ui) = agent(vec![answer(
        vec![ContentBlock::new_text("All done.")],
        StopReason::Finished,
    )]);

    f.agent.run_single_iteration().await.unwrap();

    assert!(ui.notices().is_empty());
    assert_eq!(f.agent.last_stop_reason(), Some(&StopReason::Finished));
}

#[tokio::test]
async fn an_answer_without_content_at_the_output_limit_fails_without_a_retry() {
    for content in [
        vec![],
        vec![ContentBlock::new_thinking(
            "Let me think about all of this",
            "sig",
        )],
    ] {
        let (mut f, llm, _) = agent(vec![answer(content, StopReason::OutputLimit)]);

        let error = f.agent.run_single_iteration().await.unwrap_err();

        assert!(error.is::<crate::types::NoAnswerWithinLimit>(), "{error:#}");
        let message = error.to_string();
        assert!(message.contains("output limit"), "{message}");
        assert!(message.contains("effort"), "{message}");
        assert_eq!(llm.requests.lock().unwrap().len(), 1);
        assert_eq!(
            f.agent.message_history().len(),
            1,
            "nothing is recorded for the empty answer"
        );
    }
}

#[tokio::test]
async fn a_handoff_cut_off_at_the_output_limit_fails_the_compaction() {
    let (mut f, llm, _) = agent(vec![answer(
        vec![ContentBlock::new_text("## Progress\nWe changed the par")],
        StopReason::OutputLimit,
    )]);

    let error = f.agent.perform_compaction().await.unwrap_err();

    assert!(error.to_string().contains("output limit"), "{error:#}");
    assert_eq!(llm.requests.lock().unwrap().len(), 1);
    assert!(
        f.agent
            .message_history()
            .iter()
            .all(|message| !message.is_compaction_summary),
        "no cut summary replaces the context"
    );
}
