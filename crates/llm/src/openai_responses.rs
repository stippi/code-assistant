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
    responses::{
        error::{ResponsesRateLimitInfo, failed_response_error, response_error},
        input::{
            InputItem, function_tool, model_supports_explicit_cache, request_encrypted_reasoning,
            request_input,
        },
        output::{ResponsesResponse, convert_response},
        stream::{ResponseStream, StreamEvent},
    },
    streaming::{ChunkStream, HttpChunkStream, PlaybackChunkStream},
    types::*,
    utils,
};
use anyhow::Result;
use async_trait::async_trait;
use reqwest::{Client, Response};
use serde::Serialize;
use std::time::Duration;
use tracing::{debug, warn};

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
fn stream_error_to_api_error(error: Option<&serde_json::Value>) -> anyhow::Error {
    /// Base retry delay used when an SSE error event is received. The first
    /// retry happens after this delay; subsequent retries double it.
    const STREAM_ERROR_BASE_RETRY_DELAY: Duration = Duration::from_secs(5);

    let field = |name: &str| error.and_then(|e| e.get(name)).and_then(|v| v.as_str());
    let error = response_error(
        field("type").unwrap_or_default(),
        field("code").unwrap_or_default(),
        field("message").unwrap_or("stream error"),
    );

    ApiErrorContext {
        error,
        rate_limits: Some(ResponsesRateLimitInfo {
            retry_after: Some(STREAM_ERROR_BASE_RETRY_DELAY),
        }),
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

            let (content, usage) = convert_response(responses_response)?;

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

        let (content, usage) = convert_response(responses_response)?;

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
        stream: &mut ResponseStream,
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
                    process_line(stream, line_buffer)?;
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
        let mut line_buffer = String::new();
        let mut byte_buffer = Vec::new();

        let mut stream = ResponseStream::new(Some(callback));

        while let Some(chunk) = chunk_stream.next_chunk().await? {
            byte_buffer.extend_from_slice(&chunk);

            // Try to decode as much as possible
            match std::str::from_utf8(&byte_buffer) {
                Ok(chunk_str) => {
                    // Successfully decoded all bytes
                    self.process_decoded_segment(chunk_str, &mut line_buffer, &mut stream)?;
                    byte_buffer.clear();
                }
                Err(e) => {
                    // Check if this is just an incomplete sequence at the end
                    let valid_up_to = e.valid_up_to();
                    if valid_up_to > 0 {
                        // Process the valid part
                        let valid_str = std::str::from_utf8(&byte_buffer[..valid_up_to])?;
                        self.process_decoded_segment(valid_str, &mut line_buffer, &mut stream)?;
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
            process_line(&mut stream, &line_buffer)?;
        }

        // If there's leftover bytes in buffer (unterminated line without trailing \n), try to process
        if !byte_buffer.is_empty()
            && let Ok(valid_str) = std::str::from_utf8(&byte_buffer)
        {
            self.process_decoded_segment(valid_str, &mut line_buffer, &mut stream)?;
            byte_buffer.clear();
        }

        // The stream may end without `response.completed`.
        stream.finish()?;

        // A refused or content-filtered response can complete without
        // content; report why instead of an empty answer.
        if let Some(refusal) = stream.refusal() {
            return Err(refusal.into());
        }

        callback(&StreamingChunk::StreamingComplete)?;

        let (response, _) = stream.into_response();
        Ok((response, rate_limits))
    }
}

/// Take one SSE line into the response.
fn process_line(stream: &mut ResponseStream, line: &str) -> Result<()> {
    // Log the raw SSE line so we can inspect the exact framing produced by
    // the server (Azure-fronted deployments sometimes differ from OpenAI:
    // `event:`/`id:`/`retry:` fields, comment lines starting with `:`,
    // `data:` without a space, `[DONE]` sentinels, etc.).
    debug!("SSE line: {line:?}");

    // Per the SSE spec the space after `data:` is optional, so accept both
    // `data: ` and `data:` framings. Also trim a trailing `\r` that some
    // servers include (CRLF line endings).
    let Some(data) = line
        .strip_prefix("data:")
        .map(|rest| rest.strip_prefix(' ').unwrap_or(rest))
        .map(|rest| rest.strip_suffix('\r').unwrap_or(rest))
    else {
        return Ok(());
    };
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
            Err(stream_error_to_api_error(event.error.as_ref()))
        }
        "response.failed" => {
            warn!("Response failed: {data}");
            Err(failed_response_error(event.response.as_ref()))
        }
        // The stream ends after the response; an incomplete response keeps
        // what it streamed.
        _ => stream.handle(event).map(|_| ()),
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

    #[test]
    fn test_stream_error_too_many_requests_maps_to_rate_limit() {
        // Reproduces the error event observed from the OpenAI Responses API:
        // {"type":"error","error":{"type":"too_many_requests","code":"too_many_requests",...}}
        let payload = serde_json::json!({"type": "too_many_requests", "code": "too_many_requests", "message": "Too Many Requests"});

        let err = stream_error_to_api_error(Some(&payload));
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
        let payload = serde_json::json!({"type": "rate_limit_exceeded", "message": "rate limited"});

        let err = stream_error_to_api_error(Some(&payload));
        let ctx = err
            .downcast_ref::<ApiErrorContext<ResponsesRateLimitInfo>>()
            .unwrap();
        assert!(matches!(ctx.error, ApiError::RateLimit(_)));
    }

    #[test]
    fn test_stream_error_with_an_unknown_code_is_not_retried() {
        let payload = serde_json::json!({"type": "some_other_error", "code": "oops", "message": "something went wrong"});

        let err = stream_error_to_api_error(Some(&payload));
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
        let payload = serde_json::json!({"type": "too_many_requests", "code": "too_many_requests", "message": "Too Many Requests"});

        let err = stream_error_to_api_error(Some(&payload));
        let ctx = err
            .downcast_ref::<ApiErrorContext<ResponsesRateLimitInfo>>()
            .unwrap();
        let rate_limits = ctx.rate_limits.as_ref().unwrap();
        assert_eq!(rate_limits.get_retry_delay(), Duration::from_secs(5));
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
    fn test_process_line_ignores_done_sentinel() {
        // Azure-fronted Responses API deployments emit a trailing `data: [DONE]`
        // line (the Chat Completions convention) that the native OpenAI
        // Responses API does not. `[DONE]` is not valid JSON and previously
        // aborted an already-complete turn with "expected value at line 1
        // column 2". It must be skipped without error.
        let callback: StreamingCallback = Box::new(|_chunk| Ok(()));

        let mut stream = ResponseStream::new(Some(&callback));

        // With trailing space (matches SSE framing observed in the logs).
        process_line(&mut stream, "data: [DONE]").expect("[DONE] sentinel must be ignored");
        // Without a space after the colon (SSE spec allows the space to be omitted).
        process_line(&mut stream, "data:[DONE]")
            .expect("[DONE] sentinel must be ignored even without a space");
    }

    #[test]
    fn test_process_line_accepts_data_without_space() {
        // Per the SSE spec the space after `data:` is optional. Ensure events
        // framed as `data:{...}` (no space) are parsed just like `data: {...}`.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen_cb = seen.clone();
        let callback: StreamingCallback = Box::new(move |chunk| {
            if let StreamingChunk::Text(text) = chunk {
                seen_cb.lock().unwrap().push_str(text);
            }
            Ok(())
        });

        {
            let mut stream = ResponseStream::new(Some(&callback));
            process_line(
                &mut stream,
                r#"data:{"type":"response.output_text.delta","delta":"hi"}"#,
            )
            .expect("event without a space after data: must parse");
        }

        assert_eq!(seen.lock().unwrap().as_str(), "hi");
    }

    #[test]
    fn test_process_line_error_event_returns_rate_limit_error() {
        // End-to-end: feed the SSE error event line through process_line and
        // verify it produces the right typed error so handle_retryable_error
        // will retry it.
        let callback: StreamingCallback = Box::new(|_chunk| Ok(()));

        let mut stream = ResponseStream::new(Some(&callback));

        let line = r#"data: {"type":"error","error":{"type":"too_many_requests","code":"too_many_requests","headers":{"x-ms-fe-error":"true"},"message":"Too Many Requests","param":null},"sequence_number":2}"#;

        let result = process_line(&mut stream, line);
        let err = result.expect_err("error event must produce an Err");
        let ctx = err
            .downcast_ref::<ApiErrorContext<ResponsesRateLimitInfo>>()
            .expect("error should be retryable");
        assert!(matches!(ctx.error, ApiError::RateLimit(_)));
    }
}
