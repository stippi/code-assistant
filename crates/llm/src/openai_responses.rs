//! OpenAI Responses API Provider
//!
//! This module implements an LLM provider for OpenAI's new Responses API, which is the more
//! modern format OpenAI will support going forward. Key features:
//!
//! - **Stateless Mode**: Uses `store: false` for compliance with Zero Data Retention (ZDR) requirements
//! - **Encrypted Reasoning**: Supports encrypted reasoning content that can be passed between requests
//! - **Function Calling**: Native support for the Responses API function calling format
//! - **Streaming**: Full streaming support with proper event handling
//! - **Rate Limiting**: Uses retry-after headers for proper rate limit handling
//!
//! ## Usage
//!
//! ```rust,no_run
//! use llm::{OpenAIResponsesClient, LLMProvider, LLMRequest, MessageRole, MessageContent};
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let mut client = OpenAIResponsesClient::new(
//!         "your-api-key".to_string(),
//!         "gpt-5".to_string(),
//!         "https://api.openai.com/v1".to_string(),
//!     );
//!
//!     let request = LLMRequest {
//!         system_prompt: "You are a helpful assistant.".to_string(),
//!         messages: vec![],
//!         tools: None,
//!         stop_sequences: None,
//!         request_id: 1,
//!         session_id: "session-123".to_string(),
//!     };
//!
//!     let response = client.send_message(request, None).await?;
//!     println!("Response: {:?}", response);
//!     Ok(())
//! }
//! ```
//!
//! ## Reasoning Preservation
//!
//! The provider automatically handles encrypted reasoning content preservation across requests.
//! When the API returns encrypted reasoning (as `ContentBlock::RedactedThinking`), it will
//! be automatically included in subsequent requests to maintain reasoning context in stateless mode.

use crate::{
    ApiError, CallbackRef, LLMProvider, RateLimitHandler, StreamingCallback, StreamingChunk,
    recording::{APIRecorder, PlaybackState},
    streaming::{ChunkStream, HttpChunkStream, PlaybackChunkStream},
    types::*,
    utils,
};
use anyhow::Result;
use async_trait::async_trait;
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tracing::{debug, warn};

/// State tracking for reasoning during streaming
#[derive(Debug, Default)]
struct ReasoningState {
    /// The summary part being streamed: reasoning item id plus summary index
    /// (one reasoning item can carry several summary parts)
    current_part: Option<(String, Option<u32>)>,
    current_item_content: String,
    completed_items: Vec<ReasoningSummaryItem>,
    reasoning_block_id: Option<String>, // Track the actual reasoning item ID from OpenAI
    received_completed_reasoning: bool, // Track if we got a completed reasoning item from API
}

/// Trait for providing authentication headers
#[async_trait]
pub trait AuthProvider: Send + Sync {
    async fn get_auth_headers(&self) -> Result<Vec<(String, String)>>;
}

/// Trait for customizing requests before sending
pub trait RequestCustomizer: Send + Sync {
    fn customize_request(&self, request: &mut serde_json::Value) -> Result<()>;
    fn get_additional_headers(&self) -> Vec<(String, String)>;
    fn customize_url(&self, base_url: &str, streaming: bool) -> String;
}

/// Default API key authentication provider
pub struct ApiKeyAuth {
    api_key: String,
}

impl ApiKeyAuth {
    pub fn new(api_key: String) -> Self {
        Self { api_key }
    }
}

#[async_trait]
impl AuthProvider for ApiKeyAuth {
    async fn get_auth_headers(&self) -> Result<Vec<(String, String)>> {
        Ok(vec![(
            "Authorization".to_string(),
            format!("Bearer {}", self.api_key),
        )])
    }
}

/// Default request customizer for OpenAI Responses API
pub struct DefaultRequestCustomizer;

impl RequestCustomizer for DefaultRequestCustomizer {
    fn customize_request(&self, _request: &mut serde_json::Value) -> Result<()> {
        Ok(())
    }

    fn get_additional_headers(&self) -> Vec<(String, String)> {
        vec![(
            "OpenAI-Beta".to_string(),
            "responses=experimental".to_string(),
        )]
    }

    fn customize_url(&self, base_url: &str, _streaming: bool) -> String {
        format!("{base_url}/responses")
    }
}

/// OpenAI Responses API request structure
#[derive(Debug, Serialize)]
struct ResponsesRequest {
    model: String,
    input: Vec<ResponseInputItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<String>,
    #[serde(default)]
    parallel_tool_calls: bool,
    #[serde(default)]
    store: bool,
    #[serde(default)]
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
}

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
/// client runs stateless (`store: false`), so they are the only way to carry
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

/// Place an explicit cache breakpoint on the last breakpoint-eligible content
/// block within `items[..end]`.
///
/// A breakpoint marks the end of the cached prefix including everything
/// rendered before it, but is only valid on input blocks (`input_text`,
/// `input_image`). Function calls, tool outputs and assistant text cannot
/// carry one, so the marker is shifted backwards to the nearest eligible
/// block. The scan only depends on content before the anchor, which is stable
/// across requests, so placement stays deterministic.
fn apply_cache_breakpoint(items: &mut [ResponseInputItem], end: usize) {
    for item in items[..end].iter_mut().rev() {
        if let ResponseInputItem::Message { content, .. } = item {
            for content_item in content.iter_mut().rev() {
                if content_item.try_mark_cache_breakpoint() {
                    return;
                }
            }
        }
    }
}

/// Input item for the Responses API
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseInputItem {
    Message {
        role: String,
        content: Vec<ResponseContentItem>,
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
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum FunctionCallOutput {
    Text(String),
    Content(Vec<ResponseContentItem>),
}

impl From<&ToolResultContent> for FunctionCallOutput {
    fn from(content: &ToolResultContent) -> Self {
        if !content.has_images() {
            return Self::Text(content.text_content().to_string());
        }
        let mut items = vec![ResponseContentItem::input_text(
            content.text_content().to_string(),
        )];
        items.extend(content.images().iter().map(|image| {
            ResponseContentItem::input_image(format!(
                "data:{};base64,{}",
                image.media_type, image.base64_data
            ))
        }));
        Self::Content(items)
    }
}

/// Content item within messages
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseContentItem {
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

impl ResponseContentItem {
    fn input_text(text: String) -> Self {
        Self::InputText {
            text,
            prompt_cache_breakpoint: None,
        }
    }

    fn input_image(image_url: String) -> Self {
        Self::InputImage {
            image_url,
            prompt_cache_breakpoint: None,
        }
    }

    /// Set the explicit cache breakpoint if this is an input block that
    /// supports one. Returns whether the marker could be applied.
    fn try_mark_cache_breakpoint(&mut self) -> bool {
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

/// Response structure from the Responses API
#[derive(Debug, Deserialize)]
struct ResponsesResponse {
    #[allow(dead_code)]
    id: String,
    output: Vec<ResponseOutputItem>,
    #[serde(default)]
    usage: Option<ResponsesUsage>,
    /// Why the response stopped early, when its status is `incomplete`.
    #[serde(default)]
    incomplete_details: Option<IncompleteDetails>,
}

/// Why a response is `incomplete`, for example `max_output_tokens` or
/// `content_filter`.
#[derive(Debug, Default, Deserialize)]
struct IncompleteDetails {
    #[serde(default)]
    reason: Option<String>,
}

impl IncompleteDetails {
    /// The reason from a streamed `response` object, if it has one.
    fn reason_in(response: Option<&serde_json::Value>) -> Option<String> {
        response?
            .get("incomplete_details")?
            .get("reason")?
            .as_str()
            .map(str::to_string)
    }
}

/// Output item from the response
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseOutputItem {
    Message {
        #[serde(default)]
        #[allow(dead_code)]
        id: Option<String>,
        #[allow(dead_code)]
        role: String,
        content: Vec<ResponseOutputContent>,
        /// Phase label the model attached to this message; carried on the
        /// resulting text blocks and resent with them.
        #[serde(default)]
        phase: Option<MessagePhase>,
    },
    Reasoning {
        id: String,
        #[serde(default)]
        summary: Vec<ReasoningSummary>,
        #[serde(default)]
        content: Vec<ReasoningContent>,
        #[serde(default)]
        encrypted_content: Option<String>,
    },
    FunctionCall {
        #[serde(default)]
        #[allow(dead_code)]
        id: Option<String>,
        call_id: String,
        name: String,
        arguments: String,
    },
}

/// Content within output messages
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseOutputContent {
    OutputText {
        text: String,
    },
    /// The model declined to answer; `refusal` is its explanation.
    Refusal {
        refusal: String,
    },
}

/// The refusal texts in `output`, joined, when a message holds any.
fn output_refusal(output: &[ResponseOutputItem]) -> Option<String> {
    let refusals: Vec<&str> = output
        .iter()
        .filter_map(|item| match item {
            ResponseOutputItem::Message { content, .. } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|part| match part {
            ResponseOutputContent::Refusal { refusal } => Some(refusal.as_str()),
            ResponseOutputContent::OutputText { .. } => None,
        })
        .collect();
    (!refusals.is_empty()).then(|| refusals.join("\n"))
}

/// The refusal to report instead of `content` when the answer has nothing
/// usable and the model either refused (`refusal` text) or the content
/// filter stopped the response (`incomplete_reason`).
pub(crate) fn refusal_error(
    content: &[ContentBlock],
    refusal: Option<String>,
    incomplete_reason: Option<&str>,
) -> Option<ProviderRefusal> {
    if !ProviderRefusal::answer_is_empty(content) {
        return None;
    }
    if refusal.is_some() {
        return Some(ProviderRefusal {
            category: None,
            explanation: refusal,
        });
    }
    (incomplete_reason == Some("content_filter")).then(|| ProviderRefusal {
        category: None,
        explanation: Some("The provider's content filter stopped the response.".to_string()),
    })
}

/// Reasoning summary item
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ReasoningSummary {
    SummaryText { text: String },
}

/// Reasoning content item
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ReasoningContent {
    ReasoningText { text: String },
}

/// Usage information from the response
#[derive(Debug, Deserialize)]
struct ResponsesUsage {
    input_tokens: u32,
    output_tokens: u32,
    #[allow(dead_code)]
    total_tokens: u32,
    #[serde(default)]
    input_tokens_details: Option<InputTokensDetails>,
    #[serde(default)]
    #[allow(dead_code)]
    output_tokens_details: Option<OutputTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct InputTokensDetails {
    cached_tokens: u32,
    /// Tokens written to the prompt cache (explicit caching, GPT-5.6+).
    #[serde(default)]
    cache_write_tokens: u32,
}

impl ResponsesUsage {
    /// Convert to the provider-independent `Usage`; OpenAI reports
    /// `input_tokens` inclusive of cached (and cache-write) tokens.
    fn to_usage(&self) -> Usage {
        let (cache_read, cache_write) = self
            .input_tokens_details
            .as_ref()
            .map(|d| (d.cached_tokens, d.cache_write_tokens))
            .unwrap_or((0, 0));
        Usage::with_cache_in_input(
            self.input_tokens,
            self.output_tokens,
            cache_read,
            cache_write,
        )
    }
}

#[derive(Debug, Deserialize)]
struct OutputTokensDetails {
    #[allow(dead_code)]
    reasoning_tokens: u32,
}

/// Streaming event from the Responses API
#[derive(Debug, Deserialize)]
struct StreamEvent {
    #[serde(rename = "type")]
    event_type: String,
    #[serde(default)]
    response: Option<serde_json::Value>,
    #[serde(default)]
    item: Option<serde_json::Value>,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    response_id: Option<String>,
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    summary_index: Option<u32>,
    #[serde(default)]
    error: Option<StreamErrorPayload>,
    /// The full refusal text of a `response.refusal.done` event.
    #[serde(default)]
    refusal: Option<String>,
}

/// Error payload nested inside an "error" stream event
#[derive(Debug, Deserialize)]
struct StreamErrorPayload {
    #[serde(default, rename = "type")]
    error_type: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// Rate limit information from response headers (or, over the WebSocket,
/// from an error frame)
#[derive(Debug, Default)]
pub(crate) struct ResponsesRateLimitInfo {
    pub(crate) retry_after: Option<Duration>,
}

impl RateLimitHandler for ResponsesRateLimitInfo {
    fn from_response(response: &Response) -> Self {
        let headers = response.headers();

        let retry_after = headers
            .get("retry-after")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .map(Duration::from_secs);

        Self { retry_after }
    }

    fn get_retry_delay(&self) -> Duration {
        self.retry_after.unwrap_or(Duration::from_secs(60))
    }

    fn log_status(&self) {
        if let Some(retry_after) = self.retry_after {
            debug!("Rate limit - retry after: {}s", retry_after.as_secs());
        }
    }
}

/// The provider error a Responses API error names, by its `type` and `code`;
/// both are optional. One classification for `error` events,
/// `response.failed` events and the WebSocket client's error frames, so a
/// code is treated the same wherever it arrives.
///
/// A named code decides; the type only when there is no code (OpenAI sends
/// a spent budget as type `rate_limit_error` with code
/// `credit_balance_exhausted`, which waiting does not cure). Transient, so
/// retried by the client:
/// - rate limits: `rate_limit_exceeded` (Responses `response.failed`),
///   `rate_limit_error` with `slow_down` (OpenAI error codes guide),
///   `too_many_requests` (Azure OpenAI's edge);
/// - overloaded: `service_unavailable_error` with `server_is_overloaded`
///   (OpenAI error codes guide), `overloaded_error` (Anthropic errors, also
///   in `anthropic.rs`);
/// - server errors: `server_error` (Responses `response.failed`), `api_error`
///   and `timeout_error` (Anthropic errors);
/// - an error naming neither type nor code: nothing says the request was at
///   fault, so it counts as a failure on the server's side.
///
/// Every other named code (`context_length_exceeded`, `insufficient_quota`,
/// `invalid_prompt`, …) fails the same way again, so it becomes
/// `ApiError::InvalidRequest`, which is not retried; the agent loop
/// recognises `context_length_exceeded` in the message and compacts.
pub(crate) fn response_error(error_type: &str, code: &str, message: &str) -> ApiError {
    let message = if message.is_empty() {
        "the response failed"
    } else {
        message
    };
    let error_msg = if error_type.is_empty() && code.is_empty() {
        message.to_string()
    } else if error_type == code || code.is_empty() {
        format!("{error_type}: {message}")
    } else if error_type.is_empty() {
        format!("{code}: {message}")
    } else {
        format!("{error_type} ({code}): {message}")
    };

    let name = if code.is_empty() { error_type } else { code };
    match name {
        "" => ApiError::ServiceError(error_msg),
        "rate_limit_exceeded" | "rate_limit_error" | "slow_down" | "too_many_requests" => {
            ApiError::RateLimit(error_msg)
        }
        "server_is_overloaded" | "service_unavailable_error" | "overloaded_error" => {
            ApiError::Overloaded(error_msg)
        }
        "server_error" | "api_error" | "timeout_error" => ApiError::ServiceError(error_msg),
        _ => ApiError::InvalidRequest(error_msg),
    }
}

/// Convert an SSE `error` event payload into an `anyhow::Error` that flows through
/// the standard retry pipeline (`handle_retryable_error`), classified by
/// [`response_error`].
///
/// Unlike HTTP 429 responses, stream-level error events do not carry a
/// `retry-after` header. These errors typically originate from a frontend/edge
/// throttling layer (note the `x-ms-fe-error` header observed in practice) and
/// represent transient overload rather than a hard model-side rate limit.
/// We therefore seed the retry context with a short base delay so the first
/// retry happens quickly; the existing exponential backoff in
/// `handle_retryable_error` will still spread subsequent attempts (5s → 10s →
/// 20s → 40s ...).
fn stream_error_to_api_error(payload: Option<StreamErrorPayload>) -> anyhow::Error {
    /// Base retry delay used when an SSE error event is received. The first
    /// retry happens after this delay; subsequent retries double it.
    const STREAM_ERROR_BASE_RETRY_DELAY: Duration = Duration::from_secs(5);

    let payload = payload.unwrap_or(StreamErrorPayload {
        error_type: None,
        code: None,
        message: None,
    });
    let error = response_error(
        payload.error_type.as_deref().unwrap_or_default(),
        payload.code.as_deref().unwrap_or_default(),
        payload.message.as_deref().unwrap_or("stream error"),
    );

    ApiErrorContext {
        error,
        rate_limits: Some(ResponsesRateLimitInfo {
            retry_after: Some(STREAM_ERROR_BASE_RETRY_DELAY),
        }),
    }
    .into()
}

/// Convert the `response` object of a `response.failed` event into an error
/// naming the provider's code and message, classified by [`response_error`].
pub(crate) fn failed_response_error(response: Option<&serde_json::Value>) -> anyhow::Error {
    let error = response.and_then(|r| r.get("error"));
    let field = |name: &str| {
        error
            .and_then(|e| e.get(name))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
    };
    ApiErrorContext {
        error: response_error("", field("code"), field("message")),
        rate_limits: Some(ResponsesRateLimitInfo::default()),
    }
    .into()
}

pub struct OpenAIResponsesClient {
    client: Client,
    base_url: String,
    model: String,
    /// How often and how patiently failed requests are sent again.
    retry_policy: crate::RetryPolicy,
    auth_provider: Box<dyn AuthProvider>,
    request_customizer: Box<dyn RequestCustomizer>,
    recorder: Option<APIRecorder>,
    playback: Option<PlaybackState>,
    custom_config: Option<serde_json::Value>,
    /// Whether explicit cache breakpoints may be sent at all. Some backends
    /// (e.g. the ChatGPT/Codex backend) reject `prompt_cache_breakpoint`
    /// even for models that support it on the OpenAI API.
    explicit_cache_enabled: bool,
}

impl OpenAIResponsesClient {
    pub fn default_base_url() -> String {
        "https://api.openai.com/v1".to_string()
    }

    pub fn new(api_key: String, model: String, base_url: String) -> Self {
        Self {
            client: utils::http_client(),
            base_url,
            model,
            retry_policy: crate::RetryPolicy::default(),
            auth_provider: Box::new(ApiKeyAuth::new(api_key)),
            request_customizer: Box::new(DefaultRequestCustomizer),
            recorder: None,
            playback: None,
            custom_config: None,
            explicit_cache_enabled: true,
        }
    }

    pub fn with_customization(
        model: String,
        base_url: String,
        auth_provider: Box<dyn AuthProvider>,
        request_customizer: Box<dyn RequestCustomizer>,
    ) -> Self {
        Self {
            client: utils::http_client(),
            base_url,
            model,
            retry_policy: crate::RetryPolicy::default(),
            auth_provider,
            request_customizer,
            recorder: None,
            playback: None,
            custom_config: None,
            explicit_cache_enabled: true,
        }
    }

    /// Add recording capability to the client
    pub fn with_recorder<P: AsRef<std::path::Path>>(mut self, path: P) -> Self {
        self.recorder = Some(APIRecorder::new(path));
        self
    }

    /// Add playback capability to the client
    pub fn with_playback(mut self, playback_state: PlaybackState) -> Self {
        self.playback = Some(playback_state);
        self
    }

    /// Set custom model configuration to be merged into API requests
    pub fn with_custom_config(mut self, custom_config: serde_json::Value) -> Self {
        self.custom_config = Some(custom_config);
        self
    }

    /// Enable or disable explicit cache breakpoints (`prompt_cache_breakpoint`)
    /// independently of model capabilities. Disable this for backends that
    /// reject the field regardless of model (e.g. the ChatGPT/Codex backend).
    pub fn with_explicit_cache_breakpoints(mut self, enabled: bool) -> Self {
        self.explicit_cache_enabled = enabled;
        self
    }

    fn get_url(&self, streaming: bool) -> String {
        self.request_customizer
            .customize_url(&self.base_url, streaming)
    }

    /// The request's full `input`: the system prompt as a leading developer
    /// message, then the converted history. Never the top-level
    /// `instructions` field: newer models (gpt-6.2) render it after the input
    /// and never cache it, while a leading developer message is cached with
    /// every model.
    fn request_input(
        &self,
        system_prompt: String,
        messages: Vec<Message>,
        explicit_cache: bool,
    ) -> Vec<ResponseInputItem> {
        let mut input = self.convert_messages_with_cache(messages, explicit_cache);
        if !system_prompt.is_empty() {
            // The system prompt (plus tools rendered before it) is the largest
            // stable prefix — always mark it, mirroring the Anthropic client.
            let mut system_item = ResponseContentItem::input_text(system_prompt);
            if explicit_cache {
                system_item.try_mark_cache_breakpoint();
            }
            input.insert(
                0,
                ResponseInputItem::Message {
                    role: "developer".to_string(),
                    content: vec![system_item],
                    phase: None,
                },
            );
        }
        input
    }

    /// Convert internal messages to Responses API format, optionally placing
    /// explicit cache breakpoints at stable history positions.
    fn convert_messages_with_cache(
        &self,
        messages: Vec<Message>,
        explicit_cache: bool,
    ) -> Vec<ResponseInputItem> {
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
                    // A plain text message has no tool use, so assistant
                    // text is the final answer.
                    let (role, content_item, phase) = match message.role {
                        MessageRole::User => ("user", ResponseContentItem::input_text(text), None),
                        MessageRole::Assistant => (
                            "assistant",
                            ResponseContentItem::OutputText { text },
                            Some(MessagePhase::FinalAnswer),
                        ),
                    };
                    result.push(ResponseInputItem::Message {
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

    /// The content and usage of a complete (non-streamed) response, or the
    /// provider's refusal when it answered nothing usable.
    fn convert_non_streaming_output(
        &self,
        response: ResponsesResponse,
    ) -> Result<(Vec<ContentBlock>, Usage)> {
        let refusal = output_refusal(&response.output);
        let incomplete_reason = response.incomplete_details.and_then(|d| d.reason);
        let content = self.convert_output(response.output);
        if let Some(refusal) = refusal_error(&content, refusal, incomplete_reason.as_deref()) {
            return Err(refusal.into());
        }
        let usage = response.usage.map_or_else(Usage::zero, |u| u.to_usage());
        Ok((content, usage))
    }

    /// Convert Responses API output to internal format
    fn convert_output(&self, output: Vec<ResponseOutputItem>) -> Vec<ContentBlock> {
        let mut blocks = Vec::new();

        for item in output {
            match item {
                ResponseOutputItem::Message { content, phase, .. } => {
                    for content_item in content {
                        match content_item {
                            ResponseOutputContent::OutputText { text } => {
                                blocks.push(ContentBlock::Text {
                                    text,
                                    phase,
                                    start_time: None,
                                    end_time: None,
                                });
                            }
                            // Reported by `output_refusal` when nothing
                            // else was answered.
                            ResponseOutputContent::Refusal { .. } => {}
                        }
                    }
                }
                ResponseOutputItem::Reasoning {
                    id,
                    summary,
                    content,
                    encrypted_content,
                } => {
                    if let Some(encrypted) = encrypted_content {
                        // Convert summary items to structured format matching API
                        let summary_items: Vec<ReasoningSummaryItem> = summary
                            .into_iter()
                            .map(|s| match s {
                                ReasoningSummary::SummaryText { text } => {
                                    ReasoningSummaryItem::SummaryText { text }
                                }
                            })
                            .collect();

                        blocks.push(ContentBlock::RedactedThinking {
                            id,
                            summary: summary_items,
                            data: encrypted,
                            start_time: None,
                            end_time: None,
                        });
                    } else {
                        // Convert reasoning content to thinking blocks
                        for reasoning_item in content {
                            match reasoning_item {
                                ReasoningContent::ReasoningText { text } => {
                                    let signature = summary
                                        .first()
                                        .map(|s| match s {
                                            ReasoningSummary::SummaryText { text } => text.clone(),
                                        })
                                        .unwrap_or_default();

                                    blocks.push(ContentBlock::Thinking {
                                        thinking: text,
                                        signature,
                                        start_time: None,
                                        end_time: None,
                                    });
                                }
                            }
                        }
                    }
                }
                ResponseOutputItem::FunctionCall {
                    call_id,
                    name,
                    arguments,
                    ..
                } => {
                    let input = serde_json::from_str(&arguments)
                        .unwrap_or(serde_json::Value::String(arguments));

                    blocks.push(ContentBlock::ToolUse {
                        id: call_id,
                        name,
                        input,
                        thought_signature: None,
                        start_time: None,
                        end_time: None,
                    });
                }
            }
        }

        blocks
    }

    async fn send_with_retry(
        &mut self,
        request: &ResponsesRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        // If playback is enabled, skip HTTP and use recorded data
        if self.playback.is_some() {
            return self.playback_request(request, streaming_callback).await;
        }

        let policy = self.retry_policy;
        let mut attempts = 0;
        let output = utils::OutputTracker::default();
        let tracking_callback = streaming_callback.map(|cb| output.track(cb.as_ref()));
        let callback_ref: Option<CallbackRef<'_>> =
            tracking_callback.as_ref().map(|cb| cb as CallbackRef<'_>);

        loop {
            output.reset();
            match self.try_send_request(request, callback_ref).await {
                Ok((response, rate_limits)) => {
                    rate_limits.log_status();
                    return Ok(response);
                }
                Err(e) => {
                    utils::retry_unless_streamed::<ResponsesRateLimitInfo>(
                        e,
                        output.streamed_output(),
                        attempts,
                        &policy,
                        streaming_callback,
                    )
                    .await?;
                    attempts += 1;
                }
            }
        }
    }

    async fn playback_request(
        &mut self,
        _request: &ResponsesRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        let playback = self.playback.as_ref().unwrap();

        // Get the next session from the recording
        let session = playback
            .next_session()
            .ok_or_else(|| anyhow::anyhow!("No more recorded sessions available"))?;

        debug!("Playing back session with {} chunks", session.chunks.len());

        if let Some(callback) = streaming_callback {
            // Create a playback chunk stream
            let mut chunk_stream = PlaybackChunkStream::new(session.chunks.clone(), playback.fast);
            let rate_limits = ResponsesRateLimitInfo::default();

            // Use the same streaming processing logic
            self.process_chunk_stream(&mut chunk_stream, callback, rate_limits)
                .await
                .map(|(response, _)| response)
        } else {
            // Non-streaming playback - parse the recorded response body from chunks
            let body: String = session.chunks.iter().map(|c| c.data.as_str()).collect();

            let responses_response: ResponsesResponse = serde_json::from_str(&body)
                .map_err(|e| anyhow::anyhow!("Failed to parse recorded response body: {e}"))?;

            let (content, usage) = self.convert_non_streaming_output(responses_response)?;

            Ok(LLMResponse {
                content,
                usage,
                rate_limit_info: None,
            })
        }
    }

    async fn try_send_request(
        &mut self,
        request: &ResponsesRequest,
        streaming_callback: Option<CallbackRef<'_>>,
    ) -> Result<(LLMResponse, ResponsesRateLimitInfo)> {
        let mut request_json = serde_json::to_value(request)?;

        // Apply the model's request overlay (reasoning, user config)
        if let Some(ref custom_config) = self.custom_config {
            request_json = crate::config_merge::merge_patch(request_json, custom_config.clone());
        }
        request_encrypted_reasoning(&mut request_json);

        // Allow request customizer to modify the request
        self.request_customizer
            .customize_request(&mut request_json)?;

        // Start recording if recorder is available
        if let Some(recorder) = &self.recorder {
            recorder.start_recording(request_json.clone())?;
        }

        // Get auth headers
        let auth_headers = self.auth_provider.get_auth_headers().await?;

        // Build request
        let mut request_builder = self.client.post(self.get_url(streaming_callback.is_some()));

        // Add auth headers
        for (key, value) in auth_headers {
            request_builder = request_builder.header(key, value);
        }
        request_builder = request_builder.header("Content-Type", "application/json");

        // Add additional headers
        for (key, value) in self.request_customizer.get_additional_headers() {
            request_builder = request_builder.header(key, value);
        }

        if streaming_callback.is_some() {
            request_builder = request_builder.header("Accept", "text/event-stream");
        }

        debug!("Sending request: {request_json}");

        let response = utils::send_request(
            request_builder.json(&request_json),
            streaming_callback.is_some(),
        )
        .await?;

        let response = utils::check_response_error::<ResponsesRateLimitInfo>(response).await?;
        let rate_limits = ResponsesRateLimitInfo::from_response(&response);

        let result = if let Some(callback) = streaming_callback {
            self.handle_streaming_response(response, callback, rate_limits)
                .await
        } else {
            self.handle_non_streaming_response(response, rate_limits)
                .await
        };

        // End recording on completion (success or failure)
        if let Some(recorder) = &self.recorder
            && let Err(e) = recorder.end_recording()
        {
            warn!("Failed to end recording: {e}");
        }

        result
    }

    async fn handle_non_streaming_response(
        &self,
        response: Response,
        rate_limits: ResponsesRateLimitInfo,
    ) -> Result<(LLMResponse, ResponsesRateLimitInfo)> {
        let response_text = response
            .text()
            .await
            .map_err(|e| ApiError::NetworkError(e.to_string()))?;

        // Record the entire response for non-streaming if recorder is available
        if let Some(recorder) = &self.recorder
            && let Err(e) = recorder.record_chunk(&response_text)
        {
            warn!("Failed to record non-streaming response: {e}");
        }

        let responses_response: ResponsesResponse = serde_json::from_str(&response_text)
            .map_err(|e| ApiError::Unknown(format!("Failed to parse response: {e}")))?;

        let (content, usage) = self.convert_non_streaming_output(responses_response)?;

        Ok((
            LLMResponse {
                content,
                usage,
                rate_limit_info: None,
            },
            rate_limits,
        ))
    }

    async fn handle_streaming_response(
        &self,
        response: Response,
        callback: CallbackRef<'_>,
        rate_limits: ResponsesRateLimitInfo,
    ) -> Result<(LLMResponse, ResponsesRateLimitInfo)> {
        let mut chunk_stream = HttpChunkStream::new(response);
        self.process_chunk_stream(&mut chunk_stream, callback, rate_limits)
            .await
    }

    #[inline]
    fn process_decoded_segment(
        &self,
        segment: &str,
        line_buffer: &mut String,
        processor: &mut StreamProcessor,
    ) -> Result<()> {
        for c in segment.chars() {
            if c == '\n' {
                if !line_buffer.is_empty() {
                    // Record the SSE line if recorder is available
                    if let Some(recorder) = &self.recorder
                        && let Err(e) = recorder.record_chunk(line_buffer)
                    {
                        warn!("Failed to record chunk: {e}");
                    }
                    processor.process_line(line_buffer)?;
                }
                line_buffer.clear();
            } else {
                line_buffer.push(c);
            }
        }
        Ok(())
    }

    async fn process_chunk_stream(
        &self,
        chunk_stream: &mut dyn ChunkStream,
        callback: CallbackRef<'_>,
        rate_limits: ResponsesRateLimitInfo,
    ) -> Result<(LLMResponse, ResponsesRateLimitInfo)> {
        let mut content_blocks = Vec::new();
        let mut line_buffer = String::new();
        let mut usage = Usage::zero();
        let mut byte_buffer = Vec::new();

        let mut processor = StreamProcessor::new(self, &mut content_blocks, &mut usage, callback);

        while let Some(chunk) = chunk_stream.next_chunk().await? {
            byte_buffer.extend_from_slice(&chunk);

            // Try to decode as much as possible
            match std::str::from_utf8(&byte_buffer) {
                Ok(chunk_str) => {
                    // Successfully decoded all bytes
                    self.process_decoded_segment(chunk_str, &mut line_buffer, &mut processor)?;
                    byte_buffer.clear();
                }
                Err(e) => {
                    // Check if this is just an incomplete sequence at the end
                    let valid_up_to = e.valid_up_to();
                    if valid_up_to > 0 {
                        // Process the valid part
                        let valid_str = std::str::from_utf8(&byte_buffer[..valid_up_to])?;
                        self.process_decoded_segment(valid_str, &mut line_buffer, &mut processor)?;
                        // Keep the incomplete bytes for the next chunk
                        byte_buffer.drain(..valid_up_to);
                    } else {
                        // This shouldn't happen with properly encoded UTF-8
                        debug!(
                            "UTF-8 decode error: {e}, buffer length: {}",
                            byte_buffer.len()
                        );
                        return Err(anyhow::anyhow!("UTF-8 decode error: {e}"));
                    }
                }
            }
        }

        // Process any remaining data
        if !line_buffer.is_empty() {
            // Record the final SSE line if recorder is available
            if let Some(recorder) = &self.recorder
                && let Err(e) = recorder.record_chunk(&line_buffer)
            {
                warn!("Failed to record final chunk: {e}");
            }
            processor.process_line(&line_buffer)?;
        }

        // If there's leftover bytes in buffer (unterminated line without trailing \n), try to process
        if !byte_buffer.is_empty()
            && let Ok(valid_str) = std::str::from_utf8(&byte_buffer)
        {
            self.process_decoded_segment(valid_str, &mut line_buffer, &mut processor)?;
            byte_buffer.clear();
        }

        // Finalize internal state (reasoning, usage from response, etc.) if needed
        processor.on_response_completed(None)?;

        // A refused or content-filtered response can complete without
        // content; report why instead of an empty answer.
        if let Some(refusal) = processor.refusal() {
            return Err(refusal.into());
        }

        callback(&StreamingChunk::StreamingComplete)?;

        Ok((
            LLMResponse {
                content: content_blocks,
                usage,
                rate_limit_info: None,
            },
            rate_limits,
        ))
    }
}

#[derive(Debug, Clone)]
struct FunctionCallInfo {
    name: String,
    call_id: String,
}

use std::collections::HashMap;
use std::time::SystemTime;

type FunctionCalls = HashMap<String, FunctionCallInfo>; // item_id -> info

type BlockStartTimes = HashMap<String, SystemTime>; // item_id -> start_time

struct StreamProcessor<'a> {
    client: &'a OpenAIResponsesClient,
    content_blocks: &'a mut Vec<ContentBlock>,
    usage: &'a mut Usage,
    active_function_calls: FunctionCalls,
    block_start_times: BlockStartTimes,
    reasoning_state: ReasoningState,
    /// The model's refusal text, when it declined to answer.
    refusal: Option<String>,
    /// Why the response stopped early (`response.incomplete`).
    incomplete_reason: Option<String>,
    callback: CallbackRef<'a>,
}

impl<'a> StreamProcessor<'a> {
    fn new(
        client: &'a OpenAIResponsesClient,
        content_blocks: &'a mut Vec<ContentBlock>,
        usage: &'a mut Usage,
        callback: CallbackRef<'a>,
    ) -> Self {
        Self {
            client,
            content_blocks,
            usage,
            active_function_calls: HashMap::new(),
            block_start_times: HashMap::new(),
            reasoning_state: ReasoningState::default(),
            refusal: None,
            incomplete_reason: None,
            callback,
        }
    }

    /// The refusal to report instead of the streamed content, if any.
    fn refusal(&self) -> Option<ProviderRefusal> {
        refusal_error(
            self.content_blocks,
            self.refusal.clone(),
            self.incomplete_reason.as_deref(),
        )
    }

    fn process_line(&mut self, line: &str) -> Result<()> {
        // Log the raw SSE line so we can inspect the exact framing produced by
        // the server (Azure-fronted deployments sometimes differ from OpenAI:
        // `event:`/`id:`/`retry:` fields, comment lines starting with `:`,
        // `data:` without a space, `[DONE]` sentinels, etc.).
        debug!("SSE line: {line:?}");

        // Per the SSE spec the space after `data:` is optional, so accept both
        // `data: ` and `data:` framings. Also trim a trailing `\r` that some
        // servers include (CRLF line endings).
        let data = line
            .strip_prefix("data:")
            .map(|rest| rest.strip_prefix(' ').unwrap_or(rest))
            .map(|rest| rest.strip_suffix('\r').unwrap_or(rest));

        if let Some(data) = data {
            debug!("received event data: {data}");

            // The `[DONE]` sentinel is used by the Chat Completions API and by
            // some proxies in front of the Responses API. It is not valid JSON
            // (it would fail with "expected value at line 1 column 2"), so skip
            // it explicitly instead of trying to parse it as an event.
            if data.trim() == "[DONE]" {
                debug!("received [DONE] sentinel, ending stream");
                return Ok(());
            }

            // Ignore empty data lines (keep-alive / blank separators).
            if data.trim().is_empty() {
                return Ok(());
            }

            let event: StreamEvent = serde_json::from_str(data).map_err(|e| {
                warn!("Failed to parse SSE event (raw data: {data:?}): {e}");
                anyhow::anyhow!("Failed to parse SSE event: {e} (raw data: {data:?})")
            })?;

            match event.event_type.as_str() {
                "error" => {
                    warn!("Stream error event received: {data}");
                    return Err(stream_error_to_api_error(event.error));
                }
                "response.output_item.added" => {
                    if let Some(item) = event.item {
                        self.on_output_item_added(item)?;
                    }
                }
                "response.output_text.delta" => {
                    if let Some(delta) = event.delta {
                        self.on_output_text_delta(delta)?;
                    }
                }
                "response.reasoning_text.delta" => {
                    if let Some(delta) = event.delta {
                        self.on_reasoning_text_delta(delta)?;
                    }
                }
                "response.reasoning_summary_text.delta" => {
                    if let Some(delta) = event.delta {
                        let id = event.item_id.unwrap_or_else(|| "default".to_string());
                        self.on_reasoning_summary_delta((id, event.summary_index), delta)?;
                    }
                }
                "response.function_call_arguments.delta" => {
                    if let Some(delta) = event.delta {
                        self.on_function_call_arguments_delta(event.item_id.as_deref(), delta)?;
                    }
                }
                "response.output_item.done" => {
                    if let Some(item) = event.item {
                        self.on_output_item_done(item)?;
                    }
                }
                "response.refusal.done" => {
                    if self.refusal.is_none() {
                        self.refusal = event.refusal;
                    }
                }
                "response.failed" => {
                    warn!("Response failed: {data}");
                    return Err(failed_response_error(event.response.as_ref()));
                }
                "response.incomplete" => {
                    self.incomplete_reason = IncompleteDetails::reason_in(event.response.as_ref());
                }
                "response.completed" => {
                    if let Some(reason) = IncompleteDetails::reason_in(event.response.as_ref()) {
                        self.incomplete_reason = Some(reason);
                    }
                    self.on_response_completed(event.response.as_ref())?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn on_output_item_added(&mut self, item_data: serde_json::Value) -> Result<()> {
        let now = SystemTime::now();
        if let Ok(item_type) = serde_json::from_value::<serde_json::Value>(item_data.clone())
            && let Some(item_type_str) = item_type.get("type").and_then(|v| v.as_str())
        {
            let item_id = item_type
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            // Record start time for this item
            self.block_start_times.insert(item_id.clone(), now);

            if item_type_str == "function_call" {
                let call_id = item_type
                    .get("call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let name = item_type
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                self.active_function_calls
                    .insert(item_id, FunctionCallInfo { name, call_id });
            } else if item_type_str == "reasoning" {
                // Track the reasoning item ID for proper round-trip preservation
                self.reasoning_state.reasoning_block_id = Some(item_id);
                (self.callback)(&StreamingChunk::ReasoningStarted)?;
            }
        }
        Ok(())
    }

    fn on_output_text_delta(&mut self, delta: String) -> Result<()> {
        (self.callback)(&StreamingChunk::Text(delta))
    }

    fn on_reasoning_text_delta(&mut self, delta: String) -> Result<()> {
        (self.callback)(&StreamingChunk::Thinking(delta))
    }

    fn on_reasoning_summary_delta(
        &mut self,
        part: (String, Option<u32>),
        delta: String,
    ) -> Result<()> {
        // Check if this is a new item
        if self.reasoning_state.current_part.as_ref() != Some(&part) {
            // If we had a previous item, finalize it
            if self.reasoning_state.current_part.is_some() {
                self.reasoning_state
                    .completed_items
                    .push(ReasoningSummaryItem::SummaryText {
                        text: self.reasoning_state.current_item_content.clone(),
                    });
            }

            // Start tracking the new item and notify downstream consumers
            self.reasoning_state.current_part = Some(part);
            self.reasoning_state.current_item_content.clear();
            (self.callback)(&StreamingChunk::ReasoningSummaryStart)?;
        }

        // Append the delta to the current item content
        self.reasoning_state.current_item_content.push_str(&delta);

        // Emit the reasoning summary chunk with raw content delta
        (self.callback)(&StreamingChunk::ReasoningSummaryDelta(delta))
    }

    fn on_function_call_arguments_delta(
        &mut self,
        item_id: Option<&str>,
        delta: String,
    ) -> Result<()> {
        let (tool_name, tool_id) = if let Some(id) = item_id {
            self.active_function_calls
                .get(id)
                .map(|info| (Some(info.name.clone()), Some(info.call_id.clone())))
                .unwrap_or((None, None))
        } else {
            (None, None)
        };

        (self.callback)(&StreamingChunk::InputJson {
            content: delta,
            tool_name,
            tool_id,
        })
    }

    fn on_output_item_done(&mut self, item_data: serde_json::Value) -> Result<()> {
        let now = SystemTime::now();
        let output_item: ResponseOutputItem = serde_json::from_value(item_data.clone())?;
        if let Some(refusal) = output_refusal(std::slice::from_ref(&output_item)) {
            self.refusal = Some(refusal);
        }

        // Get the item ID for timestamp lookup
        let item_id = item_data
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let start_time = self.block_start_times.get(&item_id).copied();

        let mut converted = self.client.convert_output(vec![output_item]);

        // Set timestamps on the converted blocks
        for block in &mut converted {
            if let Some(start) = start_time {
                block.set_timestamps(start, now);
            }
        }

        // Check if this is a reasoning item to avoid duplicate creation
        for block in &converted {
            if matches!(block, ContentBlock::RedactedThinking { .. }) {
                self.reasoning_state.received_completed_reasoning = true;
            }
        }

        self.content_blocks.extend(converted);
        Ok(())
    }

    fn on_response_completed(&mut self, response: Option<&serde_json::Value>) -> Result<()> {
        // Finalize any remaining reasoning item
        if self.reasoning_state.current_part.is_some() {
            self.reasoning_state
                .completed_items
                .push(ReasoningSummaryItem::SummaryText {
                    text: self.reasoning_state.current_item_content.clone(),
                });

            self.reasoning_state.current_part = None;
            self.reasoning_state.current_item_content.clear();
        }

        // Emit reasoning complete if we had any reasoning items
        if !self.reasoning_state.completed_items.is_empty() {
            (self.callback)(&StreamingChunk::ReasoningComplete)?;
        }

        if let Some(response_data) = response
            && let Ok(usage_data) = serde_json::from_value::<ResponsesUsage>(
                response_data
                    .get("usage")
                    .unwrap_or(&serde_json::Value::Null)
                    .clone(),
            )
        {
            *self.usage = usage_data.to_usage();
        }

        // Create a RedactedThinking block from collected reasoning items if any
        // Only do this if we didn't receive a completed reasoning item from the API
        if !self.reasoning_state.completed_items.is_empty()
            && !self.reasoning_state.received_completed_reasoning
        {
            self.content_blocks.push(ContentBlock::RedactedThinking {
                id: self
                    .reasoning_state
                    .reasoning_block_id
                    .clone()
                    .unwrap_or_else(|| "reasoning_stream".to_string()),
                summary: self.reasoning_state.completed_items.clone(),
                data: "".to_string(), // No encrypted data for streaming
                start_time: None,
                end_time: None,
            });
        }

        Ok(())
    }
}

#[async_trait]
impl LLMProvider for OpenAIResponsesClient {
    fn set_retry_policy(&mut self, policy: crate::RetryPolicy) {
        self.retry_policy = policy;
    }

    async fn send_message(
        &mut self,
        request: LLMRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        // Get model capabilities; explicit cache breakpoints are only sent to
        // models that support them (older models reject the field) and only
        // when the client allows them (some backends reject the field for
        // every model).
        let explicit_cache = model_supports_explicit_cache(&self.model.to_lowercase())
            && self.explicit_cache_enabled;

        let input = self.request_input(request.system_prompt, request.messages, explicit_cache);

        let tools = request
            .tools
            .filter(|tools| !tools.is_empty())
            .map(|tools| tools.into_iter().map(function_tool).collect());

        // Configure for stateless mode with encrypted reasoning
        let store = false;

        let responses_request = ResponsesRequest {
            model: self.model.clone(),
            input,
            // The API rejects a tool choice for a request without tools.
            tool_choice: tools.as_ref().map(|_| "auto".to_string()),
            tools,
            parallel_tool_calls: false,
            store,
            stream: streaming_callback.is_some(),
            prompt_cache_key: Some(crate::prompt_caching::prompt_cache_key(&request.session_id)),
        };

        let request_start = std::time::SystemTime::now();
        let mut response = self
            .send_with_retry(&responses_request, streaming_callback)
            .await?;
        let response_end = std::time::SystemTime::now();

        // For non-streaming responses, distribute timestamps across blocks
        if streaming_callback.is_none() {
            response.set_distributed_timestamps(request_start, response_end);
        }

        Ok(response)
    }
}

/// Message content collected for one `message` input item. Assistant text
/// carries its phase label at item level, so a run of text is cut into a new
/// item wherever the label changes.
struct PendingMessage {
    role: &'static str,
    content: Vec<ResponseContentItem>,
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

    fn push(
        &mut self,
        item: ResponseContentItem,
        phase: Option<MessagePhase>,
        items: &mut Vec<ResponseInputItem>,
    ) {
        if !self.content.is_empty() && self.phase != phase {
            self.flush(items);
        }
        self.phase = phase;
        self.content.push(item);
    }

    fn flush(&mut self, items: &mut Vec<ResponseInputItem>) {
        if self.content.is_empty() {
            return;
        }
        items.push(ResponseInputItem::Message {
            role: self.role.to_string(),
            content: std::mem::take(&mut self.content),
            phase: self.phase.take(),
        });
    }
}

/// Convert one structured message into input items: text and images gather
/// into `message` items, reasoning, tool calls and tool results become items
/// of their own.
fn convert_structured_message(
    role: &MessageRole,
    blocks: &[ContentBlock],
    result: &mut Vec<ResponseInputItem>,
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
                        ResponseContentItem::OutputText { text: text.clone() },
                        phase.or(fallback_phase),
                        result,
                    );
                } else {
                    pending.push(ResponseContentItem::input_text(text.clone()), None, result);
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
                    pending.push(ResponseContentItem::input_image(image_url), None, result);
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
                result.push(ResponseInputItem::FunctionCallOutput {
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
                result.push(ResponseInputItem::Reasoning {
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
                result.push(ResponseInputItem::FunctionCall {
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
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        let messages = vec![Message::new_user("Hello")];

        let converted = client.convert_messages_with_cache(messages, false);
        assert_eq!(converted.len(), 1);

        match &converted[0] {
            ResponseInputItem::Message { role, content, .. } => {
                assert_eq!(role, "user");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ResponseContentItem::InputText { text, .. } => {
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
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        // Test that assistant messages with simple text use OutputText, not InputText
        let messages = vec![Message::new_assistant("Hello from assistant")];

        let converted = client.convert_messages_with_cache(messages, false);
        assert_eq!(converted.len(), 1);

        match &converted[0] {
            ResponseInputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ResponseContentItem::OutputText { text, .. } => {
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
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        let messages = vec![Message::new_user_content(vec![
            ContentBlock::new_tool_result("test_id", "Tool output"),
        ])];

        let converted = client.convert_messages_with_cache(messages, false);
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
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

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

        let converted = client.convert_messages_with_cache(messages, false);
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
    fn test_convert_output_with_reasoning() {
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        let output = vec![
            ResponseOutputItem::Reasoning {
                id: "reasoning_1".to_string(),
                summary: vec![ReasoningSummary::SummaryText {
                    text: "Summary".to_string(),
                }],
                content: vec![ReasoningContent::ReasoningText {
                    text: "Thinking...".to_string(),
                }],
                encrypted_content: None,
            },
            ResponseOutputItem::Message {
                phase: None,
                id: Some("msg_1".to_string()),
                role: "assistant".to_string(),
                content: vec![ResponseOutputContent::OutputText {
                    text: "Hello!".to_string(),
                }],
            },
        ];

        let converted = client.convert_output(output);
        assert_eq!(converted.len(), 2);

        match &converted[0] {
            ContentBlock::Thinking {
                thinking,
                signature,
                ..
            } => {
                assert_eq!(thinking, "Thinking...");
                assert_eq!(signature, "Summary");
            }
            _ => panic!("Expected Thinking block"),
        }

        match &converted[1] {
            ContentBlock::Text { text, .. } => {
                assert_eq!(text, "Hello!");
            }
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_convert_encrypted_reasoning() {
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        let output = vec![ResponseOutputItem::Reasoning {
            id: "rs_12345".to_string(),
            summary: vec![ReasoningSummary::SummaryText {
                text: "Test summary".to_string(),
            }],
            content: vec![],
            encrypted_content: Some("encrypted_data".to_string()),
        }];

        let converted = client.convert_output(output);
        assert_eq!(converted.len(), 1);

        match &converted[0] {
            ContentBlock::RedactedThinking {
                id, summary, data, ..
            } => {
                assert_eq!(id, "rs_12345");
                assert_eq!(summary.len(), 1);
                match &summary[0] {
                    ReasoningSummaryItem::SummaryText { text } => {
                        assert_eq!(text, "Test summary");
                    }
                }
                assert_eq!(data, "encrypted_data");
            }
            _ => panic!("Expected RedactedThinking block"),
        }
    }

    #[test]
    fn test_reasoning_round_trip_preservation() {
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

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

        let converted = client.convert_messages_with_cache(conversation, false);
        assert_eq!(converted.len(), 4);

        // First: User question
        match &converted[0] {
            ResponseInputItem::Message { role, content, .. } => {
                assert_eq!(role, "user");
                assert_eq!(content.len(), 1);
            }
            _ => panic!("Expected user message"),
        }

        // Second: Encrypted reasoning preserved (maintains original order)
        match &converted[1] {
            ResponseInputItem::Reasoning {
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
            ResponseInputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ResponseContentItem::OutputText { text, .. } => {
                        assert_eq!(text, "2+2 equals 4.");
                    }
                    _ => panic!("Expected OutputText"),
                }
            }
            _ => panic!("Expected assistant message"),
        }

        // Fourth: Follow-up user question
        match &converted[3] {
            ResponseInputItem::Message { role, content, .. } => {
                assert_eq!(role, "user");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ResponseContentItem::InputText { text, .. } => {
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
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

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

        let converted = client.convert_messages_with_cache(messages, false);
        assert_eq!(converted.len(), 5);

        // First: First text
        match &converted[0] {
            ResponseInputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ResponseContentItem::OutputText { text, .. } => {
                        assert_eq!(text, "First text");
                    }
                    _ => panic!("Expected OutputText"),
                }
            }
            _ => panic!("Expected Message"),
        }

        // Second: Tool use
        match &converted[1] {
            ResponseInputItem::FunctionCall { call_id, name, .. } => {
                assert_eq!(call_id, "tool_123");
                assert_eq!(name, "test_tool");
            }
            _ => panic!("Expected FunctionCall"),
        }

        // Third: Second text
        match &converted[2] {
            ResponseInputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ResponseContentItem::OutputText { text, .. } => {
                        assert_eq!(text, "Second text");
                    }
                    _ => panic!("Expected OutputText"),
                }
            }
            _ => panic!("Expected Message"),
        }

        // Fourth: Reasoning
        match &converted[3] {
            ResponseInputItem::Reasoning { id, .. } => {
                assert_eq!(id, "rs_456");
            }
            _ => panic!("Expected Reasoning"),
        }

        // Fifth: Third text
        match &converted[4] {
            ResponseInputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ResponseContentItem::OutputText { text, .. } => {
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
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        let messages = vec![Message::new_assistant_content(vec![
            ContentBlock::new_redacted_thinking(
                "rs_67890",
                vec!["Previous reasoning"],
                "encrypted_reasoning_data",
            ),
            ContentBlock::new_text("Based on my reasoning, here's the answer."),
        ])];

        let converted = client.convert_messages_with_cache(messages, false);
        assert_eq!(converted.len(), 2);

        // First should be the encrypted reasoning (maintains original order)
        match &converted[0] {
            ResponseInputItem::Reasoning {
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
            ResponseInputItem::Message { role, content, .. } => {
                assert_eq!(role, "assistant");
                assert_eq!(content.len(), 1);
                match &content[0] {
                    ResponseContentItem::OutputText { text, .. } => {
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
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-6.2-sol".to_string(),
            "https://api.openai.com/v1".to_string(),
        );
        let messages = vec![Message::new_user("Hello")];

        let input = client.request_input("You are helpful.".to_string(), messages.clone(), true);
        let json = serde_json::to_value(&input).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 2);
        assert_eq!(json[0]["role"], "developer");
        assert_eq!(json[0]["content"][0]["text"], "You are helpful.");
        assert_eq!(
            json[0]["content"][0]["prompt_cache_breakpoint"]["mode"],
            "explicit"
        );
        assert_eq!(json[1]["role"], "user");

        let input = client.request_input("You are helpful.".to_string(), messages.clone(), false);
        let json = serde_json::to_value(&input).unwrap();
        assert!(
            json[0]["content"][0]
                .get("prompt_cache_breakpoint")
                .is_none()
        );

        let input = client.request_input(String::new(), messages, false);
        let json = serde_json::to_value(&input).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 1);
        assert_eq!(json[0]["role"], "user");
    }

    #[test]
    fn test_stream_error_too_many_requests_maps_to_rate_limit() {
        // Reproduces the error event observed from the OpenAI Responses API:
        // {"type":"error","error":{"type":"too_many_requests","code":"too_many_requests",...}}
        let payload = StreamErrorPayload {
            error_type: Some("too_many_requests".to_string()),
            code: Some("too_many_requests".to_string()),
            message: Some("Too Many Requests".to_string()),
        };

        let err = stream_error_to_api_error(Some(payload));
        let ctx = err
            .downcast_ref::<ApiErrorContext<ResponsesRateLimitInfo>>()
            .expect("error should be wrapped in ApiErrorContext<ResponsesRateLimitInfo>");

        match &ctx.error {
            ApiError::RateLimit(msg) => {
                assert!(msg.contains("Too Many Requests"));
                assert!(msg.contains("too_many_requests"));
            }
            other => panic!("Expected ApiError::RateLimit, got {other:?}"),
        }
        assert!(ctx.rate_limits.is_some());
    }

    #[test]
    fn test_stream_error_rate_limit_exceeded_maps_to_rate_limit() {
        let payload = StreamErrorPayload {
            error_type: Some("rate_limit_exceeded".to_string()),
            code: None,
            message: Some("rate limited".to_string()),
        };

        let err = stream_error_to_api_error(Some(payload));
        let ctx = err
            .downcast_ref::<ApiErrorContext<ResponsesRateLimitInfo>>()
            .unwrap();
        assert!(matches!(ctx.error, ApiError::RateLimit(_)));
    }

    #[test]
    fn test_stream_error_with_an_unknown_code_is_not_retried() {
        let payload = StreamErrorPayload {
            error_type: Some("some_other_error".to_string()),
            code: Some("oops".to_string()),
            message: Some("something went wrong".to_string()),
        };

        let err = stream_error_to_api_error(Some(payload));
        let ctx = err
            .downcast_ref::<ApiErrorContext<ResponsesRateLimitInfo>>()
            .unwrap();
        // Like an unknown code in `response.failed`: it fails the same way
        // again, so the client does not retry it.
        match &ctx.error {
            ApiError::InvalidRequest(msg) => {
                assert!(msg.contains("some_other_error"));
                assert!(msg.contains("oops"));
                assert!(msg.contains("something went wrong"));
            }
            other => panic!("Expected ApiError::InvalidRequest, got {other:?}"),
        }
    }

    #[test]
    fn test_stream_error_uses_short_base_retry_delay() {
        // Stream-level errors don't carry a retry-after header. We seed the
        // rate-limit info with a short base delay (5s) so the first retry
        // happens quickly, instead of the 60s default that applies to HTTP 429
        // responses without a retry-after header. Exponential backoff then
        // takes over for subsequent retries.
        let payload = StreamErrorPayload {
            error_type: Some("too_many_requests".to_string()),
            code: Some("too_many_requests".to_string()),
            message: Some("Too Many Requests".to_string()),
        };

        let err = stream_error_to_api_error(Some(payload));
        let ctx = err
            .downcast_ref::<ApiErrorContext<ResponsesRateLimitInfo>>()
            .unwrap();
        let rate_limits = ctx.rate_limits.as_ref().unwrap();
        assert_eq!(rate_limits.get_retry_delay(), Duration::from_secs(5));
    }

    #[test]
    fn test_http_rate_limit_info_default_unchanged() {
        // Sanity check: the HTTP 429 path still uses the 60s default when no
        // retry-after header is present. Stream-level errors must not affect
        // this behaviour.
        let info = ResponsesRateLimitInfo::default();
        assert_eq!(info.get_retry_delay(), Duration::from_secs(60));
    }

    // -------------------------------------------------------------------------
    // phase field tests
    // -------------------------------------------------------------------------

    fn phase_client() -> OpenAIResponsesClient {
        OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        )
    }

    fn message_phase(item: &ResponseInputItem) -> Option<MessagePhase> {
        match item {
            ResponseInputItem::Message { phase, .. } => *phase,
            other => panic!("expected a message item, got {other:?}"),
        }
    }

    /// A pure-text assistant message (no tool use) is a final answer.
    #[test]
    fn test_unlabeled_text_only_message_is_final_answer() {
        let messages = vec![Message::new_assistant("Hello from assistant")];
        let converted = phase_client().convert_messages_with_cache(messages, false);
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
        let converted = phase_client().convert_messages_with_cache(messages, false);
        // Message("First thought."), FunctionCall, Message("Second thought.")
        assert_eq!(converted.len(), 3);
        assert_eq!(message_phase(&converted[0]), Some(MessagePhase::Commentary));
        assert!(matches!(
            &converted[1],
            ResponseInputItem::FunctionCall { .. }
        ));
        assert_eq!(message_phase(&converted[2]), Some(MessagePhase::Commentary));
    }

    /// User messages never carry a phase.
    #[test]
    fn test_phase_not_set_on_user_messages() {
        let messages = vec![Message::new_user("Hello")];
        let converted = phase_client().convert_messages_with_cache(messages, false);
        assert_eq!(converted.len(), 1);
        assert_eq!(message_phase(&converted[0]), None);
        match &converted[0] {
            ResponseInputItem::Message { content, .. } => {
                assert!(matches!(content[0], ResponseContentItem::InputText { .. }));
            }
            _ => panic!("Expected Message"),
        }
    }

    /// The label the model attached to a message wins over the structural
    /// fallback: a commentary message without a tool call stays commentary
    /// when resent.
    #[test]
    fn test_server_phase_round_trips_through_content_blocks() {
        let client = phase_client();
        let output = vec![ResponseOutputItem::Message {
            id: Some("msg_1".to_string()),
            role: "assistant".to_string(),
            content: vec![ResponseOutputContent::OutputText {
                text: "Ich schaue kurz nach.".to_string(),
            }],
            phase: Some(MessagePhase::Commentary),
        }];
        let blocks = client.convert_output(output);
        assert_eq!(blocks[0].phase(), Some(MessagePhase::Commentary));

        let converted =
            client.convert_messages_with_cache(vec![Message::new_assistant_content(blocks)], false);
        assert_eq!(converted.len(), 1);
        assert_eq!(message_phase(&converted[0]), Some(MessagePhase::Commentary));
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
        let converted = phase_client().convert_messages_with_cache(messages, false);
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
        let item = ResponseInputItem::Message {
            role: "assistant".to_string(),
            content: vec![ResponseContentItem::OutputText {
                text: "done".to_string(),
            }],
            phase: Some(MessagePhase::Commentary),
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["type"], "message");
        assert_eq!(json["phase"], "commentary");
        assert_eq!(json["content"][0]["type"], "output_text");
        assert!(json["content"][0].get("phase").is_none());

        let user = ResponseInputItem::Message {
            role: "user".to_string(),
            content: vec![ResponseContentItem::input_text("hello".to_string())],
            phase: None,
        };
        let json = serde_json::to_value(&user).unwrap();
        assert!(json.get("phase").is_none());
    }

    /// Stream the given SSE `data:` payloads through the Responses parser.
    async fn stream_events(events: &[serde_json::Value]) -> Result<LLMResponse> {
        let chunks = events
            .iter()
            .map(|event| crate::recording::RecordedChunk {
                data: format!("data: {event}"),
                timestamp_ms: 0,
            })
            .collect();
        let mut stream = PlaybackChunkStream::new(chunks, true);
        let callback: StreamingCallback = Box::new(|_| Ok(()));
        phase_client()
            .process_chunk_stream(&mut stream, &callback, ResponsesRateLimitInfo::default())
            .await
            .map(|(response, _)| response)
    }

    #[tokio::test]
    async fn test_streamed_refusal_is_reported_as_a_refusal() {
        let error = stream_events(&[
            serde_json::json!({"type": "response.output_item.added",
                "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
            serde_json::json!({"type": "response.refusal.done", "item_id": "msg_1",
                "refusal": "I can't help with that."}),
            serde_json::json!({"type": "response.output_item.done",
                "item": {"type": "message", "id": "msg_1", "role": "assistant",
                    "content": [{"type": "refusal", "refusal": "I can't help with that."}]}}),
            serde_json::json!({"type": "response.completed",
                "response": {"id": "resp_1", "status": "completed", "output": []}}),
        ])
        .await
        .expect_err("a refusal is an error");
        assert!(error.is::<ProviderRefusal>(), "{error:#}");
        assert_eq!(
            error.to_string(),
            "The provider refused this request: I can't help with that."
        );
    }

    #[tokio::test]
    async fn test_streamed_content_filter_is_reported_as_a_refusal() {
        let error = stream_events(&[serde_json::json!({"type": "response.incomplete",
            "response": {"id": "resp_1", "status": "incomplete",
                "incomplete_details": {"reason": "content_filter"}}})])
        .await
        .expect_err("a filtered response is an error");
        assert!(error.is::<ProviderRefusal>(), "{error:#}");
    }

    fn failed_event(code: &str, message: &str) -> serde_json::Value {
        serde_json::json!({"type": "response.failed",
            "response": {"id": "resp_1", "status": "failed", "output": [],
                "error": {"code": code, "message": message}}})
    }

    fn failed_stream_api_error(error: &anyhow::Error) -> &ApiError {
        &error
            .downcast_ref::<ApiErrorContext<ResponsesRateLimitInfo>>()
            .unwrap_or_else(|| panic!("expected a typed API error, got {error:#}"))
            .error
    }

    #[tokio::test]
    async fn test_failed_response_over_context_length_is_a_prompt_too_long_error() {
        let error = stream_events(&[failed_event(
            "context_length_exceeded",
            "Your input exceeds the context window of this model.",
        )])
        .await
        .expect_err("a failed response is an error");
        // Not retried by the client; the agent loop compacts on this text.
        assert!(
            matches!(failed_stream_api_error(&error), ApiError::InvalidRequest(_)),
            "{error:#}"
        );
        let message = error.to_string();
        assert!(message.contains("context_length_exceeded"), "{message}");
        assert!(message.contains("exceeds the context window"), "{message}");
    }

    #[tokio::test]
    async fn test_failed_response_names_the_cause() {
        let error = stream_events(&[failed_event(
            "insufficient_quota",
            "You exceeded your quota.",
        )])
        .await
        .expect_err("a failed response is an error");
        assert!(
            matches!(failed_stream_api_error(&error), ApiError::InvalidRequest(_)),
            "{error:#}"
        );
        let message = error.to_string();
        assert!(message.contains("insufficient_quota"), "{message}");
        assert!(message.contains("You exceeded your quota."), "{message}");
    }

    #[tokio::test]
    async fn test_failed_response_for_transient_causes_is_retryable() {
        let error = stream_events(&[failed_event("rate_limit_exceeded", "Slow down.")])
            .await
            .expect_err("a failed response is an error");
        assert!(
            matches!(failed_stream_api_error(&error), ApiError::RateLimit(_)),
            "{error:#}"
        );

        let error = stream_events(&[failed_event("server_error", "boom")])
            .await
            .expect_err("a failed response is an error");
        assert!(
            matches!(failed_stream_api_error(&error), ApiError::ServiceError(_)),
            "{error:#}"
        );
    }

    fn error_event(error_type: &str, code: &str, message: &str) -> serde_json::Value {
        serde_json::json!({"type": "error",
            "error": {"type": error_type, "code": code, "message": message}})
    }

    /// Which `type` / `code` pairs are retried. Sources for the transient
    /// names are listed at `response_error`.
    #[test]
    fn test_response_error_table() {
        use std::mem::discriminant;
        let service = ApiError::ServiceError(String::new());
        let overloaded = ApiError::Overloaded(String::new());
        let rate_limit = ApiError::RateLimit(String::new());
        let permanent = ApiError::InvalidRequest(String::new());
        for (error_type, code, expected) in [
            // Nothing named: an unknown failure on the server's side.
            ("", "", &service),
            ("server_error", "", &service),
            ("", "server_error", &service),
            ("api_error", "", &service),
            ("timeout_error", "", &service),
            ("overloaded_error", "", &overloaded),
            (
                "service_unavailable_error",
                "server_is_overloaded",
                &overloaded,
            ),
            ("service_unavailable_error", "", &overloaded),
            ("too_many_requests", "too_many_requests", &rate_limit),
            ("rate_limit_exceeded", "", &rate_limit),
            ("rate_limit_error", "slow_down", &rate_limit),
            ("", "rate_limit_exceeded", &rate_limit),
            // A named code decides over the type: a spent budget comes as a
            // rate limit type but does not pass by waiting.
            ("rate_limit_error", "credit_balance_exhausted", &permanent),
            (
                "invalid_request_error",
                "context_length_exceeded",
                &permanent,
            ),
            ("", "insufficient_quota", &permanent),
            ("server_error", "some_new_code", &permanent),
            ("invalid_request_error", "", &permanent),
        ] {
            let error = response_error(error_type, code, "x");
            assert_eq!(
                discriminant(&error),
                discriminant(expected),
                "({error_type:?}, {code:?}) -> {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_errors_naming_no_cause_are_retried() {
        let error = stream_events(&[serde_json::json!({"type": "error"})])
            .await
            .unwrap_err();
        assert!(
            matches!(failed_stream_api_error(&error), ApiError::ServiceError(_)),
            "{error:#}"
        );
        let error = stream_events(&[serde_json::json!({"type": "response.failed",
            "response": {"id": "resp_1", "status": "failed", "output": []}})])
        .await
        .unwrap_err();
        assert!(
            matches!(failed_stream_api_error(&error), ApiError::ServiceError(_)),
            "{error:#}"
        );
    }

    /// An `error` event names its cause like a `response.failed` event, and
    /// the same code is classified the same way in both.
    #[tokio::test]
    async fn test_error_events_are_classified_like_failed_responses() {
        for (code, transient) in [
            ("context_length_exceeded", false),
            ("insufficient_quota", false),
            ("invalid_prompt", false),
            ("rate_limit_exceeded", true),
            ("server_error", true),
        ] {
            let failed = stream_events(&[failed_event(code, "x")]).await.unwrap_err();
            let in_stream = stream_events(&[error_event("invalid_request_error", code, "x")])
                .await
                .unwrap_err();
            assert_eq!(
                std::mem::discriminant(failed_stream_api_error(&failed)),
                std::mem::discriminant(failed_stream_api_error(&in_stream)),
                "{code}: {failed:#} vs. {in_stream:#}"
            );
            let given_up = crate::utils::handle_retryable_error::<ResponsesRateLimitInfo>(
                in_stream,
                0,
                &crate::RetryPolicy {
                    max_retries: 0,
                    max_delay_secs: 0,
                },
                None,
            )
            .await
            .unwrap_err();
            assert_eq!(
                given_up.is::<crate::retry::RetriesExhausted>(),
                transient,
                "{code}: {given_up:#}"
            );
            assert!(format!("{given_up:#}").contains(code), "{given_up:#}");
        }
    }

    #[tokio::test]
    async fn test_streamed_text_answer_is_unchanged() {
        let response = stream_events(&[
            serde_json::json!({"type": "response.output_item.done",
                "item": {"type": "message", "id": "msg_1", "role": "assistant",
                    "content": [{"type": "output_text", "text": "Hello"}]}}),
            serde_json::json!({"type": "response.completed",
                "response": {"id": "resp_1", "status": "completed", "output": []}}),
        ])
        .await
        .expect("a normal answer");
        assert!(
            matches!(&response.content[..], [ContentBlock::Text { text, .. }] if text == "Hello")
        );
    }

    #[test]
    fn test_non_streaming_refusals_are_reported() {
        let parse = |body: serde_json::Value| -> ResponsesResponse {
            serde_json::from_value(body).unwrap()
        };
        let refused = parse(serde_json::json!({"id": "resp_1", "output": [
            {"type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "refusal", "refusal": "No."}]}
        ]}));
        let error = phase_client()
            .convert_non_streaming_output(refused)
            .expect_err("a refusal is an error");
        assert_eq!(error.to_string(), "The provider refused this request: No.");

        let filtered = parse(serde_json::json!({"id": "resp_2", "status": "incomplete",
            "incomplete_details": {"reason": "content_filter"}, "output": []}));
        let error = phase_client()
            .convert_non_streaming_output(filtered)
            .expect_err("a filtered response is an error");
        assert!(error.is::<ProviderRefusal>());

        // Running out of output tokens is not a refusal.
        let truncated = parse(serde_json::json!({"id": "resp_3", "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"}, "output": []}));
        assert!(
            phase_client()
                .convert_non_streaming_output(truncated)
                .is_ok()
        );
    }

    #[test]
    fn test_process_line_ignores_done_sentinel() {
        // Azure-fronted Responses API deployments emit a trailing `data: [DONE]`
        // line (the Chat Completions convention) that the native OpenAI
        // Responses API does not. `[DONE]` is not valid JSON and previously
        // aborted an already-complete turn with "expected value at line 1
        // column 2". It must be skipped without error.
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );
        let mut content_blocks = Vec::new();
        let mut usage = Usage::zero();
        let callback: StreamingCallback = Box::new(|_chunk| Ok(()));

        let mut processor =
            StreamProcessor::new(&client, &mut content_blocks, &mut usage, &callback);

        // With trailing space (matches SSE framing observed in the logs).
        processor
            .process_line("data: [DONE]")
            .expect("[DONE] sentinel must be ignored");
        // Without a space after the colon (SSE spec allows the space to be omitted).
        processor
            .process_line("data:[DONE]")
            .expect("[DONE] sentinel must be ignored even without a space");
    }

    #[test]
    fn test_process_line_accepts_data_without_space() {
        // Per the SSE spec the space after `data:` is optional. Ensure events
        // framed as `data:{...}` (no space) are parsed just like `data: {...}`.
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );
        let mut content_blocks = Vec::new();
        let mut usage = Usage::zero();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen_cb = seen.clone();
        let callback: StreamingCallback = Box::new(move |chunk| {
            if let StreamingChunk::Text(text) = chunk {
                seen_cb.lock().unwrap().push_str(text);
            }
            Ok(())
        });

        {
            let mut processor =
                StreamProcessor::new(&client, &mut content_blocks, &mut usage, &callback);
            processor
                .process_line(r#"data:{"type":"response.output_text.delta","delta":"hi"}"#)
                .expect("event without a space after data: must parse");
        }

        assert_eq!(seen.lock().unwrap().as_str(), "hi");
    }

    #[test]
    fn test_summary_parts_of_one_reasoning_item_start_separate_items() {
        // One reasoning item can stream several summary parts. They share the
        // item_id and differ only in summary_index; each must start a new
        // summary item, otherwise the parts run together in the UI.
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );
        let mut content_blocks = Vec::new();
        let mut usage = Usage::zero();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        let callback: StreamingCallback = Box::new(move |chunk| {
            match chunk {
                StreamingChunk::ReasoningSummaryStart => {
                    seen_cb.lock().unwrap().push("<start>".to_string())
                }
                StreamingChunk::ReasoningSummaryDelta(delta) => {
                    seen_cb.lock().unwrap().push(delta.clone())
                }
                _ => {}
            }
            Ok(())
        });

        {
            let mut processor =
                StreamProcessor::new(&client, &mut content_blocks, &mut usage, &callback);
            for line in [
                r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":"**A**"}"#,
                r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":" one"}"#,
                r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":1,"delta":"**B**"}"#,
                r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"rs_2","summary_index":0,"delta":"**C**"}"#,
            ] {
                processor.process_line(line).unwrap();
            }
        }

        assert_eq!(
            *seen.lock().unwrap(),
            [
                "<start>", "**A**", " one", "<start>", "**B**", "<start>", "**C**"
            ]
        );
    }

    #[test]
    fn test_reasoning_item_added_signals_reasoning_started() {
        // The reasoning item arrives long before any summary text (often
        // there is none); announcing it lets the UI tell a thinking model
        // from a request that hangs.
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );
        let mut content_blocks = Vec::new();
        let mut usage = Usage::zero();
        let started = std::sync::Arc::new(std::sync::Mutex::new(0));
        let started_cb = started.clone();
        let callback: StreamingCallback = Box::new(move |chunk| {
            if matches!(chunk, StreamingChunk::ReasoningStarted) {
                *started_cb.lock().unwrap() += 1;
            }
            Ok(())
        });

        {
            let mut processor =
                StreamProcessor::new(&client, &mut content_blocks, &mut usage, &callback);
            processor
                .process_line(r#"data: {"type":"response.output_item.added","item":{"type":"reasoning","id":"rs_1","summary":[]}}"#)
                .unwrap();
            processor
                .process_line(r#"data: {"type":"response.output_item.added","item":{"type":"message","id":"msg_1"}}"#)
                .unwrap();
        }

        assert_eq!(*started.lock().unwrap(), 1);
    }

    #[test]
    fn test_process_line_error_event_returns_rate_limit_error() {
        // End-to-end: feed the SSE error event line through process_line and
        // verify it produces the right typed error so handle_retryable_error
        // will retry it.
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );
        let mut content_blocks = Vec::new();
        let mut usage = Usage::zero();
        let callback: StreamingCallback = Box::new(|_chunk| Ok(()));

        let mut processor =
            StreamProcessor::new(&client, &mut content_blocks, &mut usage, &callback);

        let line = r#"data: {"type":"error","error":{"type":"too_many_requests","code":"too_many_requests","headers":{"x-ms-fe-error":"true"},"message":"Too Many Requests","param":null},"sequence_number":2}"#;

        let result = processor.process_line(line);
        let err = result.expect_err("error event must produce an Err");
        let ctx = err
            .downcast_ref::<ApiErrorContext<ResponsesRateLimitInfo>>()
            .expect("error should be retryable");
        assert!(matches!(ctx.error, ApiError::RateLimit(_)));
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

    fn content_items_with_breakpoint(items: &[ResponseInputItem]) -> Vec<usize> {
        items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| match item {
                ResponseInputItem::Message { content, .. } => content
                    .iter()
                    .any(|c| {
                        matches!(
                            c,
                            ResponseContentItem::InputText {
                                prompt_cache_breakpoint: Some(_),
                                ..
                            } | ResponseContentItem::InputImage {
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
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5.6".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        // 10 user messages → markers at message indices 4 and 9 (1:1 items)
        let messages: Vec<Message> = (0..10)
            .map(|i| Message::new_user(format!("Message {i}")))
            .collect();
        let items = client.convert_messages_with_cache(messages, true);
        assert_eq!(content_items_with_breakpoint(&items), vec![4, 9]);

        // Without explicit caching no markers are placed
        let messages: Vec<Message> = (0..10)
            .map(|i| Message::new_user(format!("Message {i}")))
            .collect();
        let items = client.convert_messages_with_cache(messages, false);
        assert!(content_items_with_breakpoint(&items).is_empty());
    }

    #[test]
    fn test_explicit_cache_breakpoint_shifts_to_eligible_block() {
        let client = OpenAIResponsesClient::new(
            "test_key".to_string(),
            "gpt-5.6".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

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

        let items = client.convert_messages_with_cache(messages, true);
        assert_eq!(content_items_with_breakpoint(&items), vec![3]);
    }

    #[test]
    fn test_prompt_cache_breakpoint_serialization() {
        let mut item = ResponseContentItem::input_text("hello".to_string());
        let json = serde_json::to_value(&item).unwrap();
        assert!(json.get("prompt_cache_breakpoint").is_none());

        assert!(item.try_mark_cache_breakpoint());
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["prompt_cache_breakpoint"]["mode"], "explicit");
    }

    #[test]
    fn test_usage_normalization_subtracts_cached_tokens() {
        let usage: ResponsesUsage = serde_json::from_value(serde_json::json!({
            "input_tokens": 1000,
            "output_tokens": 50,
            "total_tokens": 1050,
            "input_tokens_details": {
                "cached_tokens": 700,
                "cache_write_tokens": 200
            }
        }))
        .unwrap();

        let converted = usage.to_usage();
        assert_eq!(converted.input_tokens, 100);
        assert_eq!(converted.cache_read_input_tokens, 700);
        assert_eq!(converted.cache_creation_input_tokens, 200);
        assert_eq!(converted.output_tokens, 50);
    }
}
