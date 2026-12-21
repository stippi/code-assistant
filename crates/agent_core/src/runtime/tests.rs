mod dispatch_tests;
mod output_limit_tests;
mod stop_tests;
mod tool_loading_tests;
mod tool_offer_tests;

use super::*;
use crate::hooks::*;
use serde_json::json;

/// Inert implementation of every collaborator the runtime needs.
struct Stub;

#[async_trait::async_trait]
impl LLMProvider for Stub {
    async fn send_message(
        &mut self,
        _: LLMRequest,
        _: Option<&StreamingCallback>,
    ) -> Result<llm::LLMResponse> {
        anyhow::bail!("unexpected LLM call")
    }
}

#[async_trait::async_trait]
impl AgentUi for Stub {
    async fn send_event(&self, _: AgentUiEvent) -> Result<(), UIError> {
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

impl ToolServicesProvider for Stub {
    fn begin(&self, _: &mut (dyn Any + Send), _: &str) -> Box<dyn Any + Send> {
        Box::new(())
    }

    fn end(&self, _: &mut (dyn Any + Send), _: Box<dyn Any + Send>) {}

    fn detached(&self, _: &str) -> Box<dyn Any + Send> {
        Box::new(())
    }
}

impl ToolDispatchPolicy for Stub {
    fn parallel_indices(&self, _: &[ToolRequest]) -> Vec<usize> {
        vec![]
    }
}

impl CompactionPolicy for Stub {
    fn context_limit(&self, _: &(dyn Any + Send)) -> Result<Option<u32>> {
        Ok(None)
    }

    fn should_compact(&self, _: &ContextSnapshot) -> bool {
        false
    }

    fn compaction_prompt(&self) -> &str {
        "summarize"
    }
}

impl RecoveryPolicy for Stub {
    fn classify(&self, _: &anyhow::Error, _: u32) -> RecoveryAction {
        RecoveryAction::Fail
    }
}

impl SystemPromptProvider for Stub {
    fn build(&self, _: &PromptCtx) -> String {
        String::new()
    }
}

/// What a session store would hold after merging every checkpoint.
#[derive(Clone, Default)]
struct Saved {
    nodes: BTreeMap<NodeId, MessageNode>,
    active_path: ConversationPath,
    next_node_id: NodeId,
    executions: Vec<ToolExecution>,
    /// Sizes of the most recent checkpoint: changed nodes, changed executions.
    last_delta: (usize, usize),
    commits: usize,
    withheld_tools: std::collections::BTreeSet<String>,
    blocked_tool_results: BTreeMap<String, String>,
}

/// Merges checkpoints the way a session store does.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Saved>>);

impl Capture {
    fn saved(&self) -> Saved {
        self.0.lock().unwrap().clone()
    }
}

impl CheckpointPersistence for Capture {
    fn commit(&mut self, checkpoint: &AgentCheckpoint<'_>, _: &(dyn Any + Send)) -> Result<()> {
        let mut saved = self.0.lock().unwrap();
        for node in &checkpoint.changed_nodes {
            saved.nodes.insert(node.id, (*node).clone());
        }
        saved.active_path = checkpoint.active_path.to_vec();
        saved.next_node_id = checkpoint.next_node_id;
        for execution in &checkpoint.changed_executions {
            let execution = execution.try_clone()?;
            let id = &execution.tool_request.id;
            match saved
                .executions
                .iter()
                .position(|entry| &entry.tool_request.id == id)
            {
                Some(index) => saved.executions[index] = execution,
                None => saved.executions.push(execution),
            }
        }
        saved.last_delta = (
            checkpoint.changed_nodes.len(),
            checkpoint.changed_executions.len(),
        );
        saved.commits += 1;
        saved.withheld_tools = checkpoint.withheld_tools.clone();
        saved.blocked_tool_results = checkpoint.blocked_tool_results.clone();
        Ok(())
    }
}

fn runtime() -> (AgentRuntime, Capture) {
    let capture = Capture::default();
    let mut runtime = AgentRuntime::new(AgentRuntimeComponents {
        llm_provider: Box::new(Stub),
        dialect: Arc::new(crate::native::NativeDialect),
        ui: Arc::new(Stub),
        registry: Arc::new(ToolRegistry::new()),
        tool_capability: String::new(),
        excluded_tool_capabilities: vec![],
        stream_hidden_tools: Arc::new(|_| false),
        command_executor: Arc::new(command_executor::DefaultCommandExecutor),
        permission_handler: None,
        permissions: Default::default(),
        services_provider: Arc::new(Stub),
        output_spill: None,
        state_persistence: Box::new(capture.clone()),
        hooks: HookRegistry {
            interceptors: vec![],
            iteration_hooks: vec![],
            observers: vec![],
            dispatch: Box::new(Stub),
            compaction: Box::new(Stub),
            recovery: Box::new(Stub),
            system_prompt: Box::new(Stub),
            tool_availability: Box::new(crate::tool_offer::AllToolsAvailable),
        },
        extensions: Box::new(()),
    });
    runtime.set_session_id(Some("test-session".into()));
    (runtime, capture)
}

/// A runtime restored from what the store holds, through the serialized
/// tree rather than an in-memory alias of its messages.
fn reload(saved: Saved) -> AgentRuntime {
    let (mut restored, _) = runtime();
    let nodes = serde_json::from_value(serde_json::to_value(saved.nodes).unwrap()).unwrap();
    restored.restore_conversation(nodes, saved.active_path, saved.next_node_id, Vec::new());
    restored.set_tool_executions(saved.executions);
    restored.set_blocked_tool_results(saved.blocked_tool_results);
    restored
}

fn call(id: &str) -> ContentBlock {
    ContentBlock::new_tool_use(id, "write_file", json!({"content": "unformatted"}))
}

fn result(id: &str) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.into(),
        content: ToolResultContent::text("evidence"),
        is_error: None,
        start_time: None,
        end_time: None,
    }
}

fn text(message: &Message) -> &str {
    match &message.content {
        MessageContent::Text(text) => text,
        MessageContent::Structured(_) => panic!("expected a text message"),
    }
}

#[test]
fn checkpoint_carries_only_the_changes_since_the_previous_one() {
    let (mut agent, saved) = runtime();
    agent.append_message(Message::new_user("one")).unwrap();
    agent.append_message(Message::new_assistant("two")).unwrap();
    assert_eq!(saved.saved().last_delta, (1, 0));

    agent
        .journal
        .record(ToolExecution::create_parse_error("a".into(), "x".into()));
    agent.checkpoint().unwrap();
    assert_eq!(saved.saved().last_delta, (0, 1));

    agent.checkpoint().unwrap();
    let state = saved.saved();
    assert_eq!(state.last_delta, (0, 0));
    assert_eq!(state.nodes.len(), 2);
    assert_eq!(state.executions.len(), 1);
}

#[test]
fn checkpoint_failure_keeps_the_changes_for_the_next_attempt() {
    struct FailOnce(Capture, bool);

    impl CheckpointPersistence for FailOnce {
        fn commit(
            &mut self,
            checkpoint: &AgentCheckpoint<'_>,
            extensions: &(dyn Any + Send),
        ) -> Result<()> {
            if std::mem::replace(&mut self.1, false) {
                anyhow::bail!("disk full");
            }
            self.0.commit(checkpoint, extensions)
        }
    }

    let (mut agent, saved) = runtime();
    agent.state_persistence = Box::new(FailOnce(saved.clone(), true));
    assert!(agent.append_message(Message::new_user("one")).is_err());
    agent.append_message(Message::new_assistant("two")).unwrap();
    let state = saved.saved();
    assert_eq!(state.commits, 1);
    assert_eq!(state.last_delta, (2, 0));
    assert_eq!(state.nodes.len(), 2);
}

#[test]
fn checkpoint_legacy_history_is_imported_only_without_a_tree() {
    let (mut agent, saved) = runtime();
    agent.restore_conversation(
        BTreeMap::new(),
        Vec::new(),
        1,
        vec![Message::new_user("legacy")],
    );
    agent.append_message(Message::new_assistant("new")).unwrap();
    let mut state = saved.saved();
    assert_eq!(state.nodes.len(), 2);
    assert_eq!(state.nodes[&2].parent_id, Some(1));

    // A nonempty tree with an intentionally empty active path is authoritative
    // too: neither reactivate a branch nor import stale linear messages.
    state.active_path.clear();
    let restored = reload(state);
    assert!(restored.message_history().is_empty());
    assert_eq!(restored.conversation.nodes().len(), 2);
}

#[test]
fn checkpoint_persists_hook_edits_to_the_tree() {
    struct Correction;

    impl ToolInterceptor for Correction {
        fn try_intercept(
            &self,
            _: &ToolRequest,
            ctx: &mut LoopCtx,
        ) -> Option<Result<Box<dyn tools_core::AnyOutput>>> {
            ctx.conversation.node_mut(1).unwrap().message = Message::new_user("corrected by hook");
            Some(Ok(Box::new(crate::types::ParseError::new(
                "handled".into(),
            ))))
        }
    }

    let (mut agent, saved) = runtime();
    agent.append_message(Message::new_user("before")).unwrap();
    agent.hooks.interceptors.push(Box::new(Correction));
    assert!(
        agent
            .intercept_tool(&ToolRequest::from(&call("a")))
            .unwrap()
            .is_ok()
    );
    agent.checkpoint().unwrap();
    let state = saved.saved();
    assert_eq!(state.last_delta, (1, 0));
    assert_eq!(text(&state.nodes[&1].message), "corrected by hook");
    assert_eq!(text(&agent.message_history()[0]), "corrected by hook");
}

#[test]
fn checkpoint_formatted_input_survives_roundtrip() {
    let (mut agent, saved) = runtime();
    agent
        .append_message(Message::new_assistant_content(vec![call("a")]))
        .unwrap();
    let mut request = ToolRequest::from(&call("a"));
    request.input = json!({"content": "formatted"});
    agent.update_message_history_with_formatted_tool(&request);
    agent
        .append_message(Message::new_user_content(vec![result("a")]))
        .unwrap();

    let restored = reload(saved.saved());
    assert!(matches!(&restored.message_history()[0].content,
        MessageContent::Structured(blocks) if matches!(&blocks[0], ContentBlock::ToolUse { input, .. } if input == &request.input)));
}

#[test]
fn checkpoint_dangling_calls_without_a_record_render_as_not_run() {
    let (mut agent, saved) = runtime();
    agent
        .append_message(Message::new_assistant_content(vec![call("a"), call("b")]))
        .unwrap();
    // Partial result: the missing result must be merged into this prompt message.
    agent
        .append_message(Message::new_user_content(vec![result("a")]))
        .unwrap();

    let restored = reload(saved.saved());
    let before = serde_json::to_value(restored.message_history()).unwrap();
    let prompt = restored.render_tool_results_in_messages();
    let MessageContent::Structured(blocks) = &prompt[1].content else {
        panic!("results")
    };
    assert_eq!(
        blocks.len(),
        2,
        "partial tool results must be repaired by id"
    );
    assert!(blocks.iter().any(|block| matches!(block, ContentBlock::ToolResult { tool_use_id, content, .. }
        if tool_use_id == "b" && content.contains("did not run") && !content.contains("cancelled by user"))));
    assert_eq!(
        before,
        serde_json::to_value(restored.message_history()).unwrap()
    );
}

#[test]
fn checkpoint_dangling_tail_is_not_deleted() {
    let (mut agent, saved) = runtime();
    agent.append_message(Message::new_user("task")).unwrap();
    agent
        .append_message(Message::new_assistant_content(vec![call("a")]))
        .unwrap();

    let restored = reload(saved.saved());
    assert_eq!(restored.message_history().len(), 2);
    assert_eq!(restored.render_tool_results_in_messages().len(), 3);
}

#[test]
fn checkpoint_recovery_keeps_canonical_messages_and_tool_evidence() {
    let (mut agent, saved) = runtime();
    agent
        .append_message(Message::new_assistant_content(vec![call("a")]))
        .unwrap();
    agent
        .append_message(Message::new_user_content(vec![result("a")]))
        .unwrap();
    // A serializable large output suffices to exercise size-based recovery.
    agent.journal.record(ToolExecution::create_parse_error(
        "a".into(),
        "x".repeat(60 * 1024),
    ));
    agent.checkpoint().unwrap();
    let before = serde_json::to_value(agent.message_history()).unwrap();
    let evidence = agent.journal.entries()[0].serialize().unwrap();

    assert_eq!(agent.replace_large_tool_results().len(), 1);
    let projected = agent.render_tool_results_in_messages();
    assert!(serde_json::to_string(&projected).unwrap().len() < 10 * 1024);
    // XML/caret conversion must not re-render the original large execution.
    let text_projection = agent.convert_tool_results_to_text(projected);
    assert!(serde_json::to_string(&text_projection).unwrap().len() < 10 * 1024);
    assert!(agent.replace_large_tool_results().is_empty());
    assert_eq!(
        before,
        serde_json::to_value(agent.message_history()).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&evidence).unwrap(),
        serde_json::to_value(agent.journal.entries()[0].serialize().unwrap()).unwrap()
    );

    agent.drop_last_tool_exchange();
    assert!(agent.render_tool_results_in_messages().is_empty());
    agent.checkpoint().unwrap();
    let restored = reload(saved.saved());
    assert_eq!(
        before,
        serde_json::to_value(restored.message_history()).unwrap()
    );
    assert_eq!(restored.journal.entries().len(), 1);
    assert!(
        serde_json::to_string(&restored.render_tool_results_in_messages())
            .unwrap()
            .len()
            > 50 * 1024
    );
}

fn summary(text: &str) -> Message {
    Message {
        content: MessageContent::Text(text.into()),
        is_compaction_summary: true,
        ..Default::default()
    }
}

#[test]
fn prompt_after_compaction_opens_with_a_handoff_carrying_the_user_messages() {
    let (mut runtime, _) = runtime();
    runtime
        .append_message(Message::new_user("Explain how compaction works"))
        .unwrap();
    runtime
        .append_message(Message::new_assistant_content(vec![call("t1")]))
        .unwrap();
    runtime
        .append_message(Message::new_user_content(vec![result("t1")]))
        .unwrap();
    runtime
        .append_message(summary("Read runtime.rs; nothing edited"))
        .unwrap();
    runtime
        .append_message(Message::new_assistant("Continuing"))
        .unwrap();

    let prompt = runtime.render_tool_results_in_messages();

    assert_eq!(prompt.len(), 2);
    let handoff = text(&prompt[0]);
    assert!(handoff.starts_with("<handoff>"), "{handoff}");
    assert!(handoff.contains("Explain how compaction works"));
    assert!(
        !handoff.contains("evidence"),
        "tool results are not user messages"
    );
    assert!(handoff.contains("<summary>\nRead runtime.rs; nothing edited\n</summary>"));
    assert_eq!(text(&prompt[1]), "Continuing");
}

#[test]
fn prompt_after_a_second_compaction_carries_user_messages_from_before_the_first() {
    let (mut runtime, _) = runtime();
    runtime
        .append_message(Message::new_user("First ask"))
        .unwrap();
    runtime.append_message(summary("summary one")).unwrap();
    runtime
        .append_message(Message::new_user("Second ask"))
        .unwrap();
    runtime.append_message(summary("summary two")).unwrap();

    let prompt = runtime.render_tool_results_in_messages();

    assert_eq!(prompt.len(), 1);
    let handoff = text(&prompt[0]);
    assert!(handoff.contains("<message index=\"1\">\nFirst ask\n</message>"));
    assert!(handoff.contains("<message index=\"2\">\nSecond ask\n</message>"));
    assert!(!handoff.contains("summary one"));
    assert!(handoff.contains("<summary>\nsummary two\n</summary>"));
}

#[test]
fn prompt_after_a_new_context_is_its_prompt_alone() {
    let (mut runtime, _) = runtime();
    runtime
        .append_message(Message::new_user("Old ask"))
        .unwrap();
    runtime
        .append_message(Message::new_assistant("Done"))
        .unwrap();
    runtime
        .append_message(Message::new_context("Write the tests for X"))
        .unwrap();
    runtime
        .append_message(Message::new_assistant("Starting"))
        .unwrap();

    let prompt = runtime.render_tool_results_in_messages();

    assert_eq!(prompt.len(), 2);
    assert_eq!(prompt[0].role, MessageRole::User);
    assert_eq!(text(&prompt[0]), "Write the tests for X");
    assert_eq!(text(&prompt[1]), "Starting");
}

#[test]
fn an_empty_new_context_is_left_out_of_the_prompt() {
    let (mut runtime, _) = runtime();
    runtime
        .append_message(Message::new_user("Old ask"))
        .unwrap();
    runtime.append_message(Message::new_context("")).unwrap();
    runtime
        .append_message(Message::new_user("Fresh ask"))
        .unwrap();

    let prompt = runtime.render_tool_results_in_messages();

    assert_eq!(prompt.len(), 1);
    assert_eq!(text(&prompt[0]), "Fresh ask");
}

#[test]
fn compaction_after_a_new_context_hands_over_only_the_new_context_messages() {
    let (mut runtime, _) = runtime();
    runtime
        .append_message(Message::new_user("Old ask"))
        .unwrap();
    runtime
        .append_message(Message::new_context("Next step"))
        .unwrap();
    runtime
        .append_message(Message::new_user("Follow-up"))
        .unwrap();
    runtime.append_message(summary("summary")).unwrap();

    let prompt = runtime.render_tool_results_in_messages();

    let handoff = text(&prompt[0]);
    assert!(!handoff.contains("Old ask"), "{handoff}");
    assert!(handoff.contains("<message index=\"1\">\nNext step\n</message>"));
    assert!(handoff.contains("<message index=\"2\">\nFollow-up\n</message>"));
}

/// LLM provider answering from a script and recording the requests.
#[derive(Clone, Default)]
struct Scripted {
    responses: Arc<Mutex<std::collections::VecDeque<Vec<ContentBlock>>>>,
    requests: Arc<Mutex<Vec<LLMRequest>>>,
}

impl Scripted {
    fn answering(responses: Vec<Vec<ContentBlock>>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(responses.into())),
            ..Default::default()
        }
    }

    fn requests(&self) -> Vec<LLMRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl LLMProvider for Scripted {
    async fn send_message(
        &mut self,
        request: LLMRequest,
        _: Option<&StreamingCallback>,
    ) -> Result<llm::LLMResponse> {
        self.requests.lock().unwrap().push(request);
        let content = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("an unscripted LLM call");
        Ok(llm::LLMResponse {
            content,
            usage: llm::Usage::zero(),
            rate_limit_info: None,
            stop_reason: None,
        })
    }
}

fn runtime_answering(responses: Vec<Vec<ContentBlock>>) -> (AgentRuntime, Scripted) {
    let (mut runtime, _) = runtime();
    let llm = Scripted::answering(responses);
    runtime.llm_provider = Box::new(llm.clone());
    (runtime, llm)
}

fn last_text(request: &LLMRequest) -> String {
    match &request.messages.last().unwrap().content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Structured(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[tokio::test]
async fn generate_handoff_answers_the_request_that_ends_the_history() {
    let (mut runtime, llm) = runtime_answering(vec![vec![ContentBlock::new_text("Next: tests")]]);
    runtime
        .append_message(Message::new_user("Build X"))
        .unwrap();
    runtime
        .append_message(Message::new_assistant("Built"))
        .unwrap();
    runtime
        .append_message(Message::new_user("/handoff write the prompt"))
        .unwrap();

    let prompt = runtime.generate_handoff(None).await.unwrap();

    assert_eq!(prompt, "Next: tests");
    let requests = llm.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages.len(), 3);
    assert_eq!(last_text(&requests[0]), "/handoff write the prompt");
    assert_eq!(
        runtime.conversation.active_messages().count(),
        3,
        "generating does not change the history"
    );
}

#[tokio::test]
async fn generate_handoff_appends_a_given_prompt_to_the_request() {
    let (mut runtime, llm) = runtime_answering(vec![vec![ContentBlock::new_text("Next: tests")]]);
    runtime
        .append_message(Message::new_user("Build X"))
        .unwrap();
    runtime
        .append_message(Message::new_assistant("Built"))
        .unwrap();

    runtime
        .generate_handoff(Some("What comes next?"))
        .await
        .unwrap();

    let request = &llm.requests()[0];
    assert_eq!(request.messages.len(), 3);
    assert_eq!(last_text(request), "What comes next?");
}

#[tokio::test]
async fn generate_handoff_asks_once_more_when_answered_with_tool_calls() {
    let (mut runtime, llm) = runtime_answering(vec![
        vec![call("t1")],
        vec![ContentBlock::new_text("Next: tests")],
    ]);
    runtime
        .append_message(Message::new_user("/handoff"))
        .unwrap();

    let prompt = runtime.generate_handoff(None).await.unwrap();

    assert_eq!(prompt, "Next: tests");
    let requests = llm.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.len(), 1, "no extra message");
    let retry = last_text(&requests[1]);
    assert!(retry.starts_with("/handoff"), "{retry}");
    assert!(retry.contains("Do not call any tools"), "{retry}");
}

#[tokio::test]
async fn generate_handoff_fails_without_text() {
    let (mut runtime, _) = runtime_answering(vec![vec![call("t1")], vec![call("t2")]]);
    runtime
        .append_message(Message::new_user("/handoff"))
        .unwrap();

    assert!(runtime.generate_handoff(None).await.is_err());
}

#[test]
fn append_new_context_appends_the_boundary() {
    let (mut runtime, capture) = runtime();
    runtime
        .append_message(Message::new_user("Old ask"))
        .unwrap();

    runtime
        .append_new_context("Next step".into(), Vec::new())
        .unwrap();

    let saved = capture.saved();
    let last = &saved.nodes[saved.active_path.last().unwrap()].message;
    assert!(last.is_new_context && last.is_compaction_summary);
    assert_eq!(text(last), "Next step");
}

#[test]
fn append_new_context_carries_the_attachments() {
    let (mut runtime, capture) = runtime();
    let image = ContentBlock::Image {
        media_type: "image/png".into(),
        data: "aGk=".into(),
        start_time: None,
        end_time: None,
    };

    runtime
        .append_new_context("Next step".into(), vec![image.clone()])
        .unwrap();

    let saved = capture.saved();
    let last = &saved.nodes[saved.active_path.last().unwrap()].message;
    assert!(last.is_new_context);
    let MessageContent::Structured(blocks) = &last.content else {
        panic!("the attachments make the content structured");
    };
    assert_eq!(blocks.len(), 2);
    assert!(matches!(&blocks[0], ContentBlock::Text { text, .. } if text == "Next step"));
    assert!(matches!(&blocks[1], ContentBlock::Image { data, .. } if data == "aGk="));
}

fn blocks_text(message: &Message) -> Vec<String> {
    match &message.content {
        MessageContent::Text(text) => vec![text.clone()],
        MessageContent::Structured(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect(),
    }
}

#[test]
fn a_message_queued_after_a_new_context_joins_its_prompt() {
    let (mut runtime, _) = runtime();
    runtime
        .append_message(Message::new_context("Next step"))
        .unwrap();
    runtime
        .append_message(Message::new_user("Also this"))
        .unwrap();
    runtime
        .append_message(Message::new_assistant("On it"))
        .unwrap();

    let prompt = runtime.render_tool_results_in_messages();

    assert_eq!(prompt.len(), 2, "no consecutive user messages");
    assert_eq!(prompt[0].role, MessageRole::User);
    assert_eq!(blocks_text(&prompt[0]), ["Next step", "Also this"]);
    assert_eq!(text(&prompt[1]), "On it");
}

#[test]
fn a_message_queued_after_compaction_joins_the_handoff() {
    let (mut runtime, _) = runtime();
    runtime.append_message(Message::new_user("Ask")).unwrap();
    runtime.append_message(summary("summary")).unwrap();
    runtime
        .append_message(Message::new_user("Also this"))
        .unwrap();

    let prompt = runtime.render_tool_results_in_messages();

    assert_eq!(prompt.len(), 1);
    let texts = blocks_text(&prompt[0]);
    assert!(texts[0].starts_with("<handoff>"), "{texts:?}");
    assert_eq!(texts[1], "Also this");
}

/// Retries every failed request at once.
struct RetryAlways;

impl RecoveryPolicy for RetryAlways {
    fn classify(&self, _: &anyhow::Error, completed_retries: u32) -> RecoveryAction {
        RecoveryAction::RetryStream {
            delay: std::time::Duration::ZERO,
            attempt: completed_retries + 1,
            max_attempts: u32::MAX,
        }
    }
}

#[tokio::test]
async fn an_empty_answer_is_a_failure_not_the_end_of_the_turn() {
    let (mut runtime, llm) = runtime_answering(vec![vec![]]);
    runtime.append_message(Message::new_user("Hi")).unwrap();

    let error = runtime.run_single_iteration().await.unwrap_err();

    assert!(error.is::<crate::types::EmptyResponse>(), "{error:#}");
    assert_eq!(llm.requests().len(), 1);
}

#[tokio::test]
async fn an_empty_answer_is_retried_under_the_recovery_policy() {
    let (mut runtime, llm) = runtime_answering(vec![vec![], vec![ContentBlock::new_text("Hello")]]);
    runtime.hooks.recovery = Box::new(RetryAlways);
    runtime.append_message(Message::new_user("Hi")).unwrap();

    runtime.run_single_iteration().await.unwrap();

    assert_eq!(llm.requests().len(), 2);
    let messages: Vec<_> = runtime.conversation.active_messages().collect();
    assert_eq!(messages.len(), 2, "the empty answer is not recorded");
    assert_eq!(messages[1].role, MessageRole::Assistant);
}

/// Answers carry the API family of the client that gave them, so a session
/// that moves to another provider replays them without what only that
/// family reads; earlier answers of another family reach this one that way.
#[tokio::test]
async fn answers_record_the_api_family_that_gave_them() {
    use llm::provider_config::LlmApiClientKind;
    let (mut runtime, llm) = runtime_answering(vec![vec![ContentBlock::new_text("Hello")]]);
    runtime.llm_provider = Box::new(llm::replay::ReplayGuard::new(
        Box::new(llm.clone()),
        LlmApiClientKind::Anthropic,
    ));
    runtime.append_message(Message::new_user("Hi")).unwrap();
    runtime
        .append_message(
            Message::new_assistant_content(vec![
                ContentBlock::new_redacted_thinking("rs_1", Vec::<String>::new(), "encrypted"),
                ContentBlock::new_text("Earlier"),
            ])
            .with_origin(Some(LlmApiClientKind::OpenAiResponses)),
        )
        .unwrap();
    runtime.append_message(Message::new_user("Again")).unwrap();

    runtime.run_single_iteration().await.unwrap();

    let earlier = &llm.requests()[0].messages[1];
    assert!(
        matches!(&earlier.content, MessageContent::Structured(blocks) if blocks.len() == 1),
        "the other family's reasoning is left out: {earlier:?}"
    );
    let answer = runtime.conversation.active_messages().last().unwrap();
    assert_eq!(answer.role, MessageRole::Assistant);
    assert_eq!(answer.origin, Some(LlmApiClientKind::Anthropic));
}

/// Treats provider refusals as `Refused` and fails on everything else, like
/// the application's recovery policy.
struct RefusalsRecover;

impl RecoveryPolicy for RefusalsRecover {
    fn classify(&self, error: &anyhow::Error, _: u32) -> RecoveryAction {
        if error.is::<llm::ProviderRefusal>() {
            RecoveryAction::Refused
        } else {
            RecoveryAction::Fail
        }
    }
}

/// LLM provider that refuses or answers from a script and records the
/// requests.
#[derive(Clone, Default)]
struct Refusing {
    script: Arc<Mutex<std::collections::VecDeque<Option<Vec<ContentBlock>>>>>,
    requests: Arc<Mutex<Vec<LLMRequest>>>,
    /// Context the refusal arrives wrapped in, as a provider wrapper may add.
    context: Option<&'static str>,
}

impl Refusing {
    fn requests(&self) -> Vec<LLMRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl LLMProvider for Refusing {
    async fn send_message(
        &mut self,
        request: LLMRequest,
        _: Option<&StreamingCallback>,
    ) -> Result<llm::LLMResponse> {
        self.requests.lock().unwrap().push(request);
        let next = self.script.lock().unwrap().pop_front();
        match next.expect("an unscripted LLM call") {
            Some(content) => Ok(llm::LLMResponse {
                content,
                usage: llm::Usage::zero(),
                rate_limit_info: None,
                stop_reason: None,
            }),
            None => {
                let refusal = anyhow::Error::from(llm::ProviderRefusal {
                    category: None,
                    explanation: Some("the prompt was blocked (SAFETY).".to_string()),
                });
                Err(match self.context {
                    Some(context) => refusal.context(context),
                    None => refusal,
                })
            }
        }
    }
}

/// A runtime whose provider follows `script` (`None` refuses), with a tool
/// call `a` and its result as the newest messages.
fn runtime_after_tool_result(
    script: Vec<Option<Vec<ContentBlock>>>,
) -> (AgentRuntime, Refusing, Capture) {
    let (mut runtime, saved) = runtime();
    let llm = Refusing {
        script: Arc::new(Mutex::new(script.into())),
        ..Default::default()
    };
    runtime.llm_provider = Box::new(llm.clone());
    runtime.hooks.recovery = Box::new(RefusalsRecover);
    runtime
        .append_message(Message::new_user("Read the page"))
        .unwrap();
    runtime
        .append_message(Message::new_assistant_content(vec![call("a")]))
        .unwrap();
    runtime
        .append_message(Message::new_user_content(vec![result("a")]))
        .unwrap();
    runtime.journal.record(ToolExecution::create_parse_error(
        "a".into(),
        "content the provider blocks".into(),
    ));
    runtime.checkpoint().unwrap();
    (runtime, llm, saved)
}

/// The result of tool call `id` in the newest message of `request`.
fn tool_result_in(request: &LLMRequest, id: &str) -> (String, Option<bool>) {
    let MessageContent::Structured(blocks) = &request.messages.last().unwrap().content else {
        panic!("expected tool results");
    };
    blocks
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } if tool_use_id == id => Some((content.text_content().to_string(), *is_error)),
            _ => None,
        })
        .expect("the tool result")
}

/// A refusal right after a tool ran most likely comes from its result. The
/// loop withholds that result, tells the model why, and lets it go on.
#[tokio::test]
async fn a_refused_tool_result_is_withheld_and_the_turn_continues() {
    let (mut runtime, llm, saved) = runtime_after_tool_result(vec![
        None,
        Some(vec![ContentBlock::new_text("The page could not be read.")]),
    ]);

    runtime.run_single_iteration().await.unwrap();

    let requests = llm.requests();
    assert_eq!(requests.len(), 2);
    let (refused, _) = tool_result_in(&requests[0], "a");
    assert!(refused.contains("content the provider blocks"), "{refused}");
    let (withheld, is_error) = tool_result_in(&requests[1], "a");
    assert!(
        withheld.contains("This tool result was withheld"),
        "{withheld}"
    );
    assert!(
        withheld.contains("the prompt was blocked (SAFETY)."),
        "{withheld}"
    );
    assert!(
        !withheld.contains("content the provider blocks"),
        "{withheld}"
    );
    assert_eq!(is_error, Some(true));

    let messages: Vec<_> = runtime.conversation.active_messages().collect();
    assert_eq!(messages.last().unwrap().role, MessageRole::Assistant);

    // The blocked content stays out of every later request, also after the
    // session is loaded again for the next user message.
    let restored = reload(saved.saved());
    let rendered = serde_json::to_string(&restored.render_tool_results_in_messages()).unwrap();
    assert!(
        rendered.contains("This tool result was withheld"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("content the provider blocks"),
        "{rendered}"
    );
}

/// The notice names the provider's reason also when the refusal arrives
/// wrapped in context.
#[tokio::test]
async fn the_notice_names_the_reason_of_a_wrapped_refusal() {
    let (mut runtime, llm, _) = runtime_after_tool_result(vec![
        None,
        Some(vec![ContentBlock::new_text("The page could not be read.")]),
    ]);
    llm_with_context(&mut runtime, &llm, "request failed");

    runtime.run_single_iteration().await.unwrap();

    let (withheld, _) = tool_result_in(&llm.requests()[1], "a");
    assert!(
        withheld.contains("the prompt was blocked (SAFETY)."),
        "{withheld}"
    );
    assert!(!withheld.contains("request failed"), "{withheld}");
}

/// Let `runtime` talk to a copy of `llm` whose refusals arrive wrapped in
/// `context`; requests are still recorded in `llm`.
fn llm_with_context(runtime: &mut AgentRuntime, llm: &Refusing, context: &'static str) {
    runtime.llm_provider = Box::new(Refusing {
        context: Some(context),
        ..llm.clone()
    });
}

/// When the user's own message is refused there is nothing to withhold;
/// the refusal is reported.
#[tokio::test]
async fn a_refused_user_message_fails_the_turn() {
    let (mut runtime, _) = runtime();
    let llm = Refusing {
        script: Arc::new(Mutex::new(vec![None].into())),
        ..Default::default()
    };
    runtime.llm_provider = Box::new(llm.clone());
    runtime.hooks.recovery = Box::new(RefusalsRecover);
    runtime.append_message(Message::new_user("Hi")).unwrap();

    let error = runtime.run_single_iteration().await.unwrap_err();

    assert!(error.is::<llm::ProviderRefusal>(), "{error:#}");
    assert_eq!(llm.requests().len(), 1);
}

/// A second refusal after withholding means the cause lies elsewhere; the
/// loop reports it instead of trying again.
#[tokio::test]
async fn a_refusal_after_withholding_fails_the_turn() {
    let (mut runtime, llm, _) = runtime_after_tool_result(vec![None, None]);

    let error = runtime.run_single_iteration().await.unwrap_err();

    assert!(error.is::<llm::ProviderRefusal>(), "{error:#}");
    assert_eq!(llm.requests().len(), 2);
}
