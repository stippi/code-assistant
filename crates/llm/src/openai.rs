use crate::{
    ApiError, CallbackRef, LLMProvider, RateLimitHandler, StreamingCallback, StreamingChunk,
    responses::output::refusal_error, types::*, utils,
};
use anyhow::Result;
use async_trait::async_trait;
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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

/// Default request customizer for OpenAI API
pub struct DefaultRequestCustomizer;

impl RequestCustomizer for DefaultRequestCustomizer {
    fn customize_request(&self, _request: &mut serde_json::Value) -> Result<()> {
        Ok(())
    }

    fn get_additional_headers(&self) -> Vec<(String, String)> {
        vec![("Content-Type".to_string(), "application/json".to_string())]
    }

    fn customize_url(&self, base_url: &str, _streaming: bool) -> String {
        format!("{base_url}/chat/completions")
    }
}

#[derive(Debug, Serialize, Clone)]
struct OpenAIRequest {
    model: String,
    messages: Vec<OpenAIChatMessage>,
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
struct StreamOptions {
    include_usage: bool,
}

impl OpenAIRequest {
    fn into_streaming(mut self) -> Self {
        self.stream = Some(true);
        self.stream_options = Some(StreamOptions {
            include_usage: true,
        });
        self
    }

    fn into_non_streaming(mut self) -> Self {
        self.stream = None;
        self.stream_options = None;
        self
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct OpenAIChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<OpenAIToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct OpenAIToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: OpenAIFunction,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct OpenAIFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Deserialize)]
struct OpenAIResponse {
    choices: Vec<OpenAIChoice>,
    usage: OpenAIUsage,
}

#[derive(Debug, Deserialize)]
struct OpenAIChoice {
    message: OpenAIResponseMessage,
    /// `content_filter` when the provider's filter removed the answer.
    #[serde(default)]
    finish_reason: Option<String>,
}

/// The assistant message of a non-streamed response.
#[derive(Debug, Deserialize)]
struct OpenAIResponseMessage {
    #[serde(default)]
    content: Option<serde_json::Value>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAIToolCall>>,
    /// The model's explanation when it declined to answer.
    #[serde(default)]
    refusal: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAIStreamResponse {
    #[serde(default)]
    choices: Vec<OpenAIStreamChoice>,
    #[serde(default)]
    usage: Option<OpenAIUsage>,
    /// Sent in place of (OpenAI) or along with (OpenRouter) a chunk when the
    /// answer fails after it started.
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct OpenAIStreamChoice {
    delta: OpenAIDelta,
    #[serde(rename = "finish_reason")]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAIDelta {
    #[serde(default)]
    content: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAIToolCallDelta>>,
    /// Groq-style reasoning (with channel field)
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    /// Z.ai/DeepSeek-style reasoning content
    #[serde(default)]
    reasoning_content: Option<String>,
    /// A piece of the model's refusal text, when it declined to answer.
    #[serde(default)]
    refusal: Option<String>,
}

/// What a stream reported about why it stopped, beyond its content.
#[derive(Debug, Default)]
struct StreamStop {
    /// The refusal text, accumulated from `delta.refusal`.
    refusal: String,
    /// The last `finish_reason` of the first choice.
    finish_reason: Option<String>,
}

impl StreamStop {
    /// The refusal to report instead of `content`, if any.
    fn refusal(&self, content: &[ContentBlock]) -> Option<ProviderRefusal> {
        let refusal = Some(self.refusal.trim())
            .filter(|r| !r.is_empty())
            .map(str::to_string);
        refusal_error(content, refusal, self.finish_reason.as_deref())
    }
}

/// An `image_url` content part with the image inline.
fn image_part(media_type: &str, data: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "image_url",
        "image_url": {
            "url": format!("data:{media_type};base64,{data}")
        }
    })
}

/// The stop reason for the caller, from a Chat Completions
/// `finish_reason`
/// (https://developers.openai.com/api/reference/resources/chat).
fn stop_reason(finish_reason: Option<&str>) -> Option<StopReason> {
    Some(match finish_reason? {
        "stop" => StopReason::Finished,
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::OutputLimit,
        "content_filter" => StopReason::Refused,
        other => StopReason::Other(other.to_string()),
    })
}

#[derive(Debug, Deserialize, Clone)]
struct OpenAIToolCallDelta {
    #[allow(dead_code)]
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[allow(dead_code)]
    #[serde(rename = "type")]
    #[serde(default)]
    call_type: Option<String>,
    #[serde(default)]
    function: Option<OpenAIFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct OpenAIPromptTokensDetails {
    #[serde(default)]
    cached_tokens: u32,
    /// Tokens written to the prompt cache (OpenRouter).
    #[serde(default)]
    cache_write_tokens: u32,
}

#[derive(Debug, Deserialize)]
struct OpenAIUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    #[allow(dead_code)]
    total_tokens: u32,
    prompt_tokens_details: Option<OpenAIPromptTokensDetails>,
    /// What the request cost, as OpenRouter reports it (in its credits,
    /// which are US dollars); other providers send none.
    #[serde(default)]
    cost: Option<f64>,
}

impl OpenAIUsage {
    /// Convert to the provider-independent `Usage`; `prompt_tokens`
    /// includes the cached tokens.
    fn to_usage(&self) -> Usage {
        let (cache_read, cache_write) = self
            .prompt_tokens_details
            .as_ref()
            .map(|details| (details.cached_tokens, details.cache_write_tokens))
            .unwrap_or((0, 0));
        Usage {
            cost: self.cost,
            ..Usage::with_cache_in_input(
                self.prompt_tokens,
                self.completion_tokens,
                cache_read,
                cache_write,
            )
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
struct OpenAIFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// Rate limit information extracted from response headers
#[derive(Debug)]
struct OpenAIRateLimitInfo {
    requests_limit: Option<u32>,
    requests_remaining: Option<u32>,
    requests_reset: Option<Duration>,
    tokens_limit: Option<u32>,
    tokens_remaining: Option<u32>,
    tokens_reset: Option<Duration>,
}

impl RateLimitHandler for OpenAIRateLimitInfo {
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

        fn parse_duration(headers: &reqwest::header::HeaderMap, name: &str) -> Option<Duration> {
            headers.get(name).and_then(|h| h.to_str().ok()).map(|s| {
                // Parse OpenAI's duration format (e.g., "1s", "6m0s", "7.66s", "2m59.56s")
                let mut total_seconds = 0.0f64;
                let mut current_num = String::new();

                for c in s.chars() {
                    match c {
                        '0'..='9' | '.' => current_num.push(c),
                        'm' => {
                            if let Ok(mins) = current_num.parse::<f64>() {
                                total_seconds += mins * 60.0;
                            }
                            current_num.clear();
                        }
                        's' => {
                            if let Ok(secs) = current_num.parse::<f64>() {
                                total_seconds += secs;
                            }
                            current_num.clear();
                        }
                        _ => current_num.clear(),
                    }
                }
                Duration::from_secs_f64(total_seconds)
            })
        }

        Self {
            requests_limit: parse_header(headers, "x-ratelimit-limit-requests"),
            requests_remaining: parse_header(headers, "x-ratelimit-remaining-requests"),
            requests_reset: parse_duration(headers, "x-ratelimit-reset-requests"),
            tokens_limit: parse_header(headers, "x-ratelimit-limit-tokens"),
            tokens_remaining: parse_header(headers, "x-ratelimit-remaining-tokens"),
            tokens_reset: parse_duration(headers, "x-ratelimit-reset-tokens"),
        }
    }

    fn get_retry_delay(&self) -> Duration {
        // Take the longer of the two reset times if both are present
        let mut delay = Duration::from_secs(60); // Default to 60 seconds for token-per-minute limits

        if let Some(requests_reset) = self.requests_reset {
            delay = delay.max(requests_reset);
        }

        if let Some(tokens_reset) = self.tokens_reset {
            delay = delay.max(tokens_reset);
        }

        // Add a small buffer
        delay + Duration::from_secs(1)
    }

    fn log_status(&self) {
        debug!(
            "OpenAI Rate limits - Requests: {}/{} (reset in: {}s), Tokens: {}/{} (reset in: {}s)",
            self.requests_remaining
                .map_or("?".to_string(), |r| r.to_string()),
            self.requests_limit
                .map_or("?".to_string(), |l| l.to_string()),
            self.requests_reset.map_or(0, |d| d.as_secs()),
            self.tokens_remaining
                .map_or("?".to_string(), |r| r.to_string()),
            self.tokens_limit.map_or("?".to_string(), |l| l.to_string()),
            self.tokens_reset.map_or(0, |d| d.as_secs()),
        );
    }
}

pub struct OpenAIClient {
    client: Client,
    base_url: String,
    model: String,
    /// How often and how patiently failed requests are sent again.
    retry_policy: crate::RetryPolicy,
    model_temperatures: HashMap<String, f32>,
    model_top_ps: HashMap<String, f32>,
    // Customization points
    auth_provider: Box<dyn AuthProvider>,
    request_customizer: Box<dyn RequestCustomizer>,
    // Custom model configuration to merge into API requests
    custom_config: Option<serde_json::Value>,
}

impl OpenAIClient {
    pub fn default_base_url() -> String {
        "https://api.openai.com/v1".to_string()
    }

    pub fn new(api_key: String, model: String, base_url: String) -> Self {
        let model_temperatures = Self::default_temperatures();
        let model_top_ps = Self::default_top_ps();
        Self {
            client: utils::http_client(),
            base_url,
            model,
            retry_policy: crate::RetryPolicy::default(),
            model_temperatures,
            model_top_ps,
            auth_provider: Box::new(ApiKeyAuth::new(api_key)),
            request_customizer: Box::new(DefaultRequestCustomizer),
            custom_config: None,
        }
    }

    /// New constructor for customization
    pub fn with_customization(
        model: String,
        base_url: String,
        auth_provider: Box<dyn AuthProvider>,
        request_customizer: Box<dyn RequestCustomizer>,
    ) -> Self {
        let model_temperatures = Self::default_temperatures();
        let model_top_ps = Self::default_top_ps();
        Self {
            client: utils::http_client(),
            base_url,
            model,
            retry_policy: crate::RetryPolicy::default(),
            model_temperatures,
            model_top_ps,
            auth_provider,
            request_customizer,
            custom_config: None,
        }
    }

    /// Set custom model configuration to be merged into API requests
    pub fn with_custom_config(mut self, custom_config: serde_json::Value) -> Self {
        self.custom_config = Some(custom_config);
        self
    }

    fn get_url(&self, streaming: bool) -> String {
        self.request_customizer
            .customize_url(&self.base_url, streaming)
    }

    /// Returns default temperature mapping for known model IDs.
    fn default_temperatures() -> HashMap<String, f32> {
        let mut m = HashMap::new();
        m.insert("o3".to_string(), 0.7);
        m.insert("o4-mini".to_string(), 0.7);
        m.insert("moonshotai/kimi-k2-instruct".to_string(), 0.6);
        m.insert("qwen-3-coder-480b".to_string(), 0.7);
        // Add other model defaults as needed
        m
    }

    /// Returns the temperature for the current model, defaulting to 1.0 if not set.
    fn get_temperature(&self) -> f32 {
        self.model_temperatures
            .get(&self.model)
            .cloned()
            .unwrap_or(1.0)
    }

    /// Returns default temperature mapping for known model IDs.
    fn default_top_ps() -> HashMap<String, f32> {
        let mut m = HashMap::new();
        m.insert("qwen-3-coder-480b".to_string(), 0.8);
        // Add other model defaults as needed
        m
    }

    /// Returns the temperature for the current model, defaulting to 1.0 if not set.
    fn get_top_p(&self) -> Option<f32> {
        self.model_top_ps.get(&self.model).cloned()
    }

    pub(crate) fn convert_message(message: &Message) -> Vec<OpenAIChatMessage> {
        match &message.content {
            MessageContent::Text(text) => {
                vec![OpenAIChatMessage {
                    role: match message.role {
                        MessageRole::User => "user".to_string(),
                        MessageRole::Assistant => "assistant".to_string(),
                    },
                    content: Some(serde_json::json!(text)),
                    tool_calls: None,
                    tool_call_id: None,
                }]
            }
            MessageContent::Structured(blocks) => Self::convert_structured_content(message, blocks),
        }
    }

    fn convert_structured_content(
        message: &Message,
        blocks: &[ContentBlock],
    ) -> Vec<OpenAIChatMessage> {
        match message.role {
            MessageRole::Assistant => {
                // For Assistant: Collect all ToolUse in tool_calls, rest as content
                Self::convert_assistant_message(blocks)
            }
            MessageRole::User => {
                // For User: Separate messages for ToolResult (role="tool"), rest combined
                Self::convert_user_message(blocks)
            }
        }
    }

    fn convert_assistant_message(blocks: &[ContentBlock]) -> Vec<OpenAIChatMessage> {
        let mut content_parts = Vec::new();
        let mut tool_calls = Vec::new();
        let mut images = Vec::new();

        for block in blocks {
            match block {
                ContentBlock::Text { text, .. } => {
                    // Skip empty text blocks (can occur with some providers)
                    if !text.is_empty() {
                        content_parts.push(serde_json::json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }
                ContentBlock::Image {
                    media_type, data, ..
                } => {
                    images.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{};base64,{}", media_type, data)
                        }
                    }));
                }
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => {
                    tool_calls.push(OpenAIToolCall {
                        id: id.clone(),
                        call_type: "function".to_string(),
                        function: OpenAIFunction {
                            name: name.clone(),
                            arguments: tool_arguments_text(input),
                        },
                    });
                }
                // Empty reasoning is skipped like empty text
                ContentBlock::Thinking { thinking, .. } if !thinking.is_empty() => content_parts
                    .push(serde_json::json!({
                        "type": "text",
                        "text": thinking
                    })),
                ContentBlock::Thinking { .. } => {}
                ContentBlock::RedactedThinking { .. } => {
                    // Ignore redacted thinking blocks
                }
                // Tools another provider ran itself (Anthropic's tool search)
                ContentBlock::ServerToolUse { .. } | ContentBlock::ServerToolResult { .. } => {}
                _ => {
                    warn!(
                        "Unexpected content block type in assistant message: {:?}",
                        block
                    );
                }
            }
        }

        // Combine content parts and images
        let mut all_content = content_parts;
        all_content.extend(images);

        let content = if all_content.is_empty() {
            Some(serde_json::json!(""))
        } else if all_content.len() == 1
            && all_content[0].get("type") == Some(&serde_json::json!("text"))
        {
            // Single text content - use simple string format
            Some(serde_json::json!(
                all_content[0]["text"].as_str().unwrap_or("")
            ))
        } else {
            // Multiple content parts or images - use structured format
            Some(serde_json::json!(all_content))
        };

        vec![OpenAIChatMessage {
            role: "assistant".to_string(),
            content,
            tool_calls: if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
            tool_call_id: None,
        }]
    }

    fn convert_user_message(blocks: &[ContentBlock]) -> Vec<OpenAIChatMessage> {
        let mut messages = Vec::new();
        let mut current_content = Vec::new();
        let mut current_images = Vec::new();
        // Images of the tool results so far, sent once the `tool` messages
        // end
        let mut tool_images = Vec::new();

        for block in blocks {
            match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => {
                    // Add previous user content as separate message if any
                    if !current_content.is_empty() || !current_images.is_empty() {
                        messages.push(Self::create_user_content_message(
                            &current_content,
                            &current_images,
                        ));
                        current_content.clear();
                        current_images.clear();
                    }

                    // A "tool" message takes text only
                    let text = content.text_content();
                    let safe_content = if text.is_empty() {
                        "No output".to_string()
                    } else {
                        text.to_string()
                    };

                    messages.push(OpenAIChatMessage {
                        role: "tool".to_string(),
                        content: Some(serde_json::json!(safe_content)),
                        tool_calls: None,
                        tool_call_id: Some(tool_use_id.clone()),
                    });
                    if content.has_images() {
                        tool_images.push(serde_json::json!({
                            "type": "text",
                            "text": format!("The images of the result of tool call {tool_use_id}:")
                        }));
                        tool_images.extend(
                            content
                                .images()
                                .iter()
                                .map(|image| image_part(&image.media_type, &image.base64_data)),
                        );
                    }
                }
                other => {
                    Self::push_tool_images(&mut tool_images, &mut messages);
                    match other {
                        ContentBlock::Text { text, .. } => current_content.push(text.clone()),
                        ContentBlock::Image {
                            media_type, data, ..
                        } => current_images.push(image_part(media_type, data)),
                        ContentBlock::Thinking { thinking, .. } => {
                            current_content.push(thinking.clone())
                        }
                        ContentBlock::RedactedThinking { .. } => {
                            // Ignore redacted thinking blocks
                        }
                        _ => {
                            warn!("Unexpected content block type in user message: {:?}", other);
                        }
                    }
                }
            }
        }
        Self::push_tool_images(&mut tool_images, &mut messages);

        // Add remaining user content if any
        if !current_content.is_empty() || !current_images.is_empty() {
            messages.push(Self::create_user_content_message(
                &current_content,
                &current_images,
            ));
        }

        messages
    }

    /// Send the images of tool results in a user message of their own. The
    /// `tool` messages must follow the assistant message directly, so this
    /// comes after the last of them.
    fn push_tool_images(
        tool_images: &mut Vec<serde_json::Value>,
        messages: &mut Vec<OpenAIChatMessage>,
    ) {
        if tool_images.is_empty() {
            return;
        }
        messages.push(OpenAIChatMessage {
            role: "user".to_string(),
            content: Some(serde_json::Value::Array(std::mem::take(tool_images))),
            tool_calls: None,
            tool_call_id: None,
        });
    }

    fn create_user_content_message(
        text_parts: &[String],
        images: &[serde_json::Value],
    ) -> OpenAIChatMessage {
        let mut content_parts = Vec::new();

        // Add text content
        if !text_parts.is_empty() {
            content_parts.push(serde_json::json!({
                "type": "text",
                "text": text_parts.join("\n\n")
            }));
        }

        // Add images
        content_parts.extend(images.iter().cloned());

        let content = if content_parts.is_empty() {
            Some(serde_json::json!(""))
        } else if content_parts.len() == 1
            && content_parts[0].get("type") == Some(&serde_json::json!("text"))
        {
            // Single text content - use simple string format
            Some(serde_json::json!(
                content_parts[0]["text"].as_str().unwrap_or("")
            ))
        } else {
            // Multiple content parts or images - use structured format
            Some(serde_json::json!(content_parts))
        };

        OpenAIChatMessage {
            role: "user".to_string(),
            content,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    async fn send_with_retry(
        &self,
        request: &OpenAIRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        let policy = self.retry_policy;
        let mut attempts = 0;
        let output = utils::OutputTracker::default();
        let tracking_callback = streaming_callback.map(|cb| output.track(cb.as_ref()));

        loop {
            output.reset();
            let result = if let Some(callback) = &tracking_callback {
                self.try_send_request_streaming(request, callback).await
            } else {
                self.try_send_request(request).await
            };

            match result {
                Ok((response, rate_limits)) => {
                    rate_limits.log_status();
                    return Ok(response);
                }
                Err(e) => {
                    utils::retry_unless_streamed::<OpenAIRateLimitInfo>(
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

    async fn try_send_request(
        &self,
        request: &OpenAIRequest,
    ) -> Result<(LLMResponse, OpenAIRateLimitInfo)> {
        let mut request_json = serde_json::to_value(request.clone().into_non_streaming())?;

        // Apply custom model configuration if present
        if let Some(ref custom_config) = self.custom_config {
            request_json = crate::config_merge::merge_patch(request_json, custom_config.clone());
        }

        // Allow request customizer to modify the request
        self.request_customizer
            .customize_request(&mut request_json)?;

        // Get auth headers
        let auth_headers = self.auth_provider.get_auth_headers().await?;

        // Build request
        let mut request_builder = self.client.post(self.get_url(false));

        // Add auth headers
        for (key, value) in auth_headers {
            request_builder = request_builder.header(key, value);
        }

        // Add additional headers
        for (key, value) in self.request_customizer.get_additional_headers() {
            request_builder = request_builder.header(key, value);
        }

        let response = utils::send_request(request_builder.json(&request_json), false).await?;

        let response = utils::check_response_error::<OpenAIRateLimitInfo>(response).await?;
        let rate_limits = OpenAIRateLimitInfo::from_response(&response);

        let response_text = response
            .text()
            .await
            .map_err(|e| ApiError::NetworkError(e.to_string()))?;

        // Parse the successful response
        let openai_response: OpenAIResponse = serde_json::from_str(&response_text)
            .map_err(|e| ApiError::Unknown(format!("Failed to parse response: {e}")))?;

        Ok((convert_response(openai_response)?, rate_limits))
    }

    async fn try_send_request_streaming(
        &self,
        request: &OpenAIRequest,
        streaming_callback: CallbackRef<'_>,
    ) -> Result<(LLMResponse, OpenAIRateLimitInfo)> {
        let mut request_json = serde_json::to_value(request.clone().into_streaming())?;

        debug!("Sending streaming request: {}", request_json);

        // Apply custom model configuration if present
        if let Some(ref custom_config) = self.custom_config {
            request_json = crate::config_merge::merge_patch(request_json, custom_config.clone());
        }

        // Allow request customizer to modify the request
        self.request_customizer
            .customize_request(&mut request_json)?;

        // Get auth headers
        let auth_headers = self.auth_provider.get_auth_headers().await?;

        // Build request
        let mut request_builder = self.client.post(self.get_url(true));

        // Add auth headers
        for (key, value) in auth_headers {
            request_builder = request_builder.header(key, value);
        }

        // Add additional headers
        for (key, value) in self.request_customizer.get_additional_headers() {
            request_builder = request_builder.header(key, value);
        }

        let response = utils::send_request(request_builder.json(&request_json), true).await?;

        let response = utils::check_response_error::<OpenAIRateLimitInfo>(response).await?;
        let rate_limits = OpenAIRateLimitInfo::from_response(&response);

        let mut chunk_stream = crate::streaming::HttpChunkStream::new(response);
        let response = Self::process_chunk_stream(&mut chunk_stream, streaming_callback).await?;
        Ok((response, rate_limits))
    }

    /// Parse a Chat Completions SSE stream into a response, streaming its
    /// content to `streaming_callback`. Fails with `ProviderRefusal` when the
    /// model refused or the content filter stopped the answer and nothing
    /// usable came back.
    async fn process_chunk_stream(
        chunk_stream: &mut dyn crate::streaming::ChunkStream,
        streaming_callback: CallbackRef<'_>,
    ) -> Result<LLMResponse> {
        let mut content_blocks: Vec<ContentBlock> = Vec::new();
        let mut current_tool: Option<OpenAIToolCallDelta> = None;
        let mut stop = StreamStop::default();

        let mut usage = None;
        let mut stopped_by_callback = false;

        fn process_event(
            data: &str,
            content_blocks: &mut Vec<ContentBlock>,
            current_tool: &mut Option<OpenAIToolCallDelta>,
            callback: CallbackRef<'_>,
            usage: &mut Option<OpenAIUsage>,
            stop: &mut StreamStop,
        ) -> Result<()> {
            if let Ok(chunk_response) = serde_json::from_str::<OpenAIStreamResponse>(data) {
                debug!("Received stream event: '{}'", data);
                if let Some(error) = &chunk_response.error {
                    warn!("Stream error: {data}");
                    return Err(utils::stream_error(error).into());
                }

                if let Some(delta) = chunk_response.choices.first() {
                    // Shown only when nothing else was answered; see
                    // `StreamStop::refusal`.
                    if let Some(refusal) = &delta.delta.refusal {
                        stop.refusal.push_str(refusal);
                    }
                    // Handle reasoning_content streaming (Z.ai/DeepSeek-style)
                    if let Some(reasoning) = &delta.delta.reasoning_content
                        && !reasoning.is_empty()
                    {
                        // Add or extend thinking block
                        if let Some(ContentBlock::Thinking { thinking, .. }) =
                            content_blocks.last_mut()
                        {
                            thinking.push_str(reasoning);
                        } else {
                            content_blocks.push(ContentBlock::Thinking {
                                thinking: reasoning.clone(),
                                signature: String::new(),
                                start_time: Some(std::time::SystemTime::now()),
                                end_time: None,
                            });
                        }
                        callback(&StreamingChunk::Thinking(reasoning.clone()))?;
                    }

                    // Handle reasoning/thinking streaming (Groq-specific with channel)
                    if let Some(reasoning) = &delta.delta.reasoning {
                        // Check if this is analysis channel (thinking content)
                        if delta.delta.channel.as_deref() == Some("analysis") {
                            // Add or extend thinking block
                            if let Some(ContentBlock::Thinking { thinking, .. }) =
                                content_blocks.last_mut()
                            {
                                thinking.push_str(reasoning);
                            } else {
                                content_blocks.push(ContentBlock::Thinking {
                                    thinking: reasoning.clone(),
                                    signature: String::new(),
                                    start_time: Some(std::time::SystemTime::now()),
                                    end_time: None,
                                });
                            }
                            callback(&StreamingChunk::Thinking(reasoning.clone()))?;
                        } else {
                            // Treat as regular content if not analysis channel
                            if let Some(ContentBlock::Text { text, .. }) = content_blocks.last_mut()
                            {
                                text.push_str(reasoning);
                            } else {
                                content_blocks.push(ContentBlock::Text {
                                    text: reasoning.clone(),
                                    phase: None,
                                    start_time: Some(std::time::SystemTime::now()),
                                    end_time: None,
                                });
                            }
                            callback(&StreamingChunk::Text(reasoning.clone()))?;
                        }
                    }

                    // Handle content streaming
                    if let Some(content) = &delta.delta.content {
                        // Skip empty content (some providers send empty content with finish_reason)
                        if !content.is_empty() {
                            // Add or extend text block
                            if let Some(ContentBlock::Text { text, .. }) = content_blocks.last_mut()
                            {
                                text.push_str(content);
                            } else {
                                content_blocks.push(ContentBlock::Text {
                                    text: content.clone(),
                                    phase: None,
                                    start_time: Some(std::time::SystemTime::now()),
                                    end_time: None,
                                });
                            }
                            callback(&StreamingChunk::Text(content.clone()))?;
                        }
                    }

                    // Handle tool calls
                    if let Some(tool_calls) = &delta.delta.tool_calls {
                        for tool_call in tool_calls {
                            if let Some(function) = &tool_call.function {
                                if tool_call.id.is_some() {
                                    // New tool call - complete previous one if exists
                                    if let Some(_prev_tool) = current_tool.take() {
                                        // Complete the previous tool block
                                        if let Some(ContentBlock::ToolUse { end_time, .. }) =
                                            content_blocks.last_mut()
                                        {
                                            *end_time = Some(std::time::SystemTime::now());
                                        }
                                    }

                                    // Create new tool block immediately
                                    let tool_id = tool_call.id.clone().unwrap_or_default();
                                    let tool_name = function.name.clone().unwrap_or_default();

                                    content_blocks.push(ContentBlock::ToolUse {
                                        id: tool_id.clone(),
                                        name: tool_name.clone(),
                                        input: serde_json::Value::Object(serde_json::Map::new()),
                                        thought_signature: None,
                                        start_time: Some(std::time::SystemTime::now()),
                                        end_time: None,
                                    });

                                    // Store the new tool call for argument updates
                                    *current_tool = Some(tool_call.clone());

                                    // If this tool call has complete arguments (Groq style), stream them immediately
                                    if let Some(args) = &function.arguments
                                        && !args.is_empty()
                                    {
                                        // Update the tool block with complete arguments
                                        if let Some(ContentBlock::ToolUse { input, .. }) =
                                            content_blocks.last_mut()
                                        {
                                            *input =
                                                serde_json::from_str(args).unwrap_or_else(|_| {
                                                    serde_json::Value::String(args.clone())
                                                });
                                        }

                                        callback(&StreamingChunk::InputJson {
                                            content: args.clone(),
                                            tool_name: Some(tool_name),
                                            tool_id: Some(tool_id),
                                        })?;
                                    }
                                } else if let Some(curr_tool) = current_tool {
                                    // Update existing tool (incremental OpenAI style)
                                    if let Some(args) = &function.arguments
                                        && let Some(ref mut curr_func) = curr_tool.function
                                    {
                                        // Store previous arguments for diffing
                                        let prev_args = curr_func
                                            .arguments
                                            .as_ref()
                                            .unwrap_or(&String::new())
                                            .clone();

                                        // Update arguments
                                        curr_func.arguments = Some(prev_args.clone() + args);

                                        // Try to parse the accumulated arguments as JSON
                                        // Only update the tool block if it's valid JSON
                                        if let Some(ContentBlock::ToolUse { input, .. }) =
                                            content_blocks.last_mut()
                                        {
                                            let full_args = &curr_func.arguments.as_ref().unwrap();
                                            if let Ok(parsed_json) = serde_json::from_str(full_args)
                                            {
                                                *input = parsed_json;
                                            }
                                            // If JSON is invalid, keep the previous valid state
                                            // Don't update input with partial/invalid JSON
                                        }

                                        // Stream the JSON input to the callback
                                        callback(&StreamingChunk::InputJson {
                                            content: args.clone(),
                                            tool_name: curr_tool
                                                .function
                                                .as_ref()
                                                .and_then(|f| f.name.clone()),
                                            tool_id: curr_tool.id.clone(),
                                        })?;
                                    }
                                }
                            }
                        }
                    }

                    // Handle completion
                    if let Some(reason) = &delta.finish_reason {
                        stop.finish_reason = Some(reason.clone());
                        let now = std::time::SystemTime::now();

                        // Complete any active tool
                        if current_tool.take().is_some()
                            && let Some(ContentBlock::ToolUse { end_time, .. }) =
                                content_blocks.last_mut()
                        {
                            *end_time = Some(now);
                        }

                        // Complete any active text/thinking block
                        match content_blocks.last_mut() {
                            Some(ContentBlock::Text { end_time, .. })
                            | Some(ContentBlock::Thinking { end_time, .. }) => {
                                *end_time = Some(now);
                            }
                            _ => {}
                        }
                    }
                }
                // Capture usage data from final chunk
                if let Some(chunk_usage) = chunk_response.usage {
                    *usage = Some(chunk_usage);
                }
            } else {
                warn!("Failed to parse stream event: '{}'", data);
            }
            Ok(())
        }

        let mut reader = crate::streaming::SseReader::new(chunk_stream);
        while let Some(data) = reader.next_data().await? {
            match process_event(
                &data,
                &mut content_blocks,
                &mut current_tool,
                streaming_callback,
                &mut usage,
                &mut stop,
            ) {
                Ok(()) => {}
                Err(e) if crate::is_stop_streaming(&e) => {
                    debug!("Stopping the stream early ({e:#})");
                    stopped_by_callback = true;
                    break;
                }
                Err(e) => return Err(e),
            }
        }

        // A refused or filtered answer can end without content; report why
        // instead of an empty answer.
        if let Some(refusal) = stop.refusal(&content_blocks) {
            return Err(refusal.into());
        }

        // Send StreamingComplete to indicate streaming has finished
        streaming_callback(&StreamingChunk::StreamingComplete)?;

        Ok(LLMResponse {
            content: content_blocks,
            usage: usage.map(|u| u.to_usage()).unwrap_or_default(),
            rate_limit_info: None,
            stop_reason: if stopped_by_callback {
                Some(StopReason::StoppedByCallback)
            } else {
                stop_reason(stop.finish_reason.as_deref())
            },
        })
    }
}

/// Convert a non-streamed Chat Completions response into an `LLMResponse`.
/// Fails with `ProviderRefusal` when the model refused or the content filter
/// stopped the answer and nothing usable came back, as the streaming path
/// does.
fn convert_response(response: OpenAIResponse) -> Result<LLMResponse> {
    let choice = response
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| ApiError::Unknown("Response has no choices".to_string()))?;
    let mut blocks = Vec::new();

    if let Some(text) = choice.message.content.as_ref().and_then(|c| c.as_str())
        && !text.is_empty()
    {
        blocks.push(ContentBlock::Text {
            text: text.to_string(),
            phase: None,
            start_time: None,
            end_time: None,
        });
    }

    let stop_reason = stop_reason(choice.finish_reason.as_deref());
    for call in choice.message.tool_calls.unwrap_or_default() {
        let input = match serde_json::from_str(&call.function.arguments) {
            Ok(input) => input,
            // Arguments cut off at the limit: the call is kept, without
            // input, so the caller can tell the model it was cut off.
            Err(_) if stop_reason.as_ref().is_some_and(StopReason::is_cut_off) => {
                serde_json::Value::Object(serde_json::Map::new())
            }
            Err(e) => {
                return Err(
                    ApiError::Unknown(format!("Failed to parse tool arguments: {e}")).into(),
                );
            }
        };
        blocks.push(ContentBlock::ToolUse {
            id: call.id,
            name: call.function.name,
            input,
            thought_signature: None,
            start_time: None,
            end_time: None,
        });
    }

    let refusal = choice.message.refusal.filter(|r| !r.trim().is_empty());
    if let Some(refusal) = refusal_error(&blocks, refusal, choice.finish_reason.as_deref()) {
        return Err(refusal.into());
    }

    Ok(LLMResponse {
        content: blocks,
        usage: response.usage.to_usage(),
        rate_limit_info: None,
        stop_reason,
    })
}

#[async_trait]
impl LLMProvider for OpenAIClient {
    fn set_retry_policy(&mut self, policy: crate::RetryPolicy) {
        self.retry_policy = policy;
    }

    async fn send_message(
        &mut self,
        request: LLMRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        let mut messages: Vec<OpenAIChatMessage> = Vec::new();

        // Add system message
        messages.push(OpenAIChatMessage {
            role: "system".to_string(),
            content: Some(serde_json::json!(request.system_prompt)),
            tool_calls: None,
            tool_call_id: None,
        });

        // Add conversation messages
        for message in &request.messages {
            messages.extend(Self::convert_message(message));
        }

        let tools: Option<Vec<serde_json::Value>> = request
            .tools
            .filter(|tools| !tools.is_empty())
            .map(|tools| {
                tools
                    .into_iter()
                    .map(|tool| {
                        serde_json::json!({
                            "type": "function",
                            "function": {
                                "name": tool.name,
                                "description": tool.description,
                                "parameters": tool.parameters
                            }
                        })
                    })
                    .collect()
            });

        let openai_request = OpenAIRequest {
            model: self.model.clone(),
            messages,
            temperature: self.get_temperature(),
            top_p: self.get_top_p(),
            stream: None,
            stream_options: None,
            prompt_cache_key: Some(crate::prompt_caching::prompt_cache_key(&request.session_id)),
            // The API rejects a tool choice for a request without tools.
            tool_choice: tools.as_ref().map(|_| serde_json::json!("auto")),
            tools,
        };

        let request_start = std::time::SystemTime::now();
        let mut response = self
            .send_with_retry(&openai_request, streaming_callback)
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
    use crate::StreamingChunk;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    /// Stream the given SSE `data:` payloads through the Chat Completions
    /// parser.
    async fn stream_events(events: &[serde_json::Value]) -> Result<LLMResponse> {
        let chunks = events
            .iter()
            .map(|event| crate::recording::RecordedChunk {
                data: format!("data: {event}\n"),
                timestamp_ms: 0,
            })
            .collect();
        let mut stream = crate::streaming::PlaybackChunkStream::new(chunks, true);
        let callback: StreamingCallback = Box::new(|_| Ok(()));
        OpenAIClient::process_chunk_stream(&mut stream, &callback).await
    }

    fn chunk(delta: serde_json::Value, finish_reason: Option<&str>) -> serde_json::Value {
        json!({
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
        })
    }

    fn refusal_message(result: Result<LLMResponse>) -> String {
        let error = result.expect_err("a refused response must fail the turn");
        assert!(error.is::<ProviderRefusal>(), "{error:#}");
        error.to_string()
    }

    fn text_of(response: &LLMResponse) -> String {
        response
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// OpenAI streams a refusal as `delta.refusal` pieces instead of
    /// `delta.content`.
    #[tokio::test]
    async fn streamed_refusal_is_reported_with_its_text() {
        let message = refusal_message(
            stream_events(&[
                chunk(json!({"role": "assistant", "refusal": ""}), None),
                chunk(json!({"refusal": "I'm sorry, I can't "}), None),
                chunk(json!({"refusal": "help with that."}), None),
                chunk(json!({}), Some("stop")),
            ])
            .await,
        );
        assert_eq!(
            message,
            "The provider refused this request: I'm sorry, I can't help with that."
        );
    }

    /// Azure OpenAI (also behind AI Core) and OpenRouter end a filtered
    /// answer with `finish_reason: "content_filter"`.
    #[tokio::test]
    async fn streamed_content_filter_without_content_is_reported() {
        let message = refusal_message(
            stream_events(&[
                chunk(json!({"role": "assistant", "content": ""}), None),
                chunk(json!({}), Some("content_filter")),
            ])
            .await,
        );
        assert!(message.contains("content filter"), "{message}");
    }

    #[tokio::test]
    async fn streamed_normal_answer_is_unaffected() -> Result<()> {
        let response = stream_events(&[
            chunk(json!({"role": "assistant", "content": "Hello"}), None),
            chunk(json!({"content": " world"}), None),
            chunk(json!({}), Some("stop")),
        ])
        .await?;
        assert_eq!(text_of(&response), "Hello world");
        Ok(())
    }

    /// A filter that stops the answer after some text keeps that text, as
    /// for the other providers.
    #[tokio::test]
    async fn streamed_filter_after_partial_answer_keeps_the_answer() -> Result<()> {
        let response = stream_events(&[
            chunk(json!({"content": "Partial"}), None),
            chunk(json!({}), Some("content_filter")),
        ])
        .await?;
        assert_eq!(text_of(&response), "Partial");
        Ok(())
    }

    /// Chat Completions finish reasons, from
    /// https://developers.openai.com/api/reference/resources/chat.
    #[test]
    fn finish_reasons_are_mapped() {
        assert_eq!(stop_reason(Some("stop")), Some(StopReason::Finished));
        assert_eq!(stop_reason(Some("tool_calls")), Some(StopReason::ToolUse));
        assert_eq!(
            stop_reason(Some("function_call")),
            Some(StopReason::ToolUse)
        );
        assert_eq!(stop_reason(Some("length")), Some(StopReason::OutputLimit));
        assert_eq!(
            stop_reason(Some("content_filter")),
            Some(StopReason::Refused)
        );
        assert_eq!(
            stop_reason(Some("eos")),
            Some(StopReason::Other("eos".into()))
        );
        assert_eq!(stop_reason(None), None);
    }

    /// A non-streamed tool call whose arguments were cut off at the limit
    /// stays in the answer, without input, instead of failing the request.
    #[test]
    fn non_streamed_tool_call_cut_off_at_the_limit_is_kept() -> Result<()> {
        let message = json!({"role": "assistant", "tool_calls": [{"id": "call_1",
            "type": "function",
            "function": {"name": "write_file", "arguments": "{\"path\": \"a.txt\", \"cont"}}]});
        let response = convert(message.clone(), "length")?;
        assert_eq!(response.stop_reason, Some(StopReason::OutputLimit));
        assert!(
            matches!(&response.content[..], [ContentBlock::ToolUse { input, .. }] if *input == json!({})),
            "{:?}",
            response.content
        );
        assert!(convert(message, "tool_calls").is_err());
        Ok(())
    }

    fn convert(message: serde_json::Value, finish_reason: &str) -> Result<LLMResponse> {
        let body = json!({
            "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
        });
        convert_response(serde_json::from_value(body)?)
    }

    #[test]
    fn non_streaming_refusal_is_reported() {
        let message = refusal_message(convert(
            json!({"role": "assistant", "content": null, "refusal": "I can't help with that."}),
            "stop",
        ));
        assert_eq!(
            message,
            "The provider refused this request: I can't help with that."
        );
    }

    #[test]
    fn non_streaming_content_filter_is_reported() {
        let message = refusal_message(convert(
            json!({"role": "assistant", "content": null}),
            "content_filter",
        ));
        assert!(message.contains("content filter"), "{message}");
    }

    #[test]
    fn non_streaming_normal_and_length_limited_answers_are_unaffected() -> Result<()> {
        let response = convert(json!({"role": "assistant", "content": "Hi"}), "stop")?;
        assert_eq!(text_of(&response), "Hi");
        assert_eq!(response.usage.input_tokens, 10);

        // Running out of tokens is not a refusal; the agent handles the
        // empty answer as before.
        let response = convert(json!({"role": "assistant", "content": ""}), "length")?;
        assert!(response.content.is_empty());
        Ok(())
    }

    /// `prompt_tokens` includes `prompt_tokens_details.cached_tokens`;
    /// `Usage` counts the cached part only once, as cache reads.
    fn cached_usage() -> serde_json::Value {
        json!({"prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105,
            "prompt_tokens_details": {"cached_tokens": 80}})
    }

    fn assert_cached_usage(usage: &Usage) {
        assert_eq!(
            usage,
            &Usage {
                input_tokens: 20,
                output_tokens: 5,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 80,
                cost: None,
            }
        );
    }

    /// OpenRouter adds the request's cost and its cache writes.
    #[tokio::test]
    async fn the_cost_openrouter_reports_is_kept() -> Result<()> {
        let usage = json!({"prompt_tokens": 194, "completion_tokens": 2, "total_tokens": 196,
            "cost": 0.95, "cost_details": {"upstream_inference_cost": null},
            "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 100, "audio_tokens": 0}});
        let response = stream_events(&[
            chunk(json!({"role": "assistant", "content": "Hi"}), Some("stop")),
            json!({"object": "chat.completion.chunk", "choices": [], "usage": usage}),
        ])
        .await?;
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 94,
                output_tokens: 2,
                cache_creation_input_tokens: 100,
                cache_read_input_tokens: 0,
                cost: Some(0.95),
            }
        );
        Ok(())
    }

    #[test]
    fn non_streaming_cached_tokens_are_counted_once() -> Result<()> {
        let body = json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hi"},
                "finish_reason": "stop"}],
            "usage": cached_usage()
        });
        assert_cached_usage(&convert_response(serde_json::from_value(body)?)?.usage);
        Ok(())
    }

    #[tokio::test]
    async fn streamed_cached_tokens_are_counted_once() -> Result<()> {
        let response = stream_events(&[
            chunk(json!({"role": "assistant", "content": "Hi"}), None),
            chunk(json!({}), Some("stop")),
            json!({"object": "chat.completion.chunk", "choices": [], "usage": cached_usage()}),
        ])
        .await?;
        assert_cached_usage(&response.usage);
        Ok(())
    }

    #[test]
    fn test_groq_reasoning_parsing() {
        // Test that we can parse Groq's reasoning field correctly
        let json_data = r#"
        {
            "id": "chatcmpl-e72401da-d422-4f38-9818-9b20b9411669",
            "object": "chat.completion.chunk",
            "created": 1754471438,
            "model": "openai/gpt-oss-120b",
            "system_fingerprint": "fp_dee443f41b",
            "choices": [
                {
                    "index": 0,
                    "delta": {
                        "reasoning": " The",
                        "channel": "analysis"
                    },
                    "logprobs": null,
                    "finish_reason": null
                }
            ]
        }
        "#;

        let parsed: OpenAIStreamResponse = serde_json::from_str(json_data).unwrap();

        assert_eq!(parsed.choices.len(), 1);
        let choice = &parsed.choices[0];
        assert_eq!(choice.delta.reasoning, Some(" The".to_string()));
        assert_eq!(choice.delta.channel, Some("analysis".to_string()));
    }

    #[test]
    fn test_reasoning_callback_logic() {
        // Test that reasoning content with "analysis" channel triggers Thinking callback
        let captured_chunks: Arc<Mutex<Vec<StreamingChunk>>> = Arc::new(Mutex::new(Vec::new()));
        let chunks_clone = captured_chunks.clone();

        let callback = Box::new(move |chunk: &StreamingChunk| -> anyhow::Result<()> {
            chunks_clone.lock().unwrap().push(chunk.clone());
            Ok(())
        });

        // Simulate the callback logic
        let reasoning_content = "This is reasoning content".to_string();
        let channel = Some("analysis".to_string());

        // This simulates the logic from the streaming function
        if channel.as_deref() == Some("analysis") {
            callback(&StreamingChunk::Thinking(reasoning_content.clone())).unwrap();
        }

        let chunks = captured_chunks.lock().unwrap();
        assert_eq!(chunks.len(), 1);

        match &chunks[0] {
            StreamingChunk::Thinking(content) => {
                assert_eq!(content, &reasoning_content);
            }
            _ => panic!("Expected Thinking chunk"),
        }
    }

    #[test]
    fn test_reasoning_without_analysis_channel() {
        // Test that reasoning content without "analysis" channel is treated as regular text
        let captured_chunks: Arc<Mutex<Vec<StreamingChunk>>> = Arc::new(Mutex::new(Vec::new()));
        let chunks_clone = captured_chunks.clone();

        let callback = Box::new(move |chunk: &StreamingChunk| -> anyhow::Result<()> {
            chunks_clone.lock().unwrap().push(chunk.clone());
            Ok(())
        });

        let reasoning_content = "This is regular reasoning".to_string();
        let channel = Some("regular".to_string()); // Not "analysis"

        // This simulates the logic from the streaming function
        if channel.as_deref() == Some("analysis") {
            callback(&StreamingChunk::Thinking(reasoning_content.clone())).unwrap();
        } else {
            callback(&StreamingChunk::Text(reasoning_content.clone())).unwrap();
        }

        let chunks = captured_chunks.lock().unwrap();
        assert_eq!(chunks.len(), 1);

        match &chunks[0] {
            StreamingChunk::Text(content) => {
                assert_eq!(content, &reasoning_content);
            }
            _ => panic!("Expected Text chunk"),
        }
    }

    #[test]
    fn test_groq_complete_tool_call_parsing() {
        // Test that we can parse Groq's complete tool call format correctly
        let json_data = r#"
        {
            "id": "chatcmpl-4731d47a-97f6-438e-ad47-9825cde4cf2d",
            "object": "chat.completion.chunk",
            "created": 1754472775,
            "model": "openai/gpt-oss-120b",
            "system_fingerprint": "fp_dee443f41b",
            "choices": [
                {
                    "index": 0,
                    "delta": {
                        "tool_calls": [
                            {
                                "id": "fc_6f0724b4-fe14-42f9-a84a-0e340c6ec4eb",
                                "type": "function",
                                "function": {
                                    "name": "name_session",
                                    "arguments": "{\"name\":\"code quality review\"}"
                                },
                                "index": 0
                            }
                        ]
                    },
                    "logprobs": null,
                    "finish_reason": null
                }
            ]
        }
        "#;

        let parsed: OpenAIStreamResponse = serde_json::from_str(json_data).unwrap();

        assert_eq!(parsed.choices.len(), 1);
        let choice = &parsed.choices[0];
        assert!(choice.delta.tool_calls.is_some());

        let tool_calls = choice.delta.tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls.len(), 1);

        let tool_call = &tool_calls[0];
        assert_eq!(
            tool_call.id,
            Some("fc_6f0724b4-fe14-42f9-a84a-0e340c6ec4eb".to_string())
        );

        let function = tool_call.function.as_ref().unwrap();
        assert_eq!(function.name, Some("name_session".to_string()));
        assert_eq!(
            function.arguments,
            Some("{\"name\":\"code quality review\"}".to_string())
        );
    }

    #[test]
    fn test_complete_tool_call_streaming() {
        // Test that complete tool calls (Groq style) trigger InputJson callbacks
        let captured_chunks: Arc<Mutex<Vec<StreamingChunk>>> = Arc::new(Mutex::new(Vec::new()));
        let chunks_clone = captured_chunks.clone();

        let callback = Box::new(move |chunk: &StreamingChunk| -> anyhow::Result<()> {
            chunks_clone.lock().unwrap().push(chunk.clone());
            Ok(())
        });

        // Simulate a complete tool call like Groq sends
        let tool_call = OpenAIToolCallDelta {
            index: 0,
            id: Some("test_tool_id".to_string()),
            call_type: Some("function".to_string()),
            function: Some(OpenAIFunctionDelta {
                name: Some("test_function".to_string()),
                arguments: Some("{\"param\": \"value\"}".to_string()),
            }),
        };

        // This simulates the logic for a new tool call with complete arguments
        if tool_call.id.is_some()
            && let Some(function) = &tool_call.function
            && let Some(args) = &function.arguments
            && !args.is_empty()
        {
            callback(&StreamingChunk::InputJson {
                content: args.clone(),
                tool_name: function.name.clone(),
                tool_id: tool_call.id.clone(),
            })
            .unwrap();
        }

        let chunks = captured_chunks.lock().unwrap();
        assert_eq!(chunks.len(), 1);

        match &chunks[0] {
            StreamingChunk::InputJson {
                content,
                tool_name,
                tool_id,
            } => {
                assert_eq!(content, "{\"param\": \"value\"}");
                assert_eq!(tool_name, &Some("test_function".to_string()));
                assert_eq!(tool_id, &Some("test_tool_id".to_string()));
            }
            _ => panic!("Expected InputJson chunk, got: {:?}", chunks[0]),
        }
    }

    #[test]
    fn test_cached_tokens_parsing() {
        // Test JSON response with prompt_tokens_details containing cached_tokens
        let json_response = r#"
        {
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "Hello there!"
                    }
                }
            ],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 50,
                "total_tokens": 150,
                "prompt_tokens_details": {
                    "cached_tokens": 25
                }
            }
        }"#;

        let openai_response: OpenAIResponse = serde_json::from_str(json_response).unwrap();

        assert_eq!(openai_response.usage.prompt_tokens, 100);
        assert_eq!(openai_response.usage.completion_tokens, 50);
        assert_eq!(openai_response.usage.total_tokens, 150);
        assert!(openai_response.usage.prompt_tokens_details.is_some());
        assert_eq!(
            openai_response
                .usage
                .prompt_tokens_details
                .unwrap()
                .cached_tokens,
            25
        );

        // Test JSON response without prompt_tokens_details (backward compatibility)
        let json_response_no_details = r#"
        {
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "Hello there!"
                    }
                }
            ],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 50,
                "total_tokens": 150
            }
        }"#;

        let openai_response_no_details: OpenAIResponse =
            serde_json::from_str(json_response_no_details).unwrap();

        assert_eq!(openai_response_no_details.usage.prompt_tokens, 100);
        assert_eq!(openai_response_no_details.usage.completion_tokens, 50);
        assert_eq!(openai_response_no_details.usage.total_tokens, 150);
        assert!(
            openai_response_no_details
                .usage
                .prompt_tokens_details
                .is_none()
        );
    }
}
