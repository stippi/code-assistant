use reqwest::Response;
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime};

/// OpenAI reasoning summary item - matches API format
#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReasoningSummaryItem {
    SummaryText { text: String },
}

/// Phase label of an assistant text block, as defined by the OpenAI
/// Responses API: `commentary` is mid-turn narration (a preamble before a
/// tool call, a progress note), `final_answer` is the text that ends the
/// turn. Models from `gpt-5.3-codex` on rely on this label when the
/// conversation is replayed — without it the model cannot tell a preamble it
/// already delivered from an answer it still owes, and tends to say the
/// preamble again. Providers that emit the label set it on the block; it is
/// round-tripped verbatim on the next request. `None` means the provider did
/// not say (older models, other vendors).
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum MessagePhase {
    Commentary,
    FinalAnswer,
}

impl MessagePhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            MessagePhase::Commentary => "commentary",
            MessagePhase::FinalAnswer => "final_answer",
        }
    }
}

/// Tracks token usage for a request/response pair
#[derive(Debug, Serialize, Deserialize, PartialEq, Clone, Default)]
pub struct Usage {
    /// Number of tokens in the input (prompt)
    pub input_tokens: u32,
    /// Number of tokens in the output (completion)
    pub output_tokens: u32,
    /// Number of tokens written to cache
    #[serde(default)]
    pub cache_creation_input_tokens: u32,
    /// Number of tokens read from cache
    #[serde(default)]
    pub cache_read_input_tokens: u32,
}

impl Usage {
    pub fn zero() -> Self {
        Usage {
            input_tokens: 0,
            output_tokens: 0,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }
    }

    /// The tokens of this request that occupy the context window: input and
    /// cache writes are part of the prompt, cache reads were replayed into
    /// it, and the output joins it on the next request. Zero when the
    /// provider reported no usage, e.g. for a stream that was cut short.
    pub fn context_tokens(&self) -> u32 {
        self.input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens)
            .saturating_add(self.output_tokens)
    }

    /// Usage from a provider whose input count includes the tokens read from
    /// and written to the prompt cache (OpenAI, Gemini). `input_tokens`
    /// counts only uncached input, so every token is counted once.
    pub fn with_cache_in_input(
        total_input_tokens: u32,
        output_tokens: u32,
        cache_read_input_tokens: u32,
        cache_creation_input_tokens: u32,
    ) -> Self {
        Usage {
            input_tokens: total_input_tokens.saturating_sub(
                cache_read_input_tokens.saturating_add(cache_creation_input_tokens),
            ),
            output_tokens,
            cache_creation_input_tokens,
            cache_read_input_tokens,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    /// The tool may be left out of the model's context until the model looks
    /// for it (tool search). Providers that cannot load tools on demand send
    /// it like any other tool.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defer_loading: bool,
}

/// Generic request structure that can be mapped to different providers
#[derive(Debug, Clone)]
pub struct LLMRequest {
    pub messages: Vec<Message>,
    pub system_prompt: String,
    pub tools: Option<Vec<ToolDefinition>>,
    /// Custom text sequences that will cause the model to stop generating
    pub stop_sequences: Option<Vec<String>>,
    /// Request ID for consistent tool ID generation across providers
    pub request_id: u64,
    /// Session ID, for example used by OpenAI provider to optimize caching
    pub session_id: String,
}

impl Default for LLMRequest {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            system_prompt: String::new(),
            tools: None,
            stop_sequences: None,
            request_id: 1,
            session_id: "".to_string(),
        }
    }
}

/// The arguments of a tool call as text, for APIs that take them as text:
/// the input as JSON, or the text the model wrote when that did not parse
/// (a string input, for example a call cut off at the output limit).
pub fn tool_arguments_text(input: &serde_json::Value) -> String {
    match input {
        serde_json::Value::String(text) => text.clone(),
        input => input.to_string(),
    }
}

/// The input of a tool call for APIs that take only an object: an input
/// that is not one (arguments that did not parse) goes as an empty object.
pub fn tool_input_object(input: &serde_json::Value) -> serde_json::Value {
    match input {
        serde_json::Value::Object(_) => input.clone(),
        _ => serde_json::Value::Object(serde_json::Map::new()),
    }
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Message {
    pub role: MessageRole,
    pub content: MessageContent,
    /// Whether this message contains request-local content that should not be
    /// considered part of a stable prompt-cache prefix.
    #[serde(default, skip_serializing_if = "is_false")]
    pub volatile: bool,
    /// Request ID for assistant messages (used for consistent tool ID generation)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<u64>,
    /// Token usage for assistant messages (tracks context size and costs)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Indicates this message is a compaction summary divider
    #[serde(default)]
    pub is_compaction_summary: bool,
    /// Marks a compaction summary that opens a fresh context with a prompt
    /// (`/new`, `/handoff`) instead of summarizing the context it replaces.
    /// The content is the new context's first user message.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_new_context: bool,
    /// The API family that produced this assistant message. Its
    /// provider-bound parts (signatures, encrypted reasoning) are sent only
    /// back to that family (see [`crate::replay`]). `None` for user
    /// messages and for answers recorded before origins were kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<crate::provider_config::LlmApiClientKind>,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            role: MessageRole::User,
            content: MessageContent::Text(String::new()),
            volatile: false,
            request_id: None,
            usage: None,
            is_compaction_summary: false,
            is_new_context: false,
            origin: None,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// An image embedded inside a tool result.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResultImage {
    /// MIME type, e.g. `"image/png"`, `"image/jpeg"`.
    pub media_type: String,
    /// Base64-encoded image bytes.
    pub base64_data: String,
}

/// Content of a `ContentBlock::ToolResult`.
///
/// Most tools produce plain text. Tools like `view_images` additionally attach
/// base64-encoded images that should be sent inside the Anthropic
/// `tool_result.content` array alongside the text.
///
/// Serialization:
/// - Text-only  → JSON string  `"some text"`
/// - With images → JSON array  `[{"type":"text","text":"..."}, {"type":"image","source":{...}}]`
///
/// Deserialization accepts both forms for backward-compatibility with persisted
/// sessions that stored `content` as a plain string.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResultContent {
    text: String,
    images: Vec<ToolResultImage>,
}

impl ToolResultContent {
    /// Create text-only tool result content.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
        }
    }

    /// Create tool result content with images alongside text.
    pub fn with_images(text: impl Into<String>, images: Vec<ToolResultImage>) -> Self {
        Self {
            text: text.into(),
            images,
        }
    }

    /// Return the textual portion of the result.
    pub fn text_content(&self) -> &str {
        &self.text
    }

    /// Return the images attached to this result (empty for most tools).
    pub fn images(&self) -> &[ToolResultImage] {
        &self.images
    }

    /// Whether images are attached.
    pub fn has_images(&self) -> bool {
        !self.images.is_empty()
    }

    /// Whether the text portion is empty.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Check if the text portion contains a substring.
    pub fn contains(&self, needle: &str) -> bool {
        self.text.contains(needle)
    }
}

impl<S: Into<String>> From<S> for ToolResultContent {
    fn from(s: S) -> Self {
        Self::text(s)
    }
}

impl std::fmt::Display for ToolResultContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

// Custom serde: serialize as string when text-only, as array when images present.
impl Serialize for ToolResultContent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.images.is_empty() {
            // Text-only: serialize as plain JSON string for backward compat
            serializer.serialize_str(&self.text)
        } else {
            // Mixed: serialize as array of content blocks
            use serde::ser::SerializeSeq;
            let len = 1 + self.images.len();
            let mut seq = serializer.serialize_seq(Some(len))?;
            seq.serialize_element(&serde_json::json!({
                "type": "text",
                "text": self.text,
            }))?;
            for img in &self.images {
                seq.serialize_element(&serde_json::json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": img.media_type,
                        "data": img.base64_data,
                    }
                }))?;
            }
            seq.end()
        }
    }
}

impl<'de> Deserialize<'de> for ToolResultContent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de;

        struct Visitor;

        impl<'de> de::Visitor<'de> for Visitor {
            type Value = ToolResultContent;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a string or an array of content blocks")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(ToolResultContent::text(v))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(ToolResultContent::text(v))
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut text = String::new();
                let mut images = Vec::new();

                while let Some(block) = seq.next_element::<serde_json::Value>()? {
                    match block.get("type").and_then(|t| t.as_str()) {
                        Some("text") => {
                            if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                                if !text.is_empty() {
                                    text.push('\n');
                                }
                                text.push_str(t);
                            }
                        }
                        Some("image") => {
                            if let Some(source) = block.get("source") {
                                let media_type = source
                                    .get("media_type")
                                    .and_then(|m| m.as_str())
                                    .unwrap_or("image/png")
                                    .to_string();
                                let base64_data = source
                                    .get("data")
                                    .and_then(|d| d.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                images.push(ToolResultImage {
                                    media_type,
                                    base64_data,
                                });
                            }
                        }
                        _ => {
                            // Unknown block type — skip
                        }
                    }
                }

                Ok(ToolResultContent { text, images })
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Assistant,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Structured(Vec<ContentBlock>),
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
#[serde(tag = "type")]
pub enum ContentBlock {
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        signature: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        start_time: Option<SystemTime>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_time: Option<SystemTime>,
    },

    #[serde(rename = "redacted_thinking")]
    RedactedThinking {
        id: String,
        summary: Vec<ReasoningSummaryItem>, // Structured summary items matching API format
        data: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        start_time: Option<SystemTime>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_time: Option<SystemTime>,
    },

    #[serde(rename = "text")]
    Text {
        text: String,
        /// Responses API phase label of this text (see [`MessagePhase`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<MessagePhase>,
        #[serde(skip_serializing_if = "Option::is_none")]
        start_time: Option<SystemTime>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_time: Option<SystemTime>,
    },

    #[serde(rename = "image")]
    Image {
        /// Image format (e.g., "image/jpeg", "image/png")
        media_type: String,
        /// Base64-encoded image data
        data: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        start_time: Option<SystemTime>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_time: Option<SystemTime>,
    },

    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        thought_signature: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        start_time: Option<SystemTime>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_time: Option<SystemTime>,
    },

    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: ToolResultContent,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        start_time: Option<SystemTime>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_time: Option<SystemTime>,
    },

    /// A call of a tool the provider runs itself (e.g. Anthropic's tool
    /// search). The agent never executes it; it is kept so the conversation
    /// replays unchanged to the provider that produced it. Other providers
    /// leave it out.
    #[serde(rename = "server_tool_use")]
    ServerToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        start_time: Option<SystemTime>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_time: Option<SystemTime>,
    },

    /// The result of a [`ContentBlock::ServerToolUse`], exactly as the
    /// provider sent it: `result_type` is the provider's block type (e.g.
    /// `tool_search_tool_result`), `content` its payload.
    #[serde(rename = "server_tool_result")]
    ServerToolResult {
        tool_use_id: String,
        result_type: String,
        content: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        start_time: Option<SystemTime>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_time: Option<SystemTime>,
    },
}

/// Rate limit information extracted from LLM provider headers
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct RateLimitInfo {
    /// Maximum tokens per minute/request limit
    pub tokens_limit: Option<u32>,
    /// Remaining tokens in current window
    pub tokens_remaining: Option<u32>,
}

/// Why the model stopped generating, as the provider reported it (Anthropic
/// `stop_reason`, Gemini `finishReason`, Chat Completions `finish_reason`,
/// Responses `status` / `incomplete_details.reason`, Ollama `done_reason`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model ended its answer, or emitted a stop sequence.
    Finished,
    /// The model stopped to have its tool calls run (only providers that
    /// say so: Anthropic, Chat Completions).
    ToolUse,
    /// The answer reached the output token limit of the request and is cut
    /// off: its last part (text, or a tool call's arguments) is incomplete.
    OutputLimit,
    /// The answer filled the model's context window and is cut off like at
    /// the output limit (Anthropic `model_context_window_exceeded`).
    ContextWindow,
    /// The model refused or a content filter stopped the answer after part
    /// of it was generated. Without any usable part the client fails with
    /// [`ProviderRefusal`] instead.
    Refused,
    /// The streaming callback ended the stream (see
    /// [`crate::StopStreaming`]); what streamed until then is the answer.
    StoppedByCallback,
    /// Any other reason, in the provider's word.
    Other(String),
}

impl StopReason {
    /// Whether the answer was cut off by a token limit, so that its last
    /// part may be incomplete.
    pub fn is_cut_off(&self) -> bool {
        matches!(self, StopReason::OutputLimit | StopReason::ContextWindow)
    }

    /// The limit a cut-off answer ran into, for messages ("the output
    /// limit"); `None` when the answer was not cut off.
    pub fn limit_name(&self) -> Option<&'static str> {
        match self {
            StopReason::OutputLimit => Some("the output limit"),
            StopReason::ContextWindow => Some("the context window"),
            _ => None,
        }
    }
}

/// Generic response structure
#[derive(Debug, Deserialize, Clone, Default)]
pub struct LLMResponse {
    pub content: Vec<ContentBlock>,
    pub usage: Usage,
    /// Rate limit information from provider headers
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_info: Option<RateLimitInfo>,
    /// Why the model stopped; `None` when the provider did not say.
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
}

impl LLMResponse {
    /// Distribute timestamps across all content blocks in the response
    /// For non-streaming responses where we have request start and response end times
    pub fn set_distributed_timestamps(
        &mut self,
        request_start: SystemTime,
        response_end: SystemTime,
    ) {
        if self.content.is_empty() {
            return;
        }

        let total_duration = response_end
            .duration_since(request_start)
            .unwrap_or(Duration::from_millis(0));
        let num_blocks = self.content.len();

        if num_blocks == 1 {
            // Single block gets the full duration
            if let Some(block) = self.content.first_mut() {
                block.set_timestamps(request_start, response_end);
            }
        } else {
            // Distribute time evenly across blocks
            let duration_per_block = total_duration / num_blocks as u32;

            for (i, block) in self.content.iter_mut().enumerate() {
                let block_start = request_start + (duration_per_block * i as u32);
                let block_end = if i == num_blocks - 1 {
                    // Last block ends at response_end to account for any rounding
                    response_end
                } else {
                    block_start + duration_per_block
                };

                block.set_timestamps(block_start, block_end);
            }
        }
    }

    /// Compare this LLMResponse content with another, ignoring timestamps
    /// Useful for testing where timestamps may vary
    pub fn content_eq_ignore_timestamps(&self, other: &[ContentBlock]) -> bool {
        content_blocks_eq_ignore_timestamps(&self.content, other)
    }
}

/// Compare two slices of ContentBlocks, ignoring timestamps
/// Useful for testing where timestamps may vary
pub fn content_blocks_eq_ignore_timestamps(a: &[ContentBlock], b: &[ContentBlock]) -> bool {
    if a.len() != b.len() {
        return false;
    }

    a.iter()
        .zip(b.iter())
        .all(|(block_a, block_b)| block_a.eq_ignore_timestamps(block_b))
}

/// Common error types for all LLM providers
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("Rate limit exceeded: {0}")]
    RateLimit(String),

    #[error("Authentication failed: {0}")]
    Authentication(String),

    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    #[error("Service error: {0}")]
    ServiceError(String),

    #[error("Service overloaded: {0}")]
    Overloaded(String),

    #[error("Network error: {0}")]
    NetworkError(String),

    #[error("Unknown error: {0}")]
    Unknown(String),
}

/// The provider declined to answer the request under its usage or content
/// policy. Usually the HTTP request itself succeeded, but the answer carries
/// no content, only the reason for the refusal; Azure OpenAI instead rejects
/// a filtered prompt with status 400 (see `utils::check_response_error`).
///
/// A refusal depends only on the request content, so sending the same
/// request again is refused again. Retry logic must treat this error as
/// permanent and show it to the user once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProviderRefusal {
    /// The policy area the provider names, for example `cyber`.
    pub category: Option<String>,
    /// The provider's human-readable explanation.
    pub explanation: Option<String>,
}

impl std::fmt::Display for ProviderRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let category = self.category.as_deref().filter(|c| !c.trim().is_empty());
        let explanation = self
            .explanation
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty());
        write!(f, "The provider refused this request")?;
        match (category, explanation) {
            (Some(category), Some(explanation)) => {
                write!(f, " ({category} content policy): {explanation}")
            }
            (Some(category), None) => write!(f, " ({category} content policy)."),
            (None, Some(explanation)) => write!(f, ": {explanation}"),
            (None, None) => write!(
                f,
                " under its usage policy. Sending the same request again would be refused again."
            ),
        }
    }
}

impl std::error::Error for ProviderRefusal {}

impl ProviderRefusal {
    /// Whether an answer has nothing the user or the agent could use: no
    /// text and no tool call. Reasoning or a tool the API ran itself (tool
    /// search) alone does not count, because the turn would end without a
    /// reply. A refusal that comes with such an answer is reported as an
    /// error instead of an empty reply.
    pub fn answer_is_empty(content: &[ContentBlock]) -> bool {
        content.iter().all(|block| match block {
            ContentBlock::Text { text, .. } => text.trim().is_empty(),
            ContentBlock::ToolUse { .. } | ContentBlock::Image { .. } => false,
            ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            | ContentBlock::ToolResult { .. }
            | ContentBlock::ServerToolUse { .. }
            | ContentBlock::ServerToolResult { .. } => true,
        })
    }
}

/// Context wrapper for API errors that includes rate limit information
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct ApiErrorContext<T> {
    pub error: ApiError,
    pub rate_limits: Option<T>,
}

/// Base trait for rate limit information
pub trait RateLimitHandler: Sized {
    /// Create a new instance from response headers
    fn from_response(response: &Response) -> Self;

    /// Get the delay duration before the next retry
    fn get_retry_delay(&self) -> Duration;

    /// Log the current rate limit status
    fn log_status(&self);
}

impl Message {
    /// The boundary that opens a fresh context whose first user message is
    /// `prompt` (empty: the next user message opens it).
    pub fn new_context(prompt: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            content: MessageContent::Text(prompt.into()),
            is_compaction_summary: true,
            is_new_context: true,
            ..Default::default()
        }
    }

    pub fn new_user(text: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            content: MessageContent::Text(text.into()),
            ..Default::default()
        }
    }

    pub fn new_assistant(text: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: MessageContent::Text(text.into()),
            ..Default::default()
        }
    }

    pub fn new_user_content(content: Vec<ContentBlock>) -> Self {
        Self {
            role: MessageRole::User,
            content: MessageContent::Structured(content),
            ..Default::default()
        }
    }

    pub fn new_assistant_content(content: Vec<ContentBlock>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: MessageContent::Structured(content),
            ..Default::default()
        }
    }

    pub fn with_request_id(mut self, request_id: u64) -> Self {
        self.request_id = Some(request_id);
        self
    }

    pub fn with_origin(mut self, origin: Option<crate::provider_config::LlmApiClientKind>) -> Self {
        self.origin = origin;
        self
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn with_volatile(mut self, volatile: bool) -> Self {
        self.volatile = volatile;
        self
    }
}

impl ContentBlock {
    /// Create a thinking content block from a String
    pub fn new_thinking(text: impl Into<String>, signature: impl Into<String>) -> Self {
        ContentBlock::Thinking {
            thinking: text.into(),
            signature: signature.into(),
            start_time: None,
            end_time: None,
        }
    }

    /// Create a redacted thinking content block from an id, String and summary items
    pub fn new_redacted_thinking(
        id: impl Into<String>,
        summary_items: Vec<impl Into<String>>,
        data: impl Into<String>,
    ) -> Self {
        ContentBlock::RedactedThinking {
            id: id.into(),
            summary: summary_items
                .into_iter()
                .map(|item| ReasoningSummaryItem::SummaryText { text: item.into() })
                .collect(),
            data: data.into(),
            start_time: None,
            end_time: None,
        }
    }

    /// Create a text content block from a String
    pub fn new_text(text: impl Into<String>) -> Self {
        ContentBlock::Text {
            text: text.into(),
            phase: None,
            start_time: None,
            end_time: None,
        }
    }

    /// Whether this block belongs to a tool the provider runs itself
    /// ([`ContentBlock::ServerToolUse`], [`ContentBlock::ServerToolResult`]).
    pub fn is_server_tool(&self) -> bool {
        matches!(
            self,
            ContentBlock::ServerToolUse { .. } | ContentBlock::ServerToolResult { .. }
        )
    }

    /// The Responses API phase label of a text block (`None` for other
    /// block kinds and for text without a label).
    pub fn phase(&self) -> Option<MessagePhase> {
        match self {
            ContentBlock::Text { phase, .. } => *phase,
            _ => None,
        }
    }

    /// Set the phase label on a text block; other block kinds are returned
    /// unchanged.
    pub fn with_phase(mut self, new_phase: Option<MessagePhase>) -> Self {
        if let ContentBlock::Text { phase, .. } = &mut self {
            *phase = new_phase;
        }
        self
    }

    /// Create an image content block from raw image data
    pub fn new_image(media_type: impl Into<String>, data: impl AsRef<[u8]>) -> Self {
        use base64::Engine as _;
        ContentBlock::Image {
            media_type: media_type.into(),
            data: base64::engine::general_purpose::STANDARD.encode(data.as_ref()),
            start_time: None,
            end_time: None,
        }
    }

    /// Create an image content block from base64-encoded data
    pub fn new_image_base64(media_type: impl Into<String>, base64_data: impl Into<String>) -> Self {
        ContentBlock::Image {
            media_type: media_type.into(),
            data: base64_data.into(),
            start_time: None,
            end_time: None,
        }
    }

    pub fn new_tool_use(
        id: impl Into<String>,
        name: impl Into<String>,
        input: impl Into<serde_json::Value>,
    ) -> Self {
        ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input: input.into(),
            thought_signature: None,
            start_time: None,
            end_time: None,
        }
    }

    pub fn new_tool_result(tool_use_id: impl Into<String>, content: impl Into<String>) -> Self {
        ContentBlock::ToolResult {
            tool_use_id: tool_use_id.into(),
            content: ToolResultContent::text(content),
            is_error: None,
            start_time: None,
            end_time: None,
        }
    }

    pub fn new_error_tool_result(
        tool_use_id: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        ContentBlock::ToolResult {
            tool_use_id: tool_use_id.into(),
            content: ToolResultContent::text(content),
            is_error: Some(true),
            start_time: None,
            end_time: None,
        }
    }

    /// Create a tool result that includes images alongside text.
    pub fn new_tool_result_with_images(
        tool_use_id: impl Into<String>,
        text: impl Into<String>,
        images: Vec<ToolResultImage>,
    ) -> Self {
        ContentBlock::ToolResult {
            tool_use_id: tool_use_id.into(),
            content: ToolResultContent::with_images(text, images),
            is_error: None,
            start_time: None,
            end_time: None,
        }
    }

    /// Get the start time of this content block
    pub fn start_time(&self) -> Option<SystemTime> {
        match self {
            ContentBlock::Thinking { start_time, .. } => *start_time,
            ContentBlock::RedactedThinking { start_time, .. } => *start_time,
            ContentBlock::Text { start_time, .. } => *start_time,
            ContentBlock::Image { start_time, .. } => *start_time,
            ContentBlock::ToolUse { start_time, .. } => *start_time,
            ContentBlock::ToolResult { start_time, .. } => *start_time,
            ContentBlock::ServerToolUse { start_time, .. } => *start_time,
            ContentBlock::ServerToolResult { start_time, .. } => *start_time,
        }
    }

    /// Get the end time of this content block
    pub fn end_time(&self) -> Option<SystemTime> {
        match self {
            ContentBlock::Thinking { end_time, .. } => *end_time,
            ContentBlock::RedactedThinking { end_time, .. } => *end_time,
            ContentBlock::Text { end_time, .. } => *end_time,
            ContentBlock::Image { end_time, .. } => *end_time,
            ContentBlock::ToolUse { end_time, .. } => *end_time,
            ContentBlock::ToolResult { end_time, .. } => *end_time,
            ContentBlock::ServerToolUse { end_time, .. } => *end_time,
            ContentBlock::ServerToolResult { end_time, .. } => *end_time,
        }
    }

    /// Set the start time of this content block
    pub fn set_start_time(&mut self, time: SystemTime) -> &mut Self {
        match self {
            ContentBlock::Thinking { start_time, .. } => *start_time = Some(time),
            ContentBlock::RedactedThinking { start_time, .. } => *start_time = Some(time),
            ContentBlock::Text { start_time, .. } => *start_time = Some(time),
            ContentBlock::Image { start_time, .. } => *start_time = Some(time),
            ContentBlock::ToolUse { start_time, .. } => *start_time = Some(time),
            ContentBlock::ToolResult { start_time, .. } => *start_time = Some(time),
            ContentBlock::ServerToolUse { start_time, .. } => *start_time = Some(time),
            ContentBlock::ServerToolResult { start_time, .. } => *start_time = Some(time),
        }
        self
    }

    /// Set the end time of this content block
    pub fn set_end_time(&mut self, time: SystemTime) -> &mut Self {
        match self {
            ContentBlock::Thinking { end_time, .. } => *end_time = Some(time),
            ContentBlock::RedactedThinking { end_time, .. } => *end_time = Some(time),
            ContentBlock::Text { end_time, .. } => *end_time = Some(time),
            ContentBlock::Image { end_time, .. } => *end_time = Some(time),
            ContentBlock::ToolUse { end_time, .. } => *end_time = Some(time),
            ContentBlock::ToolResult { end_time, .. } => *end_time = Some(time),
            ContentBlock::ServerToolUse { end_time, .. } => *end_time = Some(time),
            ContentBlock::ServerToolResult { end_time, .. } => *end_time = Some(time),
        }
        self
    }

    /// Set both start and end times of this content block
    pub fn set_timestamps(&mut self, start_time: SystemTime, end_time: SystemTime) -> &mut Self {
        self.set_start_time(start_time);
        self.set_end_time(end_time);
        self
    }

    /// Set the start time of this content block (consuming version for chaining)
    pub fn with_start_time(mut self, time: SystemTime) -> Self {
        self.set_start_time(time);
        self
    }

    /// Set the end time of this content block (consuming version for chaining)
    pub fn with_end_time(mut self, time: SystemTime) -> Self {
        self.set_end_time(time);
        self
    }

    /// Set both start and end times of this content block (consuming version for chaining)
    pub fn with_timestamps(mut self, start_time: SystemTime, end_time: SystemTime) -> Self {
        self.set_timestamps(start_time, end_time);
        self
    }

    /// Get the duration of this content block if both timestamps are available
    pub fn duration(&self) -> Option<Duration> {
        match (self.start_time(), self.end_time()) {
            (Some(start), Some(end)) => end.duration_since(start).ok(),
            _ => None,
        }
    }

    /// Compare this ContentBlock with another, ignoring timestamps
    /// Useful for testing where timestamps may vary
    pub fn eq_ignore_timestamps(&self, other: &ContentBlock) -> bool {
        match (self, other) {
            (ContentBlock::Text { text: a, .. }, ContentBlock::Text { text: b, .. }) => a == b,
            (
                ContentBlock::Image {
                    media_type: a_type,
                    data: a_data,
                    ..
                },
                ContentBlock::Image {
                    media_type: b_type,
                    data: b_data,
                    ..
                },
            ) => a_type == b_type && a_data == b_data,
            (
                ContentBlock::Thinking {
                    thinking: a_thinking,
                    signature: a_sig,
                    ..
                },
                ContentBlock::Thinking {
                    thinking: b_thinking,
                    signature: b_sig,
                    ..
                },
            ) => a_thinking == b_thinking && a_sig == b_sig,
            (
                ContentBlock::RedactedThinking {
                    id: a_id,
                    summary: a_summary,
                    data: a_data,
                    ..
                },
                ContentBlock::RedactedThinking {
                    id: b_id,
                    summary: b_summary,
                    data: b_data,
                    ..
                },
            ) => a_id == b_id && a_summary == b_summary && a_data == b_data,
            (
                ContentBlock::ToolUse {
                    id: a_id,
                    name: a_name,
                    input: a_input,
                    thought_signature: a_signature,
                    ..
                },
                ContentBlock::ToolUse {
                    id: b_id,
                    name: b_name,
                    input: b_input,
                    thought_signature: b_signature,
                    ..
                },
            ) => {
                a_id == b_id && a_name == b_name && a_input == b_input && a_signature == b_signature
            }
            (
                ContentBlock::ToolResult {
                    tool_use_id: a_id,
                    content: a_content,
                    is_error: a_error,
                    ..
                },
                ContentBlock::ToolResult {
                    tool_use_id: b_id,
                    content: b_content,
                    is_error: b_error,
                    ..
                },
            ) => a_id == b_id && a_content == b_content && a_error == b_error,
            _ => false, // Different variants
        }
    }
}
