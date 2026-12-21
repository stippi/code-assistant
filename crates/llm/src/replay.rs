//! Replaying a conversation to another provider.
//!
//! Assistant messages hold parts only the API that produced them can read:
//! thinking signatures, encrypted reasoning, Gemini thought signatures on
//! tool calls, server tool blocks. Sent to another API they are rejected (an
//! invalid signature fails the request) or misread. A session may still move
//! to a model of another provider, so every assistant message records the
//! API family that produced it ([`Message::origin`]), and [`ReplayGuard`]
//! sends messages of another family without those parts ([`make_portable`]).
//! What every model understands stays: text, images, tool calls and their
//! results.

use crate::provider_config::LlmApiClientKind;
use crate::types::{ContentBlock, LLMRequest, LLMResponse, Message, MessageContent, MessageRole};
use crate::{LLMProvider, RetryPolicy, StreamingCallback};
use anyhow::Result;
use async_trait::async_trait;

impl LlmApiClientKind {
    /// The family whose provider-bound parts this API reads back. The
    /// Responses API over WebSocket replays the same encrypted reasoning as
    /// over HTTP; every other API is a family of its own.
    pub fn replay_family(self) -> Self {
        match self {
            Self::OpenAiResponsesWs => Self::OpenAiResponses,
            other => other,
        }
    }

    /// Whether messages produced by `self` replay unchanged to `other`.
    pub fn replays_to(self, other: Self) -> bool {
        self.replay_family() == other.replay_family()
    }
}

/// Remove what only the producing API can read from `message`: reasoning
/// (its text is tied to a signature, or to encrypted content the API
/// validates), server tool blocks and thought signatures. Returns whether
/// anything was removed.
pub fn make_portable(message: &mut Message) -> bool {
    let MessageContent::Structured(blocks) = &mut message.content else {
        return false;
    };
    let before = blocks.len();
    blocks.retain(|block| {
        !matches!(
            block,
            ContentBlock::Thinking { .. }
                | ContentBlock::RedactedThinking { .. }
                | ContentBlock::ServerToolUse { .. }
                | ContentBlock::ServerToolResult { .. }
        )
    });
    let mut changed = blocks.len() != before;
    for block in blocks.iter_mut() {
        if let ContentBlock::ToolUse {
            thought_signature, ..
        } = block
            && thought_signature.take().is_some()
        {
            changed = true;
        }
    }
    changed
}

/// Prepare `messages` for the API family `target`: assistant messages of
/// another family lose their provider-bound parts, and those left empty
/// (nothing but reasoning) are left out. Messages without an origin are
/// sent as they are.
pub fn prepare_history(messages: &mut Vec<Message>, target: LlmApiClientKind) {
    messages.retain_mut(|message| {
        let foreign = message.role == MessageRole::Assistant
            && message
                .origin
                .is_some_and(|origin| !origin.replays_to(target));
        if !foreign {
            return true;
        }
        make_portable(message);
        !matches!(&message.content, MessageContent::Structured(blocks) if blocks.is_empty())
    });
}

/// Wraps a provider client with its API family: requests carry the history
/// prepared for it ([`prepare_history`]), and the agent stamps the answers
/// with [`LLMProvider::replay_origin`].
pub struct ReplayGuard {
    inner: Box<dyn LLMProvider>,
    api: LlmApiClientKind,
}

impl ReplayGuard {
    pub fn new(inner: Box<dyn LLMProvider>, api: LlmApiClientKind) -> Self {
        Self { inner, api }
    }
}

#[async_trait]
impl LLMProvider for ReplayGuard {
    async fn send_message(
        &mut self,
        mut request: LLMRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        prepare_history(&mut request.messages, self.api);
        self.inner.send_message(request, streaming_callback).await
    }

    fn set_retry_policy(&mut self, policy: RetryPolicy) {
        self.inner.set_retry_policy(policy);
    }

    fn supports_tool_search(&self) -> bool {
        self.inner.supports_tool_search()
    }

    fn replay_origin(&self) -> Option<LlmApiClientKind> {
        Some(self.api)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Usage;
    use std::sync::{Arc, Mutex};

    fn thinking(text: &str, signature: &str) -> ContentBlock {
        ContentBlock::Thinking {
            thinking: text.into(),
            signature: signature.into(),
            start_time: None,
            end_time: None,
        }
    }

    fn text(text: &str) -> ContentBlock {
        ContentBlock::Text {
            text: text.into(),
            phase: None,
            start_time: None,
            end_time: None,
        }
    }

    fn tool_use(id: &str, signature: Option<&str>) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.into(),
            name: "read_files".into(),
            input: serde_json::json!({"paths": ["a.rs"]}),
            thought_signature: signature.map(Into::into),
            start_time: None,
            end_time: None,
        }
    }

    fn redacted() -> ContentBlock {
        ContentBlock::RedactedThinking {
            id: "rs_1".into(),
            summary: Vec::new(),
            data: "encrypted".into(),
            start_time: None,
            end_time: None,
        }
    }

    fn assistant(blocks: Vec<ContentBlock>, origin: LlmApiClientKind) -> Message {
        Message::new_assistant_content(blocks).with_origin(Some(origin))
    }

    fn blocks(message: &Message) -> &[ContentBlock] {
        match &message.content {
            MessageContent::Structured(blocks) => blocks,
            MessageContent::Text(_) => panic!("structured content expected"),
        }
    }

    #[test]
    fn same_family_history_is_sent_unchanged() {
        let message = assistant(
            vec![thinking("plan", "sig"), tool_use("toolu_1", None)],
            LlmApiClientKind::Anthropic,
        );
        let mut messages = vec![message.clone()];
        prepare_history(&mut messages, LlmApiClientKind::Anthropic);
        assert_eq!(blocks(&messages[0]), blocks(&message));

        let mut messages = vec![assistant(
            vec![redacted(), text("done")],
            LlmApiClientKind::OpenAiResponsesWs,
        )];
        prepare_history(&mut messages, LlmApiClientKind::OpenAiResponses);
        assert_eq!(blocks(&messages[0]).len(), 2);
    }

    #[test]
    fn foreign_history_loses_its_provider_bound_parts() {
        let mut messages = vec![
            Message::new_user("hi"),
            assistant(
                vec![
                    thinking("plan", "anthropic-signature"),
                    text("Reading"),
                    tool_use("toolu_1", None),
                ],
                LlmApiClientKind::Anthropic,
            ),
            assistant(
                vec![redacted(), tool_use("call_2", None)],
                LlmApiClientKind::OpenAiResponses,
            ),
            assistant(
                vec![
                    thinking("gemini plan", "gemini-signature"),
                    tool_use("tool-3-0", Some("gemini-signature")),
                ],
                LlmApiClientKind::Vertex,
            ),
        ];
        prepare_history(&mut messages, LlmApiClientKind::Vertex);

        assert_eq!(messages.len(), 4);
        assert_eq!(
            blocks(&messages[1]),
            &[text("Reading"), tool_use("toolu_1", None)]
        );
        assert_eq!(blocks(&messages[2]), &[tool_use("call_2", None)]);
        // Gemini's own message keeps its reasoning and signatures.
        assert_eq!(blocks(&messages[3]).len(), 2);
        assert!(matches!(
            &blocks(&messages[3])[1],
            ContentBlock::ToolUse {
                thought_signature: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn foreign_message_of_nothing_but_reasoning_is_left_out() {
        let mut messages = vec![
            Message::new_user("hi"),
            assistant(vec![redacted()], LlmApiClientKind::OpenAiResponses),
            Message::new_user("again"),
        ];
        prepare_history(&mut messages, LlmApiClientKind::Anthropic);
        assert_eq!(messages.len(), 2);
        assert!(messages.iter().all(|m| m.role == MessageRole::User));
    }

    #[test]
    fn messages_without_origin_are_sent_unchanged() {
        let message = Message::new_assistant_content(vec![thinking("plan", "sig"), text("ok")]);
        let mut messages = vec![message];
        prepare_history(&mut messages, LlmApiClientKind::OpenAi);
        assert_eq!(blocks(&messages[0]).len(), 2);
    }

    struct Capture(Arc<Mutex<Vec<Message>>>);

    #[async_trait]
    impl LLMProvider for Capture {
        async fn send_message(
            &mut self,
            request: LLMRequest,
            _streaming_callback: Option<&StreamingCallback>,
        ) -> Result<LLMResponse> {
            *self.0.lock().unwrap() = request.messages;
            Ok(LLMResponse {
                content: vec![text("ok")],
                usage: Usage::zero(),
                ..Default::default()
            })
        }
    }

    #[tokio::test]
    async fn guard_prepares_the_request_and_names_its_family() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut guard =
            ReplayGuard::new(Box::new(Capture(sent.clone())), LlmApiClientKind::Anthropic);
        assert_eq!(guard.replay_origin(), Some(LlmApiClientKind::Anthropic));

        let request = LLMRequest {
            messages: vec![
                Message::new_user("hi"),
                assistant(
                    vec![redacted(), text("hello")],
                    LlmApiClientKind::OpenAiResponses,
                ),
            ],
            ..Default::default()
        };
        guard.send_message(request, None).await.unwrap();
        let sent = sent.lock().unwrap();
        assert_eq!(blocks(&sent[1]), &[text("hello")]);
    }
}
