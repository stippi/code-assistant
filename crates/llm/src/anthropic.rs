use crate::{
    ApiError, ApiErrorContext, CallbackRef, LLMProvider, RateLimitHandler, StreamingCallback,
    StreamingChunk,
    recording::{APIRecorder, PlaybackState},
    streaming::{
        ChunkStream, HttpChunkStream, PlaybackChunkStream, Recorded, SseReader, drain_for_usage,
    },
    types::*,
    utils,
};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use std::str::{self};
use std::time::{Duration, SystemTime};
use tracing::{debug, warn};

/// Output limit when the model's request overlay does not set one.
const DEFAULT_MAX_TOKENS: u32 = 8192;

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

/// Trait for converting messages to the appropriate format
pub trait MessageConverter: Send + Sync {
    fn convert_messages(&mut self, messages: Vec<Message>) -> Result<Vec<serde_json::Value>>;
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
        Ok(vec![("x-api-key".to_string(), self.api_key.clone())])
    }
}

/// Default request customizer for Anthropic API
pub struct DefaultRequestCustomizer;

impl RequestCustomizer for DefaultRequestCustomizer {
    fn customize_request(&self, _request: &mut serde_json::Value) -> Result<()> {
        Ok(())
    }

    fn get_additional_headers(&self) -> Vec<(String, String)> {
        vec![("anthropic-version".to_string(), "2023-06-01".to_string())]
    }

    fn customize_url(&self, base_url: &str, _streaming: bool) -> String {
        format!("{base_url}/messages")
    }
}

/// Default message converter with Anthropic caching logic
pub struct DefaultMessageConverter;

impl Default for DefaultMessageConverter {
    fn default() -> Self {
        Self
    }
}

impl DefaultMessageConverter {
    pub fn new() -> Self {
        Self
    }

    /// Convert generic messages to Anthropic-specific format with cache control
    fn convert_messages_with_cache(&self, messages: Vec<Message>) -> Vec<AnthropicMessage> {
        let cache_positions = crate::prompt_caching::per_request_marker_positions(&messages);

        messages
            .into_iter()
            .enumerate()
            .filter_map(|(msg_index, msg)| {
                let should_cache = cache_positions.contains(&msg_index);

                let content_blocks = match msg.content {
                    MessageContent::Text(text) => {
                        vec![AnthropicContentBlock {
                            block_type: "text".to_string(),
                            content: AnthropicBlockContent::Text { text },
                            cache_control: if should_cache {
                                Some(CacheControl {
                                    cache_type: "ephemeral".to_string(),
                                })
                            } else {
                                None
                            },
                        }]
                    }
                    MessageContent::Structured(blocks) => {
                        let mut cache_applied = false;
                        blocks
                            .into_iter()
                            .filter(|block| !is_empty_reasoning(block))
                            .map(|block| {
                                let (block_type, content, cache_eligible) = match block {
                                    ContentBlock::Text { text, .. } => (
                                        "text".to_string(),
                                        AnthropicBlockContent::Text { text },
                                        true,
                                    ),
                                    ContentBlock::Image {
                                        media_type, data, ..
                                    } => (
                                        "image".to_string(),
                                        AnthropicBlockContent::Image {
                                            source: AnthropicImageSource {
                                                source_type: "base64".to_string(),
                                                media_type,
                                                data,
                                            },
                                        },
                                        true,
                                    ),
                                    ContentBlock::ToolUse {
                                        id, name, input, ..
                                    } => (
                                        "tool_use".to_string(),
                                        AnthropicBlockContent::ToolUse {
                                            id,
                                            name,
                                            input: tool_input_object(&input),
                                        },
                                        true,
                                    ),
                                    ContentBlock::ToolResult {
                                        tool_use_id,
                                        content,
                                        is_error,
                                        ..
                                    } => (
                                        "tool_result".to_string(),
                                        AnthropicBlockContent::ToolResult {
                                            tool_use_id,
                                            content,
                                            is_error,
                                        },
                                        true,
                                    ),
                                    ContentBlock::Thinking {
                                        thinking,
                                        signature,
                                        ..
                                    } => (
                                        "thinking".to_string(),
                                        AnthropicBlockContent::Thinking {
                                            thinking,
                                            signature,
                                        },
                                        false,
                                    ),
                                    ContentBlock::RedactedThinking { data, .. } => (
                                        "redacted_thinking".to_string(),
                                        AnthropicBlockContent::RedactedThinking { data },
                                        false,
                                    ),
                                    // Replayed exactly as the API sent them.
                                    ContentBlock::ServerToolUse {
                                        id, name, input, ..
                                    } => (
                                        "server_tool_use".to_string(),
                                        AnthropicBlockContent::ToolUse { id, name, input },
                                        false,
                                    ),
                                    ContentBlock::ServerToolResult {
                                        tool_use_id,
                                        result_type,
                                        content,
                                        ..
                                    } => (
                                        result_type,
                                        AnthropicBlockContent::ServerToolResult {
                                            tool_use_id,
                                            content,
                                        },
                                        false,
                                    ),
                                };

                                let cache_control =
                                    if should_cache && cache_eligible && !cache_applied {
                                        cache_applied = true;
                                        Some(CacheControl {
                                            cache_type: "ephemeral".to_string(),
                                        })
                                    } else {
                                        None
                                    };

                                AnthropicContentBlock {
                                    block_type,
                                    content,
                                    cache_control,
                                }
                            })
                            .collect()
                    }
                };

                // A message that held nothing but empty reasoning has no content
                // left, and the API rejects empty messages.
                if content_blocks.is_empty() {
                    return None;
                }

                Some(AnthropicMessage {
                    role: match msg.role {
                        MessageRole::User => "user".to_string(),
                        MessageRole::Assistant => "assistant".to_string(),
                    },
                    content: content_blocks,
                })
            })
            .collect()
    }
}

/// Reasoning blocks without content cannot be replayed: the API rejects them
/// ("each thinking block must contain thinking"). They come from interrupted
/// streams or from other providers whose reasoning was stored without text.
fn is_empty_reasoning(block: &ContentBlock) -> bool {
    match block {
        ContentBlock::Thinking { thinking, .. } => thinking.is_empty(),
        ContentBlock::RedactedThinking { data, .. } => data.is_empty(),
        _ => false,
    }
}

impl MessageConverter for DefaultMessageConverter {
    fn convert_messages(&mut self, messages: Vec<Message>) -> Result<Vec<serde_json::Value>> {
        let anthropic_messages = self.convert_messages_with_cache(messages);
        Ok(vec![serde_json::to_value(anthropic_messages)?])
    }
}

/// Rate limit information extracted from response headers
#[derive(Debug, Default)]
struct AnthropicRateLimitInfo {
    requests_limit: Option<u32>,
    requests_remaining: Option<u32>,
    requests_reset: Option<DateTime<Utc>>,
    tokens_limit: Option<u32>,
    tokens_remaining: Option<u32>,
    tokens_reset: Option<DateTime<Utc>>,
    retry_after: Option<Duration>,
}

impl RateLimitHandler for AnthropicRateLimitInfo {
    /// Extract rate limit information from response headers
    fn from_response(response: &Response) -> Self {
        let headers = response.headers();

        fn parse_header<T: std::str::FromStr>(
            headers: &reqwest::header::HeaderMap,
            name: &str,
        ) -> Option<T> {
            headers
                .get(name)
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.parse().ok())
        }

        fn parse_datetime(
            headers: &reqwest::header::HeaderMap,
            name: &str,
        ) -> Option<DateTime<Utc>> {
            headers
                .get(name)
                .and_then(|h| h.to_str().ok())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.into())
        }

        Self {
            requests_limit: parse_header(headers, "anthropic-ratelimit-requests-limit"),
            requests_remaining: parse_header(headers, "anthropic-ratelimit-requests-remaining"),
            requests_reset: parse_datetime(headers, "anthropic-ratelimit-requests-reset"),
            tokens_limit: parse_header(headers, "anthropic-ratelimit-tokens-limit"),
            tokens_remaining: parse_header(headers, "anthropic-ratelimit-tokens-remaining"),
            tokens_reset: parse_datetime(headers, "anthropic-ratelimit-tokens-reset"),
            retry_after: parse_header::<u64>(headers, "retry-after").map(Duration::from_secs),
        }
    }

    /// Calculate how long to wait before retrying based on rate limit information
    fn get_retry_delay(&self) -> Duration {
        // If we have a specific retry-after duration, use that
        if let Some(retry_after) = self.retry_after {
            return retry_after;
        }

        // Otherwise, calculate based on reset times
        let now = Utc::now();
        let mut shortest_wait = Duration::from_secs(60); // Default to 60 seconds if no information

        // Check requests reset time
        if let Some(reset_time) = self.requests_reset
            && reset_time > now
        {
            shortest_wait = shortest_wait.min(Duration::from_secs(
                (reset_time - now).num_seconds().max(0) as u64,
            ));
        }

        // Check tokens reset time
        if let Some(reset_time) = self.tokens_reset
            && reset_time > now
        {
            shortest_wait = shortest_wait.min(Duration::from_secs(
                (reset_time - now).num_seconds().max(0) as u64,
            ));
        }

        // Add a small buffer to avoid hitting the limit exactly at reset time
        shortest_wait + Duration::from_secs(1)
    }

    /// Log current rate limit status
    fn log_status(&self) {
        debug!(
            "Rate limits - Requests: {}/{} (reset: {}), Tokens: {}/{} (reset: {})",
            self.requests_remaining
                .map_or("?".to_string(), |r| r.to_string()),
            self.requests_limit
                .map_or("?".to_string(), |l| l.to_string()),
            self.requests_reset
                .map_or("unknown".to_string(), |r| r.to_string()),
            self.tokens_remaining
                .map_or("?".to_string(), |r| r.to_string()),
            self.tokens_limit.map_or("?".to_string(), |l| l.to_string()),
            self.tokens_reset
                .map_or("unknown".to_string(), |r| r.to_string()),
        );
    }
}

/// Cache control settings for Anthropic API request
#[derive(Debug, Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    cache_type: String,
}

/// System content block with optional cache control
#[derive(Debug, Serialize)]
struct SystemBlock {
    #[serde(rename = "type")]
    block_type: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

/// Anthropic-specific content block with cache control support
#[derive(Debug, Serialize)]
struct AnthropicContentBlock {
    #[serde(rename = "type")]
    block_type: String,
    #[serde(flatten)]
    content: AnthropicBlockContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

/// Content variants for Anthropic content blocks
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum AnthropicBlockContent {
    Text {
        text: String,
    },
    Image {
        source: AnthropicImageSource,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },

    ToolResult {
        tool_use_id: String,
        content: crate::types::ToolResultContent,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },

    /// The result of a tool the API ran itself (`tool_search_tool_result`,
    /// …), passed back unchanged.
    ServerToolResult {
        tool_use_id: String,
        content: serde_json::Value,
    },
}

/// Anthropic image source structure
#[derive(Debug, Serialize)]
struct AnthropicImageSource {
    #[serde(rename = "type")]
    source_type: String,
    media_type: String,
    data: String,
}

/// Anthropic-specific message structure
#[derive(Debug, Serialize)]
struct AnthropicMessage {
    role: String,
    content: Vec<AnthropicContentBlock>,
}

/// Response structure for Anthropic API responses
#[derive(Debug, Deserialize)]
struct AnthropicResponse {
    #[serde(deserialize_with = "deserialize_response_blocks")]
    content: Vec<ContentBlock>,
    #[serde(default)]
    #[allow(dead_code)]
    id: String,
    #[serde(default)]
    #[allow(dead_code)]
    model: String,
    #[serde(default)]
    #[allow(dead_code)]
    role: String,
    #[serde(rename = "type", default)]
    #[allow(dead_code)]
    response_type: String,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    stop_details: Option<StopDetails>,
    #[serde(default)]
    #[allow(dead_code)]
    stop_sequence: Option<String>,
    usage: AnthropicUsage,
}

/// Why the model stopped, from a non-streaming response or the `delta` of a
/// streaming `message_delta` event.
#[derive(Debug, Clone, Default, Deserialize)]
struct StopInfo {
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    stop_details: Option<StopDetails>,
}

/// Details that come with some stop reasons; for `refusal`, the policy
/// category and an explanation for the user.
#[derive(Debug, Clone, Default, Deserialize)]
struct StopDetails {
    #[serde(default, rename = "type")]
    #[allow(dead_code)]
    detail_type: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    explanation: Option<String>,
}

impl StopInfo {
    /// The stop reason for the caller, from Anthropic's `stop_reason`
    /// (https://platform.claude.com/docs/en/api/handling-stop-reasons).
    fn stop_reason(&self) -> Option<StopReason> {
        Some(match self.stop_reason.as_deref()? {
            "end_turn" | "stop_sequence" => StopReason::Finished,
            "tool_use" => StopReason::ToolUse,
            "max_tokens" => StopReason::OutputLimit,
            "model_context_window_exceeded" => StopReason::ContextWindow,
            "refusal" => StopReason::Refused,
            other => StopReason::Other(other.to_string()),
        })
    }

    /// The refusal to report instead of `content`: the model stopped with
    /// `refusal` and produced nothing usable. A refusal after a partial
    /// answer keeps that answer, as other stop reasons do.
    fn refusal(&self, content: &[ContentBlock]) -> Option<ProviderRefusal> {
        if self.stop_reason.as_deref() != Some("refusal")
            || !ProviderRefusal::answer_is_empty(content)
        {
            return None;
        }
        let details = self.stop_details.clone().unwrap_or_default();
        Some(ProviderRefusal {
            category: details.category,
            explanation: details.explanation,
        })
    }
}

/// What the stream reported about the whole message so far: token usage and
/// why the model stopped.
#[derive(Debug, Default)]
struct MessageState {
    usage: AnthropicUsage,
    stop: StopInfo,
}

impl AnthropicUsage {
    /// Take the counts of a `message_delta` event; they never decrease.
    fn add_delta(&mut self, delta: &AnthropicUsage) {
        let usage = self;
        usage.input_tokens = usage.input_tokens.max(delta.input_tokens);
        usage.output_tokens = delta.output_tokens;
        usage.cache_creation_input_tokens = usage
            .cache_creation_input_tokens
            .max(delta.cache_creation_input_tokens);
        usage.cache_read_input_tokens = usage
            .cache_read_input_tokens
            .max(delta.cache_read_input_tokens);
    }
}

/// Parse the content blocks of a (non-streaming) response. Results of tools
/// the API runs itself come in block types of their own (e.g.
/// `tool_search_tool_result`); they are kept as
/// [`ContentBlock::ServerToolResult`] so they can be replayed unchanged.
fn deserialize_response_blocks<'de, D>(deserializer: D) -> Result<Vec<ContentBlock>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = Vec::<serde_json::Value>::deserialize(deserializer)?;
    values
        .into_iter()
        .map(response_block)
        .collect::<Result<_, _>>()
        .map_err(serde::de::Error::custom)
}

fn response_block(value: serde_json::Value) -> Result<ContentBlock, serde_json::Error> {
    let block_type = value.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if is_server_tool_result_type(block_type) {
        return Ok(ContentBlock::ServerToolResult {
            result_type: block_type.to_string(),
            tool_use_id: value
                .get("tool_use_id")
                .and_then(|id| id.as_str())
                .unwrap_or_default()
                .to_string(),
            content: value
                .get("content")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            start_time: None,
            end_time: None,
        });
    }
    serde_json::from_value(value)
}

/// Block types of results of tools the API runs itself
/// (`tool_search_tool_result`, `web_search_tool_result`, …), as opposed to
/// `tool_result`, which the client sends.
fn is_server_tool_result_type(block_type: &str) -> bool {
    block_type != "tool_result" && block_type.ends_with("_tool_result")
}

/// Usage information from Anthropic API
#[derive(Debug, Default, Deserialize)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
    #[serde(default)]
    cache_creation_input_tokens: u32,
    #[serde(default)]
    cache_read_input_tokens: u32,
}

#[derive(Debug, Deserialize)]
struct StreamEventCommon {
    index: usize,
}

#[derive(Debug, Deserialize)]
struct StreamErrorDetails {
    #[serde(rename = "type")]
    error_type: String,
    message: String,
    #[allow(dead_code)]
    details: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum StreamEvent {
    #[serde(rename = "message_start")]
    MessageStart { message: MessageStart },
    #[serde(rename = "content_block_start")]
    ContentBlockStart {
        #[serde(flatten)]
        common: StreamEventCommon,
        content_block: Box<StreamContentBlock>,
    },
    #[serde(rename = "content_block_delta")]
    ContentBlockDelta {
        #[serde(flatten)]
        common: StreamEventCommon,
        delta: ContentDelta,
    },
    #[serde(rename = "content_block_stop")]
    ContentBlockStop {
        #[serde(flatten)]
        common: StreamEventCommon,
    },
    #[serde(rename = "message_delta")]
    MessageDelta {
        #[serde(default)]
        usage: AnthropicUsage,
        #[serde(default)]
        delta: StopInfo,
    },
    #[serde(rename = "message_stop")]
    MessageStop,
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "error")]
    Error { error: StreamErrorDetails },
}

#[derive(Debug, Deserialize)]
struct MessageStart {
    #[allow(dead_code)]
    id: String,
    #[allow(dead_code)]
    #[serde(rename = "type")]
    message_type: String,
    #[allow(dead_code)]
    role: String,
    #[allow(dead_code)]
    model: String,
    usage: AnthropicUsage,
}

#[derive(Debug, Deserialize)]
struct StreamContentBlock {
    #[serde(rename = "type")]
    block_type: String,
    // Fields for text blocks
    text: Option<String>,
    // Fields for thinking blocks
    thinking: Option<String>,
    signature: Option<String>,
    // Fields for redacted_thinking blocks
    data: Option<String>,
    // Fields for tool use blocks
    id: Option<String>,
    name: Option<String>,
    input: Option<serde_json::Value>,
    // Fields for results of tools the API runs itself
    tool_use_id: Option<String>,
    content: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum ContentDelta {
    #[serde(rename = "thinking_delta")]
    Thinking { thinking: String },
    #[serde(rename = "signature_delta")]
    Signature { signature: String },
    #[serde(rename = "text_delta")]
    Text { text: String },
    #[serde(rename = "input_json_delta")]
    InputJson { partial_json: String },
}

pub struct AnthropicClient {
    client: Client,
    base_url: String,
    model: String,
    /// How often and how patiently failed requests are sent again.
    retry_policy: crate::RetryPolicy,
    recorder: Option<APIRecorder>,
    playback: Option<PlaybackState>,

    // Customization points
    auth_provider: Box<dyn AuthProvider>,
    request_customizer: Box<dyn RequestCustomizer>,
    message_converter: Box<dyn MessageConverter>,

    // Custom model configuration to merge into API requests
    custom_config: Option<serde_json::Value>,

    /// Whether the model supports tool search, so deferrable tools may be
    /// left out of its context (see [`crate::tool_search`]).
    tool_search: bool,
}

impl AnthropicClient {
    pub fn default_base_url() -> String {
        "https://api.anthropic.com/v1".to_string()
    }

    pub fn new(api_key: String, model: String, base_url: String) -> Self {
        Self {
            client: utils::http_client(),
            base_url,
            tool_search: crate::tool_search::anthropic_model_supports_tool_search(&model),
            model,
            retry_policy: crate::RetryPolicy::default(),
            recorder: None,
            playback: None,
            auth_provider: Box::new(ApiKeyAuth::new(api_key)),
            request_customizer: Box::new(DefaultRequestCustomizer),
            message_converter: Box::new(DefaultMessageConverter::new()),
            custom_config: None,
        }
    }

    /// Create a new client with recording capability
    pub fn new_with_recorder<P: AsRef<std::path::Path>>(
        api_key: String,
        model: String,
        base_url: String,
        recording_path: P,
    ) -> Self {
        Self {
            client: utils::http_client(),
            base_url,
            tool_search: crate::tool_search::anthropic_model_supports_tool_search(&model),
            model,
            retry_policy: crate::RetryPolicy::default(),
            recorder: Some(APIRecorder::new(recording_path)),
            playback: None,
            auth_provider: Box::new(ApiKeyAuth::new(api_key)),
            request_customizer: Box::new(DefaultRequestCustomizer),
            message_converter: Box::new(DefaultMessageConverter::new()),
            custom_config: None,
        }
    }

    /// New constructor for customization
    pub fn with_customization(
        model: String,
        base_url: String,
        auth_provider: Box<dyn AuthProvider>,
        request_customizer: Box<dyn RequestCustomizer>,
        message_converter: Box<dyn MessageConverter>,
    ) -> Self {
        Self {
            client: utils::http_client(),
            base_url,
            tool_search: crate::tool_search::anthropic_model_supports_tool_search(&model),
            model,
            retry_policy: crate::RetryPolicy::default(),
            recorder: None,
            playback: None,
            auth_provider,
            request_customizer,
            message_converter,
            custom_config: None,
        }
    }

    /// Set recorder for existing client
    pub fn with_recorder<P: AsRef<std::path::Path>>(mut self, recording_path: P) -> Self {
        self.recorder = Some(APIRecorder::new(recording_path));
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

    /// Whether the model supports tool search. By default derived from the
    /// model name; clients that route by deployment (AI Core) set it from the
    /// model they serve.
    pub fn with_tool_search(mut self, supported: bool) -> Self {
        self.tool_search = supported;
        self
    }

    /// The endpoint a refusal of tool search is remembered for: the URL
    /// (which names the deployment where clients route by it) and the model.
    fn tool_search_endpoint(&self) -> String {
        format!("{} {}", self.get_url(false), self.model)
    }

    fn get_url(&self, streaming: bool) -> String {
        self.request_customizer
            .customize_url(&self.base_url, streaming)
    }

    async fn send_with_retry(
        &mut self,
        request: &serde_json::Value,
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
                    // Log rate limit status on successful response
                    rate_limits.log_status();
                    return Ok(response);
                }
                Err(e) => {
                    utils::retry_unless_streamed::<AnthropicRateLimitInfo>(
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
        _request: &serde_json::Value,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        let playback = self.playback.as_ref().unwrap();

        // Get the next session from the recording
        let session = playback
            .next_session()
            .ok_or_else(|| anyhow::anyhow!("No more recorded sessions available"))?;

        debug!("Playing back session with {} chunks", session.chunks.len());

        if let Some(callback) = streaming_callback {
            // Use the common PlaybackChunkStream and existing streaming processing logic
            let mut chunk_stream = PlaybackChunkStream::new(session.chunks.clone(), playback.fast);
            let rate_limits = AnthropicRateLimitInfo::default();

            // Use the same streaming processing logic, but without recording
            self.process_chunk_stream_without_recording(&mut chunk_stream, callback, rate_limits)
                .await
                .map(|(response, _)| response)
        } else {
            // Non-streaming playback - parse the recorded response body from chunks
            let body: String = session.chunks.iter().map(|c| c.data.as_str()).collect();

            let anthropic_response: AnthropicResponse = serde_json::from_str(&body)
                .map_err(|e| anyhow::anyhow!("Failed to parse recorded response body: {e}"))?;
            check_refusal(&anthropic_response)?;
            let stop_reason = stop_info(&anthropic_response).stop_reason();

            let content = anthropic_response.content;
            let usage = Usage {
                input_tokens: anthropic_response.usage.input_tokens,
                output_tokens: anthropic_response.usage.output_tokens,
                cache_creation_input_tokens: anthropic_response.usage.cache_creation_input_tokens,
                cache_read_input_tokens: anthropic_response.usage.cache_read_input_tokens,
            };

            Ok(LLMResponse {
                content,
                usage,
                rate_limit_info: None,
                stop_reason,
            })
        }
    }

    async fn try_send_request(
        &mut self,
        request: &serde_json::Value,
        streaming_callback: Option<CallbackRef<'_>>,
    ) -> Result<(LLMResponse, AnthropicRateLimitInfo)> {
        let accept_value = if streaming_callback.is_some() {
            "text/event-stream"
        } else {
            "application/json"
        };

        // Start recording before HTTP request to capture real latency
        if let Some(recorder) = &self.recorder {
            recorder.start_recording(request.clone())?;
        }

        // Get auth headers
        let auth_headers = self.auth_provider.get_auth_headers().await?;

        // Build request
        let mut request_builder = self
            .client
            .post(self.get_url(streaming_callback.is_some()))
            .header("accept", accept_value);

        // Add auth headers
        for (key, value) in auth_headers {
            request_builder = request_builder.header(key, value);
        }

        // Add additional headers
        for (key, value) in self.request_customizer.get_additional_headers() {
            request_builder = request_builder.header(key, value);
        }

        // Budget-based thinking interleaves with tool calls only behind a
        // beta header; adaptive thinking does so by default.
        if request["thinking"]["type"] == "enabled" {
            request_builder =
                request_builder.header("anthropic-beta", "interleaved-thinking-2025-05-14");
        }

        let response =
            utils::send_request(request_builder.json(request), streaming_callback.is_some())
                .await?;

        // Log raw headers for debugging
        debug!("Response headers: {:?}", response.headers());

        let response = utils::check_response_error::<AnthropicRateLimitInfo>(response).await?;
        let rate_limits = AnthropicRateLimitInfo::from_response(&response);

        // Log parsed rate limits
        debug!("Parsed rate limits: {:?}", rate_limits);

        if let Some(callback) = streaming_callback {
            let mut chunk_stream = HttpChunkStream::new(response);
            self.process_chunk_stream(&mut chunk_stream, callback, rate_limits)
                .await
        } else {
            let response_text = response
                .text()
                .await
                .map_err(|e| ApiError::NetworkError(e.to_string()))?;

            // Record full non-streaming response body
            if let Some(recorder) = &self.recorder {
                if let Err(e) = recorder.record_chunk(&response_text) {
                    warn!("Failed to record non-streaming response: {e}");
                }
                if let Err(e) = recorder.end_recording() {
                    warn!("Failed to end recording: {e}");
                }
            }

            let anthropic_response: AnthropicResponse = serde_json::from_str(&response_text)
                .map_err(|e| ApiError::Unknown(format!("Failed to parse response: {e}")))?;
            check_refusal(&anthropic_response)?;
            let stop_reason = stop_info(&anthropic_response).stop_reason();

            // Convert AnthropicResponse to LLMResponse
            let llm_response = LLMResponse {
                content: anthropic_response.content,
                usage: Usage {
                    input_tokens: anthropic_response.usage.input_tokens,
                    output_tokens: anthropic_response.usage.output_tokens,
                    cache_creation_input_tokens: anthropic_response
                        .usage
                        .cache_creation_input_tokens,
                    cache_read_input_tokens: anthropic_response.usage.cache_read_input_tokens,
                },
                rate_limit_info: Some(crate::types::RateLimitInfo {
                    tokens_limit: rate_limits.tokens_limit,
                    tokens_remaining: rate_limits.tokens_remaining,
                }),
                stop_reason,
            };

            Ok((llm_response, rate_limits))
        }
    }

    async fn process_chunk_stream(
        &self,
        chunk_stream: &mut dyn ChunkStream,
        callback: CallbackRef<'_>,
        rate_limits: AnthropicRateLimitInfo,
    ) -> Result<(LLMResponse, AnthropicRateLimitInfo)> {
        self.process_chunk_stream_with_recorder(chunk_stream, callback, rate_limits, &self.recorder)
            .await
    }

    async fn process_chunk_stream_without_recording(
        &self,
        chunk_stream: &mut dyn ChunkStream,
        callback: CallbackRef<'_>,
        rate_limits: AnthropicRateLimitInfo,
    ) -> Result<(LLMResponse, AnthropicRateLimitInfo)> {
        self.process_chunk_stream_with_recorder(chunk_stream, callback, rate_limits, &None)
            .await
    }

    async fn process_chunk_stream_with_recorder(
        &self,
        chunk_stream: &mut dyn ChunkStream,
        callback: CallbackRef<'_>,
        rate_limits: AnthropicRateLimitInfo,
        recorder: &Option<APIRecorder>,
    ) -> Result<(LLMResponse, AnthropicRateLimitInfo)> {
        debug!("Starting streaming response processing");
        let mut blocks: Vec<ContentBlock> = Vec::new();
        let mut current_content = String::new();
        let mut message = MessageState::default();

        fn process_event(
            data: &str,
            blocks: &mut Vec<ContentBlock>,
            message: &mut MessageState,
            current_content: &mut String,
            callback: CallbackRef<'_>,
        ) -> Result<()> {
            debug!("Received stream event: {}", data);
            let MessageState { usage, stop } = message;
            if let Ok(event) = serde_json::from_str::<StreamEvent>(data) {
                // Handle error events immediately
                if let StreamEvent::Error { error } = &event {
                    let error_msg = format!("{}: {}", error.error_type, error.message);
                    return match error.error_type.as_str() {
                        "overloaded_error" => Err(ApiErrorContext {
                            error: ApiError::Overloaded(error_msg),
                            rate_limits: Some(AnthropicRateLimitInfo::default()),
                        }
                        .into()),
                        "rate_limit_error" => Err(ApiErrorContext {
                            error: ApiError::RateLimit(error_msg),
                            rate_limits: Some(AnthropicRateLimitInfo::default()),
                        }
                        .into()),
                        _ => Err(anyhow::anyhow!("Stream error: {error_msg}")),
                    };
                }

                // Extract and check index for relevant events
                match &event {
                    StreamEvent::ContentBlockStart { common, .. } => {
                        if common.index != blocks.len() {
                            return Err(anyhow::anyhow!(
                                "Start index {} does not match expected block {}",
                                common.index,
                                blocks.len()
                            ));
                        }
                    }
                    StreamEvent::ContentBlockDelta { common, .. }
                    | StreamEvent::ContentBlockStop { common } => {
                        // Check if we have any blocks at all
                        if blocks.is_empty() {
                            return Err(anyhow::anyhow!("Received Delta/Stop but no blocks exist"));
                        }
                        if common.index != blocks.len() - 1 {
                            return Err(anyhow::anyhow!(
                                "Delta/Stop index {} does not match current block {}",
                                common.index,
                                blocks.len() - 1
                            ));
                        }
                    }
                    StreamEvent::MessageStart { message } => {
                        usage.input_tokens = message.usage.input_tokens;
                        usage.output_tokens = message.usage.output_tokens;
                        usage.cache_creation_input_tokens =
                            message.usage.cache_creation_input_tokens;
                        usage.cache_read_input_tokens = message.usage.cache_read_input_tokens;
                        return Ok(());
                    }
                    StreamEvent::MessageDelta {
                        usage: delta_usage,
                        delta,
                    } => {
                        if delta.stop_reason.is_some() {
                            *stop = delta.clone();
                        }
                        usage.add_delta(delta_usage);
                        return Ok(());
                    }
                    _ => return Ok(()), // Early return for events without index
                }

                match event {
                    StreamEvent::ContentBlockStart { content_block, .. } => {
                        let content_block = *content_block;
                        current_content.clear();
                        let block = match content_block.block_type.as_str() {
                            "thinking" => {
                                if let Some(thinking) = content_block.thinking {
                                    current_content.push_str(&thinking);
                                }
                                ContentBlock::Thinking {
                                    thinking: current_content.clone(),
                                    signature: content_block.signature.unwrap_or_default(),
                                    start_time: Some(SystemTime::now()),
                                    end_time: None,
                                }
                            }
                            "redacted_thinking" => {
                                if let Some(data) = content_block.data {
                                    current_content.push_str(&data);
                                }
                                ContentBlock::RedactedThinking {
                                    id: String::new(),
                                    summary: vec![], // Empty for Anthropic
                                    data: current_content.clone(),
                                    start_time: Some(SystemTime::now()),
                                    end_time: None,
                                }
                            }
                            "text" => {
                                if let Some(text) = content_block.text {
                                    current_content.push_str(&text);
                                }
                                ContentBlock::Text {
                                    text: current_content.clone(),
                                    phase: None,
                                    start_time: Some(SystemTime::now()),
                                    end_time: None,
                                }
                            }
                            "tool_use" => {
                                // Handle input as JSON value directly
                                let input_json = if let Some(input) = &content_block.input {
                                    input.clone()
                                } else {
                                    serde_json::Value::Null
                                };

                                let tool_id = content_block.id.unwrap_or_default();
                                let tool_name = content_block.name.unwrap_or_default();

                                debug!(
                                    "Creating ToolUse block with id={:?}, name={:?}",
                                    tool_id, tool_name
                                );

                                ContentBlock::ToolUse {
                                    id: tool_id,
                                    name: tool_name,
                                    input: input_json,
                                    thought_signature: None,
                                    start_time: Some(SystemTime::now()),
                                    end_time: None,
                                }
                            }
                            "server_tool_use" => ContentBlock::ServerToolUse {
                                id: content_block.id.unwrap_or_default(),
                                name: content_block.name.unwrap_or_default(),
                                input: content_block.input.unwrap_or(serde_json::Value::Null),
                                start_time: Some(SystemTime::now()),
                                end_time: None,
                            },
                            block_type if is_server_tool_result_type(block_type) => {
                                ContentBlock::ServerToolResult {
                                    tool_use_id: content_block.tool_use_id.unwrap_or_default(),
                                    result_type: block_type.to_string(),
                                    content: content_block
                                        .content
                                        .unwrap_or(serde_json::Value::Null),
                                    start_time: Some(SystemTime::now()),
                                    end_time: None,
                                }
                            }
                            _ => ContentBlock::Text {
                                text: String::new(),
                                phase: None,
                                start_time: Some(SystemTime::now()),
                                end_time: None,
                            },
                        };
                        blocks.push(block);
                    }
                    StreamEvent::ContentBlockDelta { delta, .. } => {
                        match &delta {
                            ContentDelta::Thinking {
                                thinking: delta_text,
                            } => {
                                current_content.push_str(delta_text);
                                callback(&StreamingChunk::Thinking(delta_text.clone()))?;
                            }
                            ContentDelta::Signature {
                                signature: signature_delta,
                            } => {
                                // Update the signature in the last block if it's a thinking block
                                if let ContentBlock::Thinking { signature, .. } =
                                    blocks.last_mut().unwrap()
                                {
                                    *signature = signature_delta.clone();
                                }
                            }
                            ContentDelta::Text { text: delta_text } => {
                                current_content.push_str(delta_text);
                                callback(&StreamingChunk::Text(delta_text.clone()))?;
                            }
                            ContentDelta::InputJson { partial_json }
                                if matches!(
                                    blocks.last(),
                                    Some(ContentBlock::ServerToolUse { .. })
                                ) =>
                            {
                                // The API runs this tool itself: collect the
                                // input, but announce no tool call.
                                current_content.push_str(partial_json);
                            }
                            ContentDelta::InputJson { partial_json } => {
                                let (tool_name, tool_id) =
                                    blocks.last().map_or((None, None), |block| {
                                        if let ContentBlock::ToolUse { name, id, .. } = block {
                                            (Some(name.clone()), Some(id.clone()))
                                        } else {
                                            warn!("Last block is not a ToolUse type!");
                                            (None, None)
                                        }
                                    });

                                current_content.push_str(partial_json);
                                callback(&StreamingChunk::InputJson {
                                    content: partial_json.clone(),
                                    tool_name,
                                    tool_id,
                                })?;
                            }
                        }
                    }
                    StreamEvent::ContentBlockStop { .. } => {
                        let now = SystemTime::now();
                        match blocks.last_mut().unwrap() {
                            ContentBlock::Thinking {
                                thinking, end_time, ..
                            } => {
                                *thinking = current_content.clone();
                                *end_time = Some(now);
                            }
                            ContentBlock::Text { text, end_time, .. } => {
                                *text = current_content.clone();
                                *end_time = Some(now);
                            }
                            ContentBlock::ToolUse {
                                input, end_time, ..
                            } => {
                                if let Ok(json) = serde_json::from_str(current_content) {
                                    *input = json;
                                }
                                *end_time = Some(now);
                            }
                            ContentBlock::RedactedThinking { end_time, .. } => {
                                *end_time = Some(now);
                            }
                            ContentBlock::Image { end_time, .. } => {
                                *end_time = Some(now);
                            }
                            ContentBlock::ServerToolUse {
                                input, end_time, ..
                            } => {
                                if !current_content.is_empty()
                                    && let Ok(json) = serde_json::from_str(current_content)
                                {
                                    *input = json;
                                }
                                *end_time = Some(now);
                            }
                            ContentBlock::ToolResult { end_time, .. }
                            | ContentBlock::ServerToolResult { end_time, .. } => {
                                *end_time = Some(now);
                            }
                        }
                    }
                    _ => {}
                }
            } else {
                return Err(anyhow::anyhow!(
                    "Failed to parse stream event:\ndata: {data}"
                ));
            }
            Ok(())
        }

        let mut stopped_by_callback = false;
        let mut reader =
            SseReader::new(chunk_stream).record(recorder.as_ref(), Recorded::DataLines);
        while let Some(data) = reader.next_data().await? {
            match process_event(
                &data,
                &mut blocks,
                &mut message,
                &mut current_content,
                callback,
            ) {
                Ok(()) => continue,
                Err(e) if crate::is_stop_streaming(&e) => {
                    debug!(
                        "Stopping the stream early ({e:#}). Collected {} blocks so far",
                        blocks.len()
                    );

                    // Finalize the current block with any accumulated content
                    if !blocks.is_empty() && !current_content.is_empty() {
                        let now = SystemTime::now();
                        match blocks.last_mut().unwrap() {
                            ContentBlock::Thinking {
                                thinking, end_time, ..
                            } => {
                                *thinking = current_content.clone();
                                *end_time = Some(now);
                            }
                            ContentBlock::Text { text, end_time, .. } => {
                                *text = current_content.clone();
                                *end_time = Some(now);
                            }
                            ContentBlock::ToolUse {
                                input, end_time, ..
                            } => {
                                if let Ok(json) = serde_json::from_str(&current_content) {
                                    *input = json;
                                }
                                *end_time = Some(now);
                            }
                            _ => {}
                        }
                    }

                    // The final output count comes with `message_delta`.
                    drain_for_usage(&mut reader, |data| {
                        match serde_json::from_str::<StreamEvent>(data) {
                            Ok(StreamEvent::MessageDelta { usage, .. }) => {
                                message.usage.add_delta(&usage);
                                false
                            }
                            Ok(StreamEvent::MessageStop) => true,
                            _ => false,
                        }
                    })
                    .await;
                    stopped_by_callback = true;
                    break;
                }
                Err(e) => return Err(e), // Propagate other errors
            }
        }

        // Ensure any incomplete blocks have end times set
        let now = SystemTime::now();
        for block in blocks.iter_mut() {
            match block {
                ContentBlock::Thinking { end_time, .. }
                | ContentBlock::RedactedThinking { end_time, .. }
                | ContentBlock::Text { end_time, .. }
                | ContentBlock::Image { end_time, .. }
                | ContentBlock::ToolUse { end_time, .. }
                | ContentBlock::ToolResult { end_time, .. }
                | ContentBlock::ServerToolUse { end_time, .. }
                | ContentBlock::ServerToolResult { end_time, .. } => {
                    if end_time.is_none() {
                        *end_time = Some(now);
                    }
                }
            }
        }

        // A refusal arrives as a well-formed, successful stream without
        // content; report its reason instead of an empty answer.
        let MessageState { usage, stop } = message;
        if let Some(refusal) = stop.refusal(&blocks) {
            if let Some(recorder) = recorder {
                recorder.end_recording()?;
            }
            return Err(refusal.into());
        }

        // Send StreamingComplete to indicate streaming has finished
        callback(&StreamingChunk::StreamingComplete)?;

        // End recording if a recorder is available
        if let Some(recorder) = recorder {
            recorder.end_recording()?;
        }

        // The drain after a stop reads the provider's reason for the whole
        // answer, not for the part that was kept.
        let stop_reason = if stopped_by_callback {
            Some(StopReason::StoppedByCallback)
        } else {
            stop.stop_reason()
        };

        Ok((
            LLMResponse {
                content: blocks,
                usage: Usage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cache_creation_input_tokens: usage.cache_creation_input_tokens,
                    cache_read_input_tokens: usage.cache_read_input_tokens,
                },
                rate_limit_info: Some(crate::types::RateLimitInfo {
                    tokens_limit: rate_limits.tokens_limit,
                    tokens_remaining: rate_limits.tokens_remaining,
                }),
                stop_reason,
            },
            rate_limits,
        ))
    }
}

/// Why a non-streaming response stopped.
fn stop_info(response: &AnthropicResponse) -> StopInfo {
    StopInfo {
        stop_reason: response.stop_reason.clone(),
        stop_details: response.stop_details.clone(),
    }
}

/// Fail with the provider's refusal when a non-streaming response was
/// refused without content.
fn check_refusal(response: &AnthropicResponse) -> Result<()> {
    match stop_info(response).refusal(&response.content) {
        Some(refusal) => Err(refusal.into()),
        None => Ok(()),
    }
}

#[async_trait]
impl LLMProvider for AnthropicClient {
    fn supports_tool_search(&self) -> bool {
        self.tool_search
            && !crate::tool_search::endpoint_rejects_tool_search(&self.tool_search_endpoint())
    }

    fn set_retry_policy(&mut self, policy: crate::RetryPolicy) {
        self.retry_policy = policy;
    }

    async fn send_message(
        &mut self,
        request: LLMRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        // Convert system prompt to system blocks with cache control
        let system = Some(vec![SystemBlock {
            block_type: "text".to_string(),
            text: request.system_prompt,
            // Add cache_control to the system prompt to utilize Anthropic's caching
            cache_control: Some(CacheControl {
                cache_type: "ephemeral".to_string(),
            }),
        }]);

        // Defer the deferrable tools when the model supports tool search and
        // they are large enough to be worth it (see `crate::tool_search`).
        let defer = self.supports_tool_search()
            && request
                .tools
                .as_deref()
                .is_some_and(crate::tool_search::worth_deferring);
        let deferred_tools_note = if defer {
            request
                .tools
                .as_deref()
                .and_then(crate::tool_search::deferred_tools_note)
        } else {
            None
        };
        let system = match (system, deferred_tools_note) {
            // The note follows the system prompt and takes its cache
            // breakpoint, so the cached system part ends after it.
            (Some(mut system), Some(note)) => {
                let cache_control = system
                    .last_mut()
                    .and_then(|block| block.cache_control.take());
                system.push(SystemBlock {
                    block_type: "text".to_string(),
                    text: note,
                    cache_control,
                });
                Some(system)
            }
            (system, _) => system,
        };

        // Determine if we have tools and create tool_choice
        let has_tools = request.tools.is_some();
        let tool_choice = if has_tools {
            Some(serde_json::json!({
                "type": "auto",
            }))
        } else {
            None
        };

        // Tools array with the cache breakpoint on the last tool in the prompt
        // prefix (deferred tools are not part of it)
        let tools = request
            .tools
            .map(|tools| crate::tool_search::anthropic_tools(tools, defer));

        // Convert messages using the message converter
        let converted_messages = self.message_converter.convert_messages(request.messages)?;
        let messages_json = converted_messages.into_iter().next().unwrap_or_default();

        let mut anthropic_request = serde_json::json!({
            "model": self.model,
            "max_tokens": DEFAULT_MAX_TOKENS,
            "system": system,
            "stream": streaming_callback.is_some(),
            "messages": messages_json,
        });

        if let Some(tool_choice) = tool_choice {
            anthropic_request["tool_choice"] = tool_choice;
        }

        if let Some(tools) = tools {
            anthropic_request["tools"] = serde_json::to_value(tools)?;
        }

        // Apply the model's request overlay (reasoning, output limit, user config)
        if let Some(ref custom_config) = self.custom_config {
            anthropic_request =
                crate::config_merge::merge_patch(anthropic_request, custom_config.clone());
        }

        // Searches of earlier requests cannot be replayed without tool search.
        if !defer {
            crate::tool_search::drop_tool_search_blocks(&mut anthropic_request);
        }

        // Allow request customizer to modify the request
        self.request_customizer
            .customize_request(&mut anthropic_request)?;

        let request_start = std::time::SystemTime::now();
        let mut response = match self
            .send_with_retry(&anthropic_request, streaming_callback)
            .await
        {
            Err(error) if defer && crate::tool_search::rejects_tool_search(&error) => {
                warn!("Tool search rejected, sending all tools from now on: {error:#}");
                crate::tool_search::remember_tool_search_rejection(self.tool_search_endpoint());
                crate::tool_search::strip_tool_search(&mut anthropic_request);
                self.send_with_retry(&anthropic_request, streaming_callback)
                    .await?
            }
            result => result?,
        };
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

    use serde_json::json;

    /// Stream the given SSE `data:` payloads through the Anthropic parser.
    async fn stream_events(events: &[serde_json::Value]) -> Result<LLMResponse> {
        let client = AnthropicClient::new(
            "test_key".to_string(),
            "claude-test".to_string(),
            AnthropicClient::default_base_url(),
        );
        let chunks = events
            .iter()
            .map(|event| crate::recording::RecordedChunk {
                data: format!("data: {event}"),
                timestamp_ms: 0,
            })
            .collect();
        let mut stream = PlaybackChunkStream::new(chunks, true);
        let callback: StreamingCallback = Box::new(|_| Ok(()));
        client
            .process_chunk_stream_without_recording(
                &mut stream,
                &callback,
                AnthropicRateLimitInfo::default(),
            )
            .await
            .map(|(response, _)| response)
    }

    fn message_start() -> serde_json::Value {
        json!({"type": "message_start", "message": {
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
            "content": [], "usage": {"input_tokens": 10, "output_tokens": 1}
        }})
    }

    /// A policy refusal arrives as a successful stream without content; its
    /// reason must reach the user instead of an "empty response".
    #[tokio::test]
    async fn streamed_refusal_is_reported_with_its_explanation() {
        let error = stream_events(&[
            message_start(),
            json!({"type": "message_delta",
                "delta": {"stop_reason": "refusal", "stop_details": {
                    "type": "refusal", "category": "cyber",
                    "explanation": "This request was blocked under the Usage Policy."
                }},
                "usage": {"output_tokens": 0}}),
            json!({"type": "message_stop"}),
        ])
        .await
        .expect_err("a refusal is an error");

        let refusal = error
            .downcast_ref::<ProviderRefusal>()
            .expect("typed refusal");
        assert_eq!(refusal.category.as_deref(), Some("cyber"));
        assert_eq!(
            error.to_string(),
            "The provider refused this request (cyber content policy): \
             This request was blocked under the Usage Policy."
        );
    }

    #[tokio::test]
    async fn streamed_refusal_without_details_has_a_generic_message() {
        let error = stream_events(&[
            message_start(),
            json!({"type": "message_delta", "delta": {"stop_reason": "refusal"},
                "usage": {"output_tokens": 0}}),
            json!({"type": "message_stop"}),
        ])
        .await
        .expect_err("a refusal is an error");
        assert!(error.is::<ProviderRefusal>());
        assert!(
            error
                .to_string()
                .starts_with("The provider refused this request"),
            "{error}"
        );
    }

    /// Normal stop reasons keep returning the streamed content.
    #[tokio::test]
    async fn streamed_end_turn_returns_the_content() {
        let response = stream_events(&[
            message_start(),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "Hello"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 3}}),
            json!({"type": "message_stop"}),
        ])
        .await
        .expect("a normal answer");
        assert_eq!(response.content.len(), 1);
        assert!(matches!(&response.content[0], ContentBlock::Text { text, .. } if text == "Hello"));
        assert_eq!(response.usage.output_tokens, 3);
        assert_eq!(response.stop_reason, Some(StopReason::Finished));
    }

    /// Anthropic's stop reasons, from
    /// https://platform.claude.com/docs/en/api/handling-stop-reasons.
    #[test]
    fn stop_reasons_are_mapped() {
        let reason = |word: &str| {
            StopInfo {
                stop_reason: Some(word.to_string()),
                stop_details: None,
            }
            .stop_reason()
        };
        assert_eq!(reason("end_turn"), Some(StopReason::Finished));
        assert_eq!(reason("stop_sequence"), Some(StopReason::Finished));
        assert_eq!(reason("tool_use"), Some(StopReason::ToolUse));
        assert_eq!(reason("max_tokens"), Some(StopReason::OutputLimit));
        assert_eq!(
            reason("model_context_window_exceeded"),
            Some(StopReason::ContextWindow)
        );
        assert_eq!(reason("refusal"), Some(StopReason::Refused));
        assert_eq!(
            reason("pause_turn"),
            Some(StopReason::Other("pause_turn".into()))
        );
        assert_eq!(StopInfo::default().stop_reason(), None);
    }

    /// A tool call cut off at the limit keeps the input the block started
    /// with: its partial JSON does not parse. The stop reason is what tells
    /// the caller that the call is incomplete.
    #[tokio::test]
    async fn streamed_tool_call_cut_off_at_the_limit_is_reported() {
        let response = stream_events(&[
            message_start(),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "tool_use", "id": "toolu_1", "name": "write_file",
                    "input": {}}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": "{\"path\": \"a.txt\", \"content\": \"Hel"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"},
                "usage": {"output_tokens": 3}}),
            json!({"type": "message_stop"}),
        ])
        .await
        .expect("the answer so far");
        assert_eq!(response.stop_reason, Some(StopReason::OutputLimit));
        assert!(
            matches!(&response.content[..], [ContentBlock::ToolUse { input, .. }] if *input == json!({})),
            "{:?}",
            response.content
        );
    }

    #[test]
    fn non_streaming_refusal_is_reported() {
        let body = json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
            "content": [],
            "stop_reason": "refusal",
            "stop_details": {"type": "refusal", "category": "cyber", "explanation": "Blocked."},
            "usage": {"input_tokens": 10, "output_tokens": 0}
        });
        let response: AnthropicResponse = serde_json::from_value(body).unwrap();
        let error = check_refusal(&response).expect_err("a refusal is an error");
        assert_eq!(
            error.to_string(),
            "The provider refused this request (cyber content policy): Blocked."
        );

        let body = json!({
            "id": "msg_2", "type": "message", "role": "assistant", "model": "claude-test",
            "content": [{"type": "text", "text": "Hi"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 1}
        });
        let response: AnthropicResponse = serde_json::from_value(body).unwrap();
        assert!(check_refusal(&response).is_ok());
    }

    #[test]
    fn non_streaming_responses_keep_server_tool_blocks() {
        let result = json!({
            "type": "tool_search_tool_search_result",
            "tool_references": [{"type": "tool_reference", "tool_name": "get_weather"}]
        });
        let response: AnthropicResponse = serde_json::from_value(json!({
            "content": [
                {"type": "server_tool_use", "id": "srvtoolu_1", "name": "tool_search_tool_regex",
                 "input": {"pattern": "weather"}},
                {"type": "tool_search_tool_result", "tool_use_id": "srvtoolu_1", "content": result},
                {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {}},
            ],
            "usage": {"input_tokens": 1, "output_tokens": 1}
        }))
        .unwrap();
        assert!(matches!(
            &response.content[0],
            ContentBlock::ServerToolUse { id, input, .. }
                if id == "srvtoolu_1" && input == &json!({"pattern": "weather"})
        ));
        assert!(matches!(
            &response.content[1],
            ContentBlock::ServerToolResult { result_type, content, .. }
                if result_type == "tool_search_tool_result" && content == &result
        ));
        assert!(matches!(&response.content[2], ContentBlock::ToolUse { .. }));
        // `tool_result` is the client's block, not a server tool's.
        assert!(!is_server_tool_result_type("tool_result"));
    }

    /// Test per-request cache marker placement (stateless): leading marker on
    /// the last message, trailing marker directly before the last assistant
    /// message — i.e. on the previous request's leading marker position.
    #[test]
    fn test_per_request_cache_markers() {
        let converter = DefaultMessageConverter::new();

        // Helper to count cache markers in messages
        fn count_message_cache_markers(result: &[AnthropicMessage]) -> Vec<usize> {
            result
                .iter()
                .enumerate()
                .filter_map(|(idx, msg)| {
                    msg.content
                        .iter()
                        .any(|block| block.cache_control.is_some())
                        .then_some(idx)
                })
                .collect()
        }

        // No history → no markers
        let result = converter.convert_messages_with_cache(vec![]);
        assert!(count_message_cache_markers(&result).is_empty());

        // User-only history → single marker on the last message
        let messages: Vec<Message> = (0..3)
            .map(|i| Message::new_user(format!("Message {i}")))
            .collect();
        let result = converter.convert_messages_with_cache(messages);
        assert_eq!(count_message_cache_markers(&result), vec![2]);

        // Growing conversation: each request's trailing marker must land on
        // the previous request's leading marker position
        let mut messages = vec![Message::new_user("u0")];
        let result = converter.convert_messages_with_cache(messages.clone());
        assert_eq!(count_message_cache_markers(&result), vec![0]);

        messages.push(Message::new_assistant("a1"));
        messages.push(Message::new_user("u2"));
        let result = converter.convert_messages_with_cache(messages.clone());
        assert_eq!(count_message_cache_markers(&result), vec![0, 2]);

        // Pending user message appended on top of the regular turn
        messages.push(Message::new_assistant("a3"));
        messages.push(Message::new_user("u4"));
        messages.push(Message::new_user("u5 (pending)"));
        let result = converter.convert_messages_with_cache(messages);
        assert_eq!(count_message_cache_markers(&result), vec![2, 5]);
    }

    /// Test that volatile messages cap the cacheable history prefix.
    #[test]
    fn test_cache_markers_stop_before_first_volatile_message() {
        let converter = DefaultMessageConverter::new();

        fn count_message_cache_markers(result: &[AnthropicMessage]) -> Vec<usize> {
            result
                .iter()
                .enumerate()
                .filter_map(|(idx, msg)| {
                    msg.content
                        .iter()
                        .any(|block| block.cache_control.is_some())
                        .then_some(idx)
                })
                .collect()
        }

        fn alternating_messages(count: usize) -> Vec<Message> {
            (0..count)
                .map(|i| {
                    if i % 2 == 0 {
                        Message::new_user(format!("u{i}"))
                    } else {
                        Message::new_assistant(format!("a{i}"))
                    }
                })
                .collect()
        }

        let mut messages = alternating_messages(18);
        messages[12].volatile = true;
        let result = converter.convert_messages_with_cache(messages);
        assert_eq!(
            count_message_cache_markers(&result),
            vec![10, 11],
            "First volatile at 12 caps markers to the 12-message stable prefix"
        );

        let mut messages = alternating_messages(18);
        messages[0].volatile = true;
        let result = converter.convert_messages_with_cache(messages);
        assert!(
            count_message_cache_markers(&result).is_empty(),
            "A fully volatile history should carry no cache markers"
        );
    }

    /// Test cache markers with tool interactions
    #[test]
    fn test_cache_markers_with_tools() {
        let converter = DefaultMessageConverter::new();

        // Helper to create tool use message
        fn create_tool_message(id: &str) -> Message {
            Message::new_assistant_content(vec![
                ContentBlock::new_text("Using tool"),
                ContentBlock::new_tool_use(id, "test_tool", json!({"param": "value"})),
            ])
        }

        // Helper to create tool result message
        fn create_tool_result(tool_id: &str, content: &str) -> Message {
            Message::new_user_content(vec![ContentBlock::new_tool_result(tool_id, content)])
        }

        // Test with 15 messages (should have cache markers at indices 9 and 14)
        let mut messages = Vec::new();
        for i in 0..5 {
            messages.push(Message::new_user(format!("Request {i}")));
            messages.push(create_tool_message(&format!("tool_{i}")));
            messages.push(create_tool_result(
                &format!("tool_{i}"),
                &format!("Result {i}"),
            ));
        }
        // Total: 15 messages

        let result = converter.convert_messages_with_cache(messages);

        // Leading marker on the last message (14), trailing marker directly
        // before the last assistant message (13) → index 12
        let mut cache_markers = Vec::new();
        for (idx, msg) in result.iter().enumerate() {
            if msg
                .content
                .iter()
                .any(|block| block.cache_control.is_some())
            {
                cache_markers.push(idx);
            }
        }
        assert_eq!(
            cache_markers,
            vec![12, 14],
            "15 messages should have cache markers at indices 12 and 14"
        );

        // Verify structured content is preserved
        assert_eq!(
            result[1].content.len(),
            2,
            "Tool message should have 2 blocks"
        );
        assert_eq!(result[1].content[0].block_type, "text");
        assert_eq!(result[1].content[1].block_type, "tool_use");

        assert_eq!(
            result[2].content.len(),
            1,
            "Tool result should have 1 block"
        );
        assert_eq!(result[2].content[0].block_type, "tool_result");
    }

    #[test]
    fn test_empty_thinking_blocks_are_dropped() {
        let converter = DefaultMessageConverter::new();

        let messages = vec![
            Message::new_user("Hello"),
            Message::new_assistant_content(vec![
                ContentBlock::new_thinking("", "sig"),
                ContentBlock::new_thinking("kept reasoning", "sig"),
                ContentBlock::new_text("Hi"),
            ]),
            Message::new_user("Again"),
            Message::new_assistant_content(vec![ContentBlock::new_thinking("", "")]),
            Message::new_user("Still there?"),
        ];

        let result = converter.convert_messages_with_cache(messages);

        assert_eq!(
            result.len(),
            4,
            "message with only empty thinking is dropped"
        );
        assert_eq!(result[1].content.len(), 2);
        assert_eq!(result[1].content[0].block_type, "thinking");
        assert_eq!(result[1].content[1].block_type, "text");
        assert_eq!(result[2].role, "user");
        assert_eq!(result[3].role, "user");
    }

    #[test]
    fn test_thinking_blocks_not_marked_for_cache_control() {
        let converter = DefaultMessageConverter::new();

        let mut messages: Vec<Message> = (0..4)
            .map(|i| Message::new_user(format!("Prelude {i}")))
            .collect();

        messages.push(Message::new_assistant_content(vec![
            ContentBlock::new_thinking("internal reasoning", "sig"),
            ContentBlock::new_text("Here is the result."),
        ]));

        let result = converter.convert_messages_with_cache(messages);

        let cached_message = &result[4];
        assert_eq!(cached_message.content.len(), 2);
        assert_eq!(cached_message.content[0].block_type, "thinking");
        assert!(cached_message.content[0].cache_control.is_none());
        assert_eq!(cached_message.content[1].block_type, "text");
        assert!(cached_message.content[1].cache_control.is_some());
        assert_eq!(
            cached_message
                .content
                .iter()
                .filter(|block| block.cache_control.is_some())
                .count(),
            1,
            "Only one content block should carry cache_control",
        );
    }

    /// Test that cache markers work across different message histories (agent-agnostic)
    #[test]
    fn test_agent_agnostic_cache_markers() {
        let converter = DefaultMessageConverter::new();

        // Create two different message histories with the same count (15)
        let messages_a: Vec<Message> = (0..15)
            .map(|i| {
                let content = format!("Message A{i}");
                if i % 2 == 0 {
                    Message::new_user(content)
                } else {
                    Message::new_assistant(content)
                }
            })
            .collect();

        let messages_b: Vec<Message> = (0..15)
            .map(|i| {
                let content = format!("Completely different B{i}");
                if i % 2 == 0 {
                    Message::new_user(content)
                } else {
                    Message::new_assistant(content)
                }
            })
            .collect();

        // Both should have identical cache marker placement (indices 12, 14)
        let result_a = converter.convert_messages_with_cache(messages_a);
        let result_b = converter.convert_messages_with_cache(messages_b);

        // Helper to extract marker positions
        let get_markers = |result: &[AnthropicMessage]| -> Vec<usize> {
            result
                .iter()
                .enumerate()
                .filter_map(|(idx, msg)| {
                    if msg
                        .content
                        .iter()
                        .any(|block| block.cache_control.is_some())
                    {
                        Some(idx)
                    } else {
                        None
                    }
                })
                .collect()
        };

        let markers_a = get_markers(&result_a);
        let markers_b = get_markers(&result_b);

        assert_eq!(
            markers_a,
            vec![12, 14],
            "Message set A should have markers at indices 12, 14"
        );
        assert_eq!(
            markers_b,
            vec![12, 14],
            "Message set B should have markers at indices 12, 14"
        );
        assert_eq!(
            markers_a, markers_b,
            "Both message sets should have identical marker placement"
        );

        // Test with different message counts to ensure it's truly stateless
        let messages_short: Vec<Message> = (0..7)
            .map(|i| Message::new_user(format!("Short {i}")))
            .collect();

        let result_short = converter.convert_messages_with_cache(messages_short);
        let markers_short = get_markers(&result_short);
        assert_eq!(
            markers_short,
            vec![6],
            "7 user-only messages should have a single marker on the last one"
        );
    }

    /// Sophisticated test that validates cache marker behavior with different message counts
    /// and tool interactions, demonstrating agent-agnostic stateless behavior
    #[test]
    fn test_sophisticated_cache_marker_injection() {
        let converter = DefaultMessageConverter::new();

        // Create a realistic conversation with mixed content types
        let mut messages = Vec::new();

        // Initial user request
        messages.push(Message::new_user("Help me analyze this data"));

        // Assistant response with tool use
        messages.push(Message::new_assistant_content(vec![
            ContentBlock::new_text("I'll help you analyze the data using the appropriate tools."),
            ContentBlock::new_tool_use(
                "analysis_tool_1",
                "data_analyzer",
                json!({"dataset": "user_data.csv", "analysis_type": "statistical"}),
            ),
        ]));

        // Tool result
        messages.push(Message::new_user_content(vec![
            ContentBlock::new_tool_result(
                "analysis_tool_1",
                "Analysis complete: Mean=45.2, StdDev=12.8, Outliers=3",
            ),
        ]));

        // Continue building conversation to 20+ messages
        for i in 1..=9 {
            messages.push(Message::new_user(format!("Follow up question {i}")));

            messages.push(Message::new_assistant_content(vec![
                ContentBlock::new_text(format!("Let me help with question {i}.")),
                ContentBlock::new_tool_use(
                    format!("tool_{i}"),
                    "helper_tool",
                    json!({"query": format!("query_{}", i), "context": "analysis"}),
                ),
            ]));

            messages.push(Message::new_user_content(vec![
                ContentBlock::new_tool_result(
                    format!("tool_{i}"),
                    format!("Tool result for query {i}"),
                ),
            ]));
        }

        // We now have 30 messages total (3 initial + 27 from loop)
        assert_eq!(
            messages.len(),
            30,
            "Should have 30 messages for comprehensive testing"
        );

        // Helper to extract cache marker positions
        let get_markers = |result: &[AnthropicMessage]| -> Vec<usize> {
            result
                .iter()
                .enumerate()
                .filter_map(|(idx, msg)| {
                    if msg
                        .content
                        .iter()
                        .any(|block| block.cache_control.is_some())
                    {
                        Some(idx)
                    } else {
                        None
                    }
                })
                .collect()
        };

        // Test with the full 30-message conversation: leading marker on the
        // last message (29), trailing before the last assistant message (28)
        let result30 = converter.convert_messages_with_cache(messages.clone());
        let markers30 = get_markers(&result30);
        assert_eq!(
            markers30,
            vec![27, 29],
            "30 messages: Should have cache markers at indices 27 and 29, found: {markers30:?}"
        );

        // Test different message counts to demonstrate stateless behavior
        // Simulate different agents calling with different conversation lengths

        // Agent 1: Short conversation (7 messages)
        let short_messages = messages[..7].to_vec();
        let result_short = converter.convert_messages_with_cache(short_messages);
        let markers_short = get_markers(&result_short);
        assert_eq!(
            markers_short,
            vec![3, 6],
            "7 messages should have markers at indices 3 and 6"
        );

        // Agent 2: Medium conversation (12 messages)
        let medium_messages = messages[..12].to_vec();
        let result_medium = converter.convert_messages_with_cache(medium_messages);
        let markers_medium = get_markers(&result_medium);
        assert_eq!(
            markers_medium,
            vec![9, 11],
            "12 messages should have markers at indices 9, 11"
        );

        // Agent 3: Long conversation (18 messages)
        let long_messages = messages[..18].to_vec();
        let result_long = converter.convert_messages_with_cache(long_messages);
        let markers_long = get_markers(&result_long);
        assert_eq!(
            markers_long,
            vec![15, 17],
            "18 messages should have markers at indices 15, 17"
        );

        // Agent 4: Very long conversation (25 messages)
        let very_long_messages = messages[..25].to_vec();
        let result_very_long = converter.convert_messages_with_cache(very_long_messages);
        let markers_very_long = get_markers(&result_very_long);
        assert_eq!(
            markers_very_long,
            vec![21, 24],
            "25 messages should have markers at indices 21, 24"
        );

        // Verify that cache markers are only placed on first content block of structured messages
        let structured_message = &result30[1]; // This should be an assistant message with tool use
        assert_eq!(
            structured_message.content.len(),
            2,
            "Assistant message should have 2 content blocks"
        );
        assert_eq!(structured_message.content[0].block_type, "text");
        assert_eq!(structured_message.content[1].block_type, "tool_use");

        // If this message has a cache marker, it should only be on the first block
        if let Some(marker_index) = structured_message
            .content
            .iter()
            .position(|block| block.cache_control.is_some())
        {
            assert_eq!(
                marker_index, 0,
                "Cache marker should only be on first eligible block"
            );
            assert!(
                structured_message
                    .content
                    .iter()
                    .enumerate()
                    .all(|(idx, block)| idx == marker_index || block.cache_control.is_none()),
                "Only a single content block should carry cache_control"
            );
        }

        // Verify tool result messages are properly formatted
        let tool_result_message = &result30[2]; // This should be a tool result message
        assert_eq!(
            tool_result_message.content.len(),
            1,
            "Tool result message should have 1 content block"
        );
        assert_eq!(tool_result_message.content[0].block_type, "tool_result");

        if let AnthropicBlockContent::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = &tool_result_message.content[0].content
        {
            assert_eq!(tool_use_id, "analysis_tool_1");
            assert!(content.contains("Analysis complete"));
            assert_eq!(*is_error, None);
        } else {
            panic!("Expected ToolResult content");
        }

        // Test with fake tool results (error case)
        let mut error_messages = messages.clone();
        error_messages.push(Message::new_user("Try something that might fail"));

        error_messages.push(Message::new_assistant_content(vec![
            ContentBlock::new_text("I'll try that operation."),
            ContentBlock::new_tool_use(
                "risky_tool",
                "risky_operation",
                json!({"operation": "dangerous_task", "safety": false}),
            ),
        ]));

        error_messages.push(Message::new_user_content(vec![
            ContentBlock::new_error_tool_result(
                "risky_tool",
                "ERROR: Operation failed due to safety constraints",
            ),
        ]));

        // Convert with error scenario
        let error_result = converter.convert_messages_with_cache(error_messages);

        // Find and verify the error tool result
        let error_tool_result = error_result
            .iter()
            .find(|msg| {
                msg.content.iter().any(|block| {
                    matches!(
                        block.content,
                        AnthropicBlockContent::ToolResult {
                            is_error: Some(true),
                            ..
                        }
                    )
                })
            })
            .expect("Should find error tool result message");

        let error_block = error_tool_result
            .content
            .iter()
            .find(|block| block.block_type == "tool_result")
            .expect("Should find tool_result block");

        if let AnthropicBlockContent::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = &error_block.content
        {
            assert_eq!(tool_use_id, "risky_tool");
            assert!(content.contains("ERROR"));
            assert_eq!(*is_error, Some(true));
        } else {
            panic!("Expected ToolResult content");
        }
    }
}
