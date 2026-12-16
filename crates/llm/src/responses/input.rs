//! The request side: the history rendered as Responses API input items,
//! plus the request fields both transports set the same way.

use crate::types::*;
use serde::Serialize;
use tracing::warn;

/// Whether a model supports explicit prompt cache breakpoints.
///
/// Per OpenAI docs, explicit prompt caching is supported by "GPT-5.6 and later
/// model families". Older models reject requests containing
/// `prompt_cache_breakpoint`, so this must stay conservative.
pub(crate) fn model_supports_explicit_cache(model_lower: &str) -> bool {
    let Some(pos) = model_lower.find("gpt-") else {
        return false;
    };
    let version: String = model_lower[pos + 4..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let mut parts = version.split('.');
    let major: u32 = match parts.next().and_then(|p| p.parse().ok()) {
        Some(m) => m,
        None => return false,
    };
    let minor: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    major > 5 || (major == 5 && minor >= 6)
}

/// Ask for the encrypted reasoning items when the request reasons: the
/// clients run stateless (`store: false`), so they are the only way to carry
/// reasoning into the next turn. Models without reasoning reject the field.
pub(crate) fn request_encrypted_reasoning(request: &mut serde_json::Value) {
    if request.get("reasoning").is_some_and(|r| r.is_object()) {
        request["include"] = serde_json::json!(["reasoning.encrypted_content"]);
    }
}

/// Render a tool definition as a Responses API function tool.
///
/// Without an explicit `strict`, the Responses API normalizes the schema into
/// strict mode, which makes every property required: the model then fills
/// optional parameters with placeholders (`""`, `0`, `[0, 0]`) that the tools
/// cannot tell from real values. Opting out lets it omit them.
pub(crate) fn function_tool(tool: ToolDefinition) -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.parameters,
        "strict": false,
    })
}

/// Input item for the Responses API
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum InputItem {
    Message {
        role: String,
        content: Vec<ContentItem>,
        /// Phase label of an assistant message (`commentary` / `final_answer`),
        /// resent verbatim so the model can tell delivered preambles from the
        /// answer it still owes. Never set on user messages.
        #[serde(skip_serializing_if = "Option::is_none")]
        phase: Option<MessagePhase>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: FunctionCallOutput,
    },
    Reasoning {
        id: String,
        summary: Vec<serde_json::Value>,
        encrypted_content: String,
    },
}

/// Explicit cache breakpoint marker on an input content block (GPT-5.6+).
///
/// Marks the end of a cacheable prompt prefix, including the marked block and
/// all prompt content rendered before it. Older models reject this field, so
/// it must only be sent when `model_supports_explicit_cache` allows it.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PromptCacheBreakpoint {
    mode: String,
}

impl PromptCacheBreakpoint {
    pub(crate) fn explicit() -> Self {
        Self {
            mode: "explicit".to_string(),
        }
    }
}

/// `output` of a `function_call_output` item: plain text, or a list of
/// input content when the tool result carries images (screenshots), which a
/// string cannot hold.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum FunctionCallOutput {
    Text(String),
    Content(Vec<ContentItem>),
}

impl From<&ToolResultContent> for FunctionCallOutput {
    fn from(content: &ToolResultContent) -> Self {
        if !content.has_images() {
            return Self::Text(content.text_content().to_string());
        }
        let mut items = vec![ContentItem::input_text(content.text_content().to_string())];
        items.extend(content.images().iter().map(|image| {
            ContentItem::input_image(format!(
                "data:{};base64,{}",
                image.media_type, image.base64_data
            ))
        }));
        Self::Content(items)
    }
}

/// Content item within messages
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ContentItem {
    InputText {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    InputImage {
        image_url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    OutputText {
        text: String,
    },
}

impl ContentItem {
    pub(crate) fn input_text(text: String) -> Self {
        Self::InputText {
            text,
            prompt_cache_breakpoint: None,
        }
    }

    pub(crate) fn input_image(image_url: String) -> Self {
        Self::InputImage {
            image_url,
            prompt_cache_breakpoint: None,
        }
    }

    /// Set the explicit cache breakpoint if this is an input block that
    /// supports one. Returns whether the marker could be applied.
    pub(crate) fn try_mark_cache_breakpoint(&mut self) -> bool {
        match self {
            Self::InputText {
                prompt_cache_breakpoint,
                ..
            }
            | Self::InputImage {
                prompt_cache_breakpoint,
                ..
            } => {
                *prompt_cache_breakpoint = Some(PromptCacheBreakpoint::explicit());
                true
            }
            Self::OutputText { .. } => false,
        }
    }
}

/// The request's full `input`: the system prompt as a leading developer
/// message, then the converted history. Never the top-level `instructions`
/// field: newer models (gpt-6.2) render it after the input and never cache
/// it, while a leading developer message is cached with every model. Being
/// the first item, it also belongs to the prefix the WebSocket client's
/// incremental input compares.
pub(crate) fn request_input(
    system_prompt: String,
    messages: Vec<Message>,
    explicit_cache: bool,
) -> Vec<InputItem> {
    let mut input = convert_messages(messages, explicit_cache);
    if !system_prompt.is_empty() {
        // The system prompt (plus tools rendered before it) is the largest
        // stable prefix — always mark it, mirroring the Anthropic client.
        let mut system_item = ContentItem::input_text(system_prompt);
        if explicit_cache {
            system_item.try_mark_cache_breakpoint();
        }
        input.insert(
            0,
            InputItem::Message {
                role: "developer".to_string(),
                content: vec![system_item],
                phase: None,
            },
        );
    }
    input
}

/// Convert internal messages to Responses API input items, optionally
/// placing explicit cache breakpoints at stable history positions.
pub(crate) fn convert_messages(messages: Vec<Message>, explicit_cache: bool) -> Vec<InputItem> {
    let cache_positions = if explicit_cache {
        crate::prompt_caching::cache_marker_positions(&messages)
    } else {
        Vec::new()
    };

    let mut result = Vec::new();
    // Number of converted items after each message, so marker positions
    // (message indices) can be mapped back to converted input items.
    let mut items_after_message = Vec::with_capacity(messages.len());

    for message in messages {
        match message.content {
            MessageContent::Text(text) => {
                // Assistant text must use OutputText; InputText is only valid
                // for user-role messages. A plain text message has no tool
                // use, so assistant text is the final answer.
                let (role, content_item, phase) = match message.role {
                    MessageRole::User => ("user", ContentItem::input_text(text), None),
                    MessageRole::Assistant => (
                        "assistant",
                        ContentItem::OutputText { text },
                        Some(MessagePhase::FinalAnswer),
                    ),
                };
                result.push(InputItem::Message {
                    role: role.to_string(),
                    content: vec![content_item],
                    phase,
                });
            }
            MessageContent::Structured(blocks) => {
                convert_structured_message(&message.role, &blocks, &mut result);
            }
        }
        items_after_message.push(result.len());
    }

    for &position in &cache_positions {
        apply_cache_breakpoint(&mut result, items_after_message[position]);
    }

    result
}

/// Place an explicit cache breakpoint on the last breakpoint-eligible content
/// block within `items[..end]`.
///
/// A breakpoint marks the end of the cached prefix including everything
/// rendered before it, but is only valid on input blocks (`input_text`,
/// `input_image`). Function calls, tool outputs and assistant text cannot
/// carry one, so the marker is shifted backwards to the nearest eligible
/// block. The scan only depends on content before the anchor, which is stable
/// across requests, so placement stays deterministic.
///
/// Markers serialize as part of the input items, so the WebSocket client's
/// incremental input naturally falls back to a full resend whenever marker
/// positions move — the previously cached token prefix stays valid because
/// markers are not prompt content.
fn apply_cache_breakpoint(items: &mut [InputItem], end: usize) {
    for item in items[..end].iter_mut().rev() {
        if let InputItem::Message { content, .. } = item {
            for content_item in content.iter_mut().rev() {
                if content_item.try_mark_cache_breakpoint() {
                    return;
                }
            }
        }
    }
}

/// Message content collected for one `message` input item. Assistant text
/// carries its phase label at item level, so a run of text is cut into a new
/// item wherever the label changes.
struct PendingMessage {
    role: &'static str,
    content: Vec<ContentItem>,
    phase: Option<MessagePhase>,
}

impl PendingMessage {
    fn new(role: &'static str) -> Self {
        Self {
            role,
            content: Vec::new(),
            phase: None,
        }
    }

    fn push(&mut self, item: ContentItem, phase: Option<MessagePhase>, items: &mut Vec<InputItem>) {
        if !self.content.is_empty() && self.phase != phase {
            self.flush(items);
        }
        self.phase = phase;
        self.content.push(item);
    }

    fn flush(&mut self, items: &mut Vec<InputItem>) {
        if self.content.is_empty() {
            return;
        }
        items.push(InputItem::Message {
            role: self.role.to_string(),
            content: std::mem::take(&mut self.content),
            phase: self.phase.take(),
        });
    }
}

/// Convert one structured message into input items: text (and user images)
/// gather into `message` items, reasoning, tool calls and tool results become
/// items of their own. Shared by the history conversion and by the WebSocket
/// client's record of what the server already holds, so both render a
/// response identically.
pub(crate) fn convert_structured_message(
    role: &MessageRole,
    blocks: &[ContentBlock],
    result: &mut Vec<InputItem>,
) {
    let is_assistant = *role == MessageRole::Assistant;
    let role_str = if is_assistant { "assistant" } else { "user" };

    // Text the provider did not label (older models, other vendors, text
    // rewritten by the client) falls back to the structural reading: text
    // next to a tool call is a preamble, text on its own is the answer.
    let has_tool_use = blocks
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
    let fallback_phase = if is_assistant {
        Some(if has_tool_use {
            MessagePhase::Commentary
        } else {
            MessagePhase::FinalAnswer
        })
    } else {
        None
    };

    let mut pending = PendingMessage::new(role_str);

    for block in blocks {
        match block {
            ContentBlock::Text { text, phase, .. } => {
                if is_assistant {
                    pending.push(
                        ContentItem::OutputText { text: text.clone() },
                        phase.or(fallback_phase),
                        result,
                    );
                } else {
                    pending.push(ContentItem::input_text(text.clone()), None, result);
                }
            }
            // Tools another provider ran itself (Anthropic's tool search) mean
            // nothing here.
            ContentBlock::ServerToolUse { .. } | ContentBlock::ServerToolResult { .. } => {}
            ContentBlock::Image {
                media_type, data, ..
            } => {
                // `input_image` is user content; assistant images (none of
                // the Responses providers produce any) are not round-tripped.
                if !is_assistant {
                    let image_url = format!("data:{media_type};base64,{data}");
                    pending.push(ContentItem::input_image(image_url), None, result);
                }
            }
            ContentBlock::Thinking { .. } => {
                // Visible reasoning has no input form: replayed as text, the
                // model would take it for something it said. What carries
                // reasoning into the next turn is the encrypted content of
                // `RedactedThinking`.
                pending.flush(result);
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } => {
                pending.flush(result);
                result.push(InputItem::FunctionCallOutput {
                    call_id: tool_use_id.clone(),
                    output: content.into(),
                });
            }
            ContentBlock::RedactedThinking {
                id, summary, data, ..
            } => {
                pending.flush(result);
                // Without encrypted content the item cannot be resent: the
                // API would look it up by its id, which it does not keep
                // (`store: false`).
                if data.is_empty() {
                    continue;
                }
                // Convert structured summary items back to API format for input
                let summary_json: Vec<serde_json::Value> = summary
                    .iter()
                    .map(|item| match item {
                        ReasoningSummaryItem::SummaryText { text } => {
                            serde_json::json!({"type": "summary_text", "text": text})
                        }
                    })
                    .collect();
                result.push(InputItem::Reasoning {
                    id: id.clone(),
                    summary: summary_json,
                    encrypted_content: data.clone(),
                });
            }
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                pending.flush(result);
                if !is_assistant {
                    warn!("ToolUse blocks should only appear in assistant messages");
                }
                result.push(InputItem::FunctionCall {
                    call_id: id.clone(),
                    name: name.clone(),
                    arguments: serde_json::to_string(input).unwrap_or_else(|_| input.to_string()),
                });
            }
        }
    }

    pending.flush(result);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_convert_simple_text_message() {
        let messages = vec![Message::new_user("Hello")];

        let converted = convert_messages(messages, false);
        assert_eq!(converted.len(), 1);

        match &converted[0] {
            InputItem::Message { role, content, .. } => {
                assert_eq!(role, "user");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ContentItem::InputText { text, .. } => {
                        assert_eq!(text, "Hello");
                    }
                    _ => panic!("Expected InputText"),
                }
            }
            _ => panic!("Expected Message"),
        }
    }

    #[test]
    fn test_convert_assistant_text_message() {
        // Test that assistant messages with simple text use OutputText, not InputText
        let messages = vec![Message::new_assistant("Hello from assistant")];

        let converted = convert_messages(messages, false);
        assert_eq!(converted.len(), 1);

        match &converted[0] {
            InputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ContentItem::OutputText { text, .. } => {
                        assert_eq!(text, "Hello from assistant");
                    }
                    _ => panic!("Expected OutputText for assistant message"),
                }
            }
            _ => panic!("Expected Message"),
        }
    }

    #[test]
    fn test_convert_tool_result_message() {
        let messages = vec![Message::new_user_content(vec![
            ContentBlock::new_tool_result("test_id", "Tool output"),
        ])];

        let converted = convert_messages(messages, false);
        assert_eq!(
            serde_json::to_value(&converted).unwrap(),
            serde_json::json!([{
                "type": "function_call_output",
                "call_id": "test_id",
                "output": "Tool output",
            }])
        );
    }

    #[test]
    fn test_function_tools_opt_out_of_strict_mode() {
        let tool = function_tool(ToolDefinition {
            name: "click".to_string(),
            description: "Click".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"ref": {"type": "string"}},
            }),
            defer_loading: false,
        });
        assert_eq!(
            tool,
            serde_json::json!({
                "type": "function",
                "name": "click",
                "description": "Click",
                "parameters": {
                    "type": "object",
                    "properties": {"ref": {"type": "string"}},
                },
                "strict": false,
            })
        );
    }

    #[test]
    fn test_tool_result_images_travel_in_function_call_output() {
        let messages = vec![Message::new_user_content(vec![
            ContentBlock::new_tool_result_with_images(
                "call_1",
                "Screenshot taken",
                vec![crate::types::ToolResultImage {
                    media_type: "image/jpeg".to_string(),
                    base64_data: "QUJD".to_string(),
                }],
            ),
        ])];

        let converted = convert_messages(messages, false);
        assert_eq!(
            serde_json::to_value(&converted).unwrap(),
            serde_json::json!([{
                "type": "function_call_output",
                "call_id": "call_1",
                "output": [
                    {"type": "input_text", "text": "Screenshot taken"},
                    {"type": "input_image", "image_url": "data:image/jpeg;base64,QUJD"},
                ],
            }])
        );
    }

    #[test]
    fn test_reasoning_round_trip_preservation() {
        // Simulate a conversation where:
        // 1. User asks a question
        // 2. Assistant responds with encrypted reasoning + text
        // 3. User asks a follow-up
        // 4. The encrypted reasoning should be preserved in the next request

        let conversation = vec![
            Message::new_user("What's 2+2?"),
            Message::new_assistant_content(vec![
                ContentBlock::new_redacted_thinking(
                    "rs_12345",
                    vec!["Math reasoning"],
                    "encrypted_math_reasoning",
                ),
                ContentBlock::new_text("2+2 equals 4."),
            ]),
            Message::new_user("What about 3+3?"),
        ];

        let converted = convert_messages(conversation, false);
        assert_eq!(converted.len(), 4);

        // First: User question
        match &converted[0] {
            InputItem::Message { role, content, .. } => {
                assert_eq!(role, "user");
                assert_eq!(content.len(), 1);
            }
            _ => panic!("Expected user message"),
        }

        // Second: Encrypted reasoning preserved (maintains original order)
        match &converted[1] {
            InputItem::Reasoning {
                id,
                summary,
                encrypted_content,
            } => {
                assert_eq!(id, "rs_12345");
                assert_eq!(summary.len(), 1);
                // Verify the JSON format is correct
                assert_eq!(
                    summary[0],
                    serde_json::json!({"type": "summary_text", "text": "Math reasoning"})
                );
                assert_eq!(encrypted_content, "encrypted_math_reasoning");
            }
            _ => panic!("Expected Reasoning item"),
        }

        // Third: Assistant response text
        match &converted[2] {
            InputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ContentItem::OutputText { text, .. } => {
                        assert_eq!(text, "2+2 equals 4.");
                    }
                    _ => panic!("Expected OutputText"),
                }
            }
            _ => panic!("Expected assistant message"),
        }

        // Fourth: Follow-up user question
        match &converted[3] {
            InputItem::Message { role, content, .. } => {
                assert_eq!(role, "user");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ContentItem::InputText { text, .. } => {
                        assert_eq!(text, "What about 3+3?");
                    }
                    _ => panic!("Expected InputText"),
                }
            }
            _ => panic!("Expected user message"),
        }
    }

    #[test]
    fn test_order_preservation_mixed_content() {
        let messages = vec![Message::new_assistant_content(vec![
            ContentBlock::new_text("First text"),
            ContentBlock::new_tool_use(
                "tool_123",
                "test_tool",
                serde_json::json!({"arg": "value"}),
            ),
            ContentBlock::new_text("Second text"),
            ContentBlock::new_redacted_thinking("rs_456", vec!["Some reasoning"], "encrypted_data"),
            ContentBlock::new_text("Third text"),
        ])];

        let converted = convert_messages(messages, false);
        assert_eq!(converted.len(), 5);

        // First: First text
        match &converted[0] {
            InputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ContentItem::OutputText { text, .. } => {
                        assert_eq!(text, "First text");
                    }
                    _ => panic!("Expected OutputText"),
                }
            }
            _ => panic!("Expected Message"),
        }

        // Second: Tool use
        match &converted[1] {
            InputItem::FunctionCall { call_id, name, .. } => {
                assert_eq!(call_id, "tool_123");
                assert_eq!(name, "test_tool");
            }
            _ => panic!("Expected FunctionCall"),
        }

        // Third: Second text
        match &converted[2] {
            InputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ContentItem::OutputText { text, .. } => {
                        assert_eq!(text, "Second text");
                    }
                    _ => panic!("Expected OutputText"),
                }
            }
            _ => panic!("Expected Message"),
        }

        // Fourth: Reasoning
        match &converted[3] {
            InputItem::Reasoning { id, .. } => {
                assert_eq!(id, "rs_456");
            }
            _ => panic!("Expected Reasoning"),
        }

        // Fifth: Third text
        match &converted[4] {
            InputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ContentItem::OutputText { text, .. } => {
                        assert_eq!(text, "Third text");
                    }
                    _ => panic!("Expected OutputText"),
                }
            }
            _ => panic!("Expected Message"),
        }
    }

    #[test]
    fn test_convert_redacted_thinking_to_input() {
        let messages = vec![Message::new_assistant_content(vec![
            ContentBlock::new_redacted_thinking(
                "rs_67890",
                vec!["Previous reasoning"],
                "encrypted_reasoning_data",
            ),
            ContentBlock::new_text("Based on my reasoning, here's the answer."),
        ])];

        let converted = convert_messages(messages, false);
        assert_eq!(converted.len(), 2);

        // First should be the encrypted reasoning (maintains original order)
        match &converted[0] {
            InputItem::Reasoning {
                id,
                summary,
                encrypted_content,
            } => {
                assert_eq!(id, "rs_67890");
                assert_eq!(summary.len(), 1);
                assert_eq!(
                    summary[0],
                    serde_json::json!({"type": "summary_text", "text": "Previous reasoning"})
                );
                assert_eq!(encrypted_content, "encrypted_reasoning_data");
            }
            _ => panic!("Expected Reasoning item"),
        }

        // Second should be the message content
        match &converted[1] {
            InputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ContentItem::OutputText { text, .. } => {
                        assert_eq!(text, "Based on my reasoning, here's the answer.");
                    }
                    _ => panic!("Expected OutputText"),
                }
            }
            _ => panic!("Expected Message"),
        }
    }

    #[test]
    fn encrypted_reasoning_is_requested_only_with_reasoning() {
        let mut reasoning = serde_json::json!({ "reasoning": { "effort": "high" } });
        request_encrypted_reasoning(&mut reasoning);
        assert_eq!(reasoning["include"][0], "reasoning.encrypted_content");

        let mut plain = serde_json::json!({ "model": "gpt-4o" });
        request_encrypted_reasoning(&mut plain);
        assert!(plain.get("include").is_none());
    }

    #[test]
    fn test_system_prompt_leads_input_as_developer_message() {
        let messages = vec![Message::new_user("Hello")];

        let input = request_input("You are helpful.".to_string(), messages.clone(), true);
        let json = serde_json::to_value(&input).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 2);
        assert_eq!(json[0]["role"], "developer");
        assert_eq!(json[0]["content"][0]["text"], "You are helpful.");
        assert_eq!(
            json[0]["content"][0]["prompt_cache_breakpoint"]["mode"],
            "explicit"
        );
        assert_eq!(json[1]["role"], "user");

        let input = request_input("You are helpful.".to_string(), messages.clone(), false);
        let json = serde_json::to_value(&input).unwrap();
        assert!(
            json[0]["content"][0]
                .get("prompt_cache_breakpoint")
                .is_none()
        );

        let input = request_input(String::new(), messages, false);
        let json = serde_json::to_value(&input).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 1);
        assert_eq!(json[0]["role"], "user");
    }

    fn message_phase(item: &InputItem) -> Option<MessagePhase> {
        match item {
            InputItem::Message { phase, .. } => *phase,
            other => panic!("expected a message item, got {other:?}"),
        }
    }

    /// A pure-text assistant message (no tool use) is a final answer.
    #[test]
    fn test_unlabeled_text_only_message_is_final_answer() {
        let messages = vec![Message::new_assistant("Hello from assistant")];
        let converted = convert_messages(messages, false);
        assert_eq!(converted.len(), 1);
        assert_eq!(
            message_phase(&converted[0]),
            Some(MessagePhase::FinalAnswer)
        );
    }

    /// Unlabeled assistant text next to a tool call is a preamble, on every
    /// text run of that message.
    #[test]
    fn test_unlabeled_text_next_to_tool_use_is_commentary() {
        let messages = vec![Message::new_assistant_content(vec![
            ContentBlock::new_text("First thought."),
            ContentBlock::new_tool_use("call_1", "search", serde_json::json!({"query": "test"})),
            ContentBlock::new_text("Second thought."),
        ])];
        let converted = convert_messages(messages, false);
        // Message("First thought."), FunctionCall, Message("Second thought.")
        assert_eq!(converted.len(), 3);
        assert_eq!(message_phase(&converted[0]), Some(MessagePhase::Commentary));
        assert!(matches!(&converted[1], InputItem::FunctionCall { .. }));
        assert_eq!(message_phase(&converted[2]), Some(MessagePhase::Commentary));
    }

    /// User messages never carry a phase.
    #[test]
    fn test_phase_not_set_on_user_messages() {
        let messages = vec![Message::new_user("Hello")];
        let converted = convert_messages(messages, false);
        assert_eq!(converted.len(), 1);
        assert_eq!(message_phase(&converted[0]), None);
        match &converted[0] {
            InputItem::Message { content, .. } => {
                assert!(matches!(content[0], ContentItem::InputText { .. }));
            }
            _ => panic!("Expected Message"),
        }
    }

    /// A response holding commentary followed by the final answer stays two
    /// message items, each with its own label.
    #[test]
    fn test_mixed_phases_split_into_separate_message_items() {
        let messages = vec![Message::new_assistant_content(vec![
            ContentBlock::new_text("Kurz nachdenken.").with_phase(Some(MessagePhase::Commentary)),
            ContentBlock::new_text("Die Antwort ist vier.")
                .with_phase(Some(MessagePhase::FinalAnswer)),
        ])];
        let converted = convert_messages(messages, false);
        assert_eq!(converted.len(), 2);
        assert_eq!(message_phase(&converted[0]), Some(MessagePhase::Commentary));
        assert_eq!(
            message_phase(&converted[1]),
            Some(MessagePhase::FinalAnswer)
        );
    }

    /// On the wire the label sits on the message item, never on the
    /// `output_text` content part.
    #[test]
    fn test_phase_serializes_on_the_message_item() {
        let item = InputItem::Message {
            role: "assistant".to_string(),
            content: vec![ContentItem::OutputText {
                text: "done".to_string(),
            }],
            phase: Some(MessagePhase::Commentary),
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["type"], "message");
        assert_eq!(json["phase"], "commentary");
        assert_eq!(json["content"][0]["type"], "output_text");
        assert!(json["content"][0].get("phase").is_none());

        let user = InputItem::Message {
            role: "user".to_string(),
            content: vec![ContentItem::input_text("hello".to_string())],
            phase: None,
        };
        let json = serde_json::to_value(&user).unwrap();
        assert!(json.get("phase").is_none());
    }

    #[test]
    fn test_model_supports_explicit_cache_version_gating() {
        // GPT-5.6 and later model families support explicit cache breakpoints
        assert!(model_supports_explicit_cache("gpt-5.6"));
        assert!(model_supports_explicit_cache("gpt-5.6-codex"));
        assert!(model_supports_explicit_cache("gpt-5.7-mini"));
        assert!(model_supports_explicit_cache("gpt-6"));

        // Older models reject the field and must not receive it
        assert!(!model_supports_explicit_cache("gpt-5"));
        assert!(!model_supports_explicit_cache("gpt-5-codex"));
        assert!(!model_supports_explicit_cache("gpt-5.1"));
        assert!(!model_supports_explicit_cache("gpt-4o"));
        assert!(!model_supports_explicit_cache("o3-mini"));
        assert!(!model_supports_explicit_cache("o1"));
    }

    fn content_items_with_breakpoint(items: &[InputItem]) -> Vec<usize> {
        items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| match item {
                InputItem::Message { content, .. } => content
                    .iter()
                    .any(|c| {
                        matches!(
                            c,
                            ContentItem::InputText {
                                prompt_cache_breakpoint: Some(_),
                                ..
                            } | ContentItem::InputImage {
                                prompt_cache_breakpoint: Some(_),
                                ..
                            }
                        )
                    })
                    .then_some(idx),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn test_explicit_cache_breakpoints_on_user_messages() {
        // 10 user messages → markers at message indices 4 and 9 (1:1 items)
        let messages: Vec<Message> = (0..10)
            .map(|i| Message::new_user(format!("Message {i}")))
            .collect();
        let items = convert_messages(messages, true);
        assert_eq!(content_items_with_breakpoint(&items), vec![4, 9]);

        // Without explicit caching no markers are placed
        let messages: Vec<Message> = (0..10)
            .map(|i| Message::new_user(format!("Message {i}")))
            .collect();
        let items = convert_messages(messages, false);
        assert!(content_items_with_breakpoint(&items).is_empty());
    }

    #[test]
    fn test_explicit_cache_breakpoint_shifts_to_eligible_block() {
        // Message index 4 is a tool result (function_call_output, no
        // breakpoint support) — the marker must shift back to the nearest
        // input block, the user message at index 3.
        let messages = vec![
            Message::new_user("Message 0"),
            Message::new_assistant("Answer 0"),
            Message::new_user("Message 1"),
            Message::new_user("Message 2"),
            Message::new_user_content(vec![ContentBlock::new_tool_result("call_1", "result")]),
        ];

        let items = convert_messages(messages, true);
        assert_eq!(content_items_with_breakpoint(&items), vec![3]);
    }

    #[test]
    fn test_prompt_cache_breakpoint_serialization() {
        let mut item = ContentItem::input_text("hello".to_string());
        let json = serde_json::to_value(&item).unwrap();
        assert!(json.get("prompt_cache_breakpoint").is_none());

        assert!(item.try_mark_cache_breakpoint());
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["prompt_cache_breakpoint"]["mode"], "explicit");
    }

    #[test]
    fn test_user_image_keeps_its_media_type() {
        let blocks = vec![ContentBlock::Image {
            media_type: "image/jpeg".to_string(),
            data: "QUJD".to_string(),
            start_time: None,
            end_time: None,
        }];
        let mut items = Vec::new();
        convert_structured_message(&MessageRole::User, &blocks, &mut items);

        let json = serde_json::to_value(&items).unwrap();
        assert_eq!(
            json[0]["content"][0]["image_url"],
            "data:image/jpeg;base64,QUJD"
        );
    }
}
