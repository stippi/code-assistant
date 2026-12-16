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
    responses::input::{
        InputItem, function_tool, model_supports_explicit_cache, request_encrypted_reasoning,
        request_input,
    },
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
    /// The streamed reasoning was closed (announced and kept).
    finished: bool,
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
    input: Vec<InputItem>,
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
                    let summary: Vec<ReasoningSummaryItem> = summary
                        .into_iter()
                        .map(|s| match s {
                            ReasoningSummary::SummaryText { text } => {
                                ReasoningSummaryItem::SummaryText { text }
                            }
                        })
                        .collect();
                    let encrypted = encrypted_content.filter(|e| !e.is_empty());
                    // The summary travels with the encrypted content; without
                    // it, it is kept on its own (the next request leaves such
                    // reasoning out).
                    if encrypted.is_some() || !summary.is_empty() {
                        blocks.push(ContentBlock::RedactedThinking {
                            id,
                            summary,
                            data: encrypted.clone().unwrap_or_default(),
                            start_time: None,
                            end_time: None,
                        });
                    }
                    if encrypted.is_none() {
                        // Visible reasoning text, streamed in parts.
                        let thinking: String = content
                            .into_iter()
                            .map(|c| match c {
                                ReasoningContent::ReasoningText { text } => text,
                            })
                            .collect();
                        if !thinking.is_empty() {
                            blocks.push(ContentBlock::Thinking {
                                thinking,
                                signature: String::new(),
                                start_time: None,
                                end_time: None,
                            });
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

        // Runs at `response.completed` and again when the stream ends, which
        // may also end without that event; the reasoning is closed once.
        if self.reasoning_state.finished {
            return Ok(());
        }
        self.reasoning_state.finished = true;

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

        let input = request_input(request.system_prompt, request.messages, explicit_cache);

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::responses::input::{InputItem, convert_messages};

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
        assert_eq!(
            converted,
            vec![
                ContentBlock::new_redacted_thinking("reasoning_1", vec!["Summary"], ""),
                ContentBlock::new_thinking("Thinking...", ""),
                ContentBlock::new_text("Hello!"),
            ]
        );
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

        let converted = convert_messages(vec![Message::new_assistant_content(blocks)], false);
        assert_eq!(converted.len(), 1);
        assert!(matches!(
            &converted[0],
            InputItem::Message {
                phase: Some(MessagePhase::Commentary),
                ..
            }
        ));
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
