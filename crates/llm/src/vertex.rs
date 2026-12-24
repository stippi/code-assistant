use crate::{
    ApiError, CallbackRef, LLMProvider, RateLimitHandler, StreamingCallback, StreamingChunk,
    recording::APIRecorder,
    streaming::{Recorded, SseReader},
    types::*,
    utils,
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::{Duration, SystemTime};
use tracing::{debug, trace, warn};

// ============================================================================
// Customization Traits
// ============================================================================

/// Trait for providing authentication for Vertex API requests
#[async_trait]
pub trait AuthProvider: Send + Sync {
    /// Get authentication to apply to the request.
    /// Returns either query parameters or headers (or both).
    async fn get_auth(&self) -> Result<VertexAuth>;
}

/// Authentication configuration for Vertex API
pub struct VertexAuth {
    /// Query parameters to add to the URL (e.g., `key=...`)
    pub query_params: Vec<(String, String)>,
    /// Headers to add to the request (e.g., `Authorization: Bearer ...`)
    pub headers: Vec<(String, String)>,
}

/// Trait for customizing Vertex API requests
pub trait RequestCustomizer: Send + Sync {
    /// Customize the request JSON before sending
    fn customize_request(&self, request: &mut serde_json::Value) -> Result<()>;
    /// Get additional headers to include in requests
    fn get_additional_headers(&self) -> Vec<(String, String)>;
    /// Customize the URL for a request
    fn customize_url(&self, base_url: &str, model: &str, streaming: bool) -> String;
}

// ============================================================================
// Default Implementations
// ============================================================================

/// Default API key authentication provider (uses query parameter)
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
    async fn get_auth(&self) -> Result<VertexAuth> {
        Ok(VertexAuth {
            query_params: vec![("key".to_string(), self.api_key.clone())],
            headers: vec![],
        })
    }
}

/// Bearer token authentication provider (sends `Authorization: Bearer <token>` header)
///
/// Used for endpoints or proxies that require the key in an `Authorization`
/// header rather than the `?key=` query parameter used by [`ApiKeyAuth`].
pub struct BearerTokenAuth {
    api_key: String,
}

impl BearerTokenAuth {
    pub fn new(api_key: String) -> Self {
        Self { api_key }
    }
}

#[async_trait]
impl AuthProvider for BearerTokenAuth {
    async fn get_auth(&self) -> Result<VertexAuth> {
        Ok(VertexAuth {
            query_params: vec![],
            headers: vec![(
                "Authorization".to_string(),
                format!("Bearer {}", self.api_key),
            )],
        })
    }
}

/// Default request customizer for Google Generative Language API
pub struct DefaultRequestCustomizer;

impl RequestCustomizer for DefaultRequestCustomizer {
    fn customize_request(&self, _request: &mut serde_json::Value) -> Result<()> {
        Ok(())
    }

    fn get_additional_headers(&self) -> Vec<(String, String)> {
        vec![("Content-Type".to_string(), "application/json".to_string())]
    }

    fn customize_url(&self, base_url: &str, model: &str, streaming: bool) -> String {
        if streaming {
            format!("{}/models/{}:streamGenerateContent", base_url, model)
        } else {
            format!("{}/models/{}:generateContent", base_url, model)
        }
    }
}

// ============================================================================
// Request/Response Types
// ============================================================================

#[derive(Debug, Serialize)]
struct VertexRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<SystemInstruction>,
    contents: Vec<VertexMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GenerationConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_config: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct SystemInstruction {
    parts: Parts,
}

#[derive(Debug, Serialize)]
struct Parts {
    text: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct VertexMessage {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    parts: Vec<VertexPart>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VertexPart {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inline_data: Option<VertexInlineData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thought: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thought_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_call: Option<VertexFunctionCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_response: Option<VertexFunctionResponse>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VertexInlineData {
    mime_type: String,
    data: String,
}

#[derive(Debug, Serialize)]
struct GenerationConfig {
    temperature: f32,
    max_output_tokens: usize,
    response_mime_type: String,
}

#[derive(Debug, Deserialize)]
struct VertexResponse {
    /// Missing when the provider blocked the prompt; `prompt_feedback` then
    /// says why.
    #[serde(default)]
    candidates: Vec<VertexCandidate>,
    #[serde(rename = "promptFeedback", default)]
    prompt_feedback: Option<VertexPromptFeedback>,
    #[serde(rename = "usageMetadata")]
    usage_metadata: Option<VertexUsageMetadata>,
    #[serde(rename = "modelVersion")]
    #[allow(dead_code)]
    model_version: Option<String>,
    #[serde(rename = "responseId")]
    #[allow(dead_code)]
    response_id: Option<String>,
    /// Sent in place of a chunk when the answer fails after it started.
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Default)]
struct VertexUsageMetadata {
    #[serde(rename = "promptTokenCount", default)]
    prompt_token_count: u32,
    #[serde(rename = "candidatesTokenCount", default)]
    candidates_token_count: u32,
    #[allow(dead_code)]
    #[serde(rename = "totalTokenCount", default)]
    total_token_count: u32,
    #[serde(rename = "cachedContentTokenCount")]
    cached_content_token_count: Option<u32>,
    #[serde(rename = "thoughtsTokenCount")]
    #[allow(dead_code)]
    thoughts_token_count: Option<u32>,
    #[serde(rename = "promptTokensDetails")]
    #[allow(dead_code)]
    prompt_tokens_details: Option<serde_json::Value>,
}

impl VertexUsageMetadata {
    /// Convert to the provider-independent `Usage`; `promptTokenCount`
    /// includes `cachedContentTokenCount`.
    fn to_usage(&self) -> Usage {
        Usage::with_cache_in_input(
            self.prompt_token_count,
            self.candidates_token_count,
            self.cached_content_token_count.unwrap_or_default(),
            0,
        )
    }
}

/// The provider's verdict on the prompt. `block_reason` is set when it
/// refused to answer the prompt at all, for example `SAFETY` or
/// `PROHIBITED_CONTENT`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VertexPromptFeedback {
    #[serde(default)]
    block_reason: Option<String>,
    #[serde(default)]
    block_reason_message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct VertexCandidate {
    /// Missing or without parts when a filter stopped the candidate.
    #[serde(default)]
    content: VertexContent,
    #[serde(rename = "finishReason")]
    finish_reason: Option<String>,
    /// The provider's explanation for `finish_reason`, when it gives one.
    #[serde(rename = "finishMessage", default)]
    finish_message: Option<String>,
    #[allow(dead_code)]
    index: Option<u32>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct VertexContent {
    #[serde(default)]
    parts: Vec<VertexPart>,
    #[serde(default)]
    role: String,
}

/// Candidate finish reasons that mean a content filter or policy stopped the
/// answer, as opposed to a normal end (`STOP`) or a length limit
/// (`MAX_TOKENS`). Covers the values of both the Vertex AI and the Gemini API
/// `FinishReason` enum (`MODEL_ARMOR` exists only on Vertex, `LANGUAGE`,
/// `ESCALATION` and `PUP_LIMITED_DISABLED` only on the Gemini API).
const VERTEX_BLOCKING_FINISH_REASONS: &[&str] = &[
    "SAFETY",
    "RECITATION",
    "BLOCKLIST",
    "PROHIBITED_CONTENT",
    "SPII",
    "IMAGE_SAFETY",
    "IMAGE_PROHIBITED_CONTENT",
    "IMAGE_RECITATION",
    "IMAGE_OTHER",
    "MODEL_ARMOR",
    "LANGUAGE",
    "ESCALATION",
    "PUP_LIMITED_DISABLED",
    "OTHER",
];

/// The stop reason for the caller, from a candidate's `finishReason`
/// (https://docs.cloud.google.com/vertex-ai/generative-ai/docs/reference/rest/v1/GenerateContentResponse#FinishReason).
/// The content filters of [`VERTEX_BLOCKING_FINISH_REASONS`] count as
/// refused, except `OTHER`, which names no filter.
fn vertex_stop_reason(finish_reason: Option<&str>) -> Option<StopReason> {
    Some(match finish_reason? {
        "STOP" => StopReason::Finished,
        "MAX_TOKENS" => StopReason::OutputLimit,
        "OTHER" => StopReason::Other("OTHER".to_string()),
        reason if VERTEX_BLOCKING_FINISH_REASONS.contains(&reason) => StopReason::Refused,
        other => StopReason::Other(other.to_string()),
    })
}

/// Join a reason code and the provider's optional message into the
/// explanation of a `ProviderRefusal`.
fn vertex_block_explanation(what: &str, reason: &str, message: Option<&str>) -> String {
    match message.map(str::trim).filter(|m| !m.is_empty()) {
        Some(message) => format!("{what} ({reason}) — {message}"),
        None => format!("{what} ({reason})."),
    }
}

impl VertexResponse {
    /// The block this response reports: the provider blocked the prompt
    /// (`promptFeedback.blockReason`), or a filter stopped the first
    /// candidate (a blocking `finishReason`). Whether it replaces the answer
    /// depends on whether the answer has usable content; see
    /// `vertex_refusal`.
    fn block(&self) -> Option<ProviderRefusal> {
        if let Some(feedback) = &self.prompt_feedback
            && let Some(reason) = feedback.block_reason.as_deref()
        {
            return Some(ProviderRefusal {
                category: None,
                explanation: Some(vertex_block_explanation(
                    "the prompt was blocked",
                    reason,
                    feedback.block_reason_message.as_deref(),
                )),
            });
        }
        let candidate = self.candidates.first()?;
        let reason = candidate.finish_reason.as_deref()?;
        VERTEX_BLOCKING_FINISH_REASONS
            .contains(&reason)
            .then(|| ProviderRefusal {
                category: None,
                explanation: Some(vertex_block_explanation(
                    "the response was stopped by a content filter",
                    reason,
                    candidate.finish_message.as_deref(),
                )),
            })
    }
}

/// The refusal to report instead of `content`: the provider blocked the
/// prompt or filtered the answer, and the answer has nothing usable. A block
/// after a partial answer keeps that answer, as for the other providers.
fn vertex_refusal(
    block: Option<ProviderRefusal>,
    content: &[ContentBlock],
) -> Option<ProviderRefusal> {
    block.filter(|_| ProviderRefusal::answer_is_empty(content))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VertexFunctionCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<serde_json::Value>,
    // Gemini streams incremental function-call arguments as `partialArgs`
    // (with a `willContinue` flag) when `streamFunctionCallArguments` is
    // enabled. These MUST be read as camelCase — without the rename the
    // streamed arguments silently deserialize to nothing and every tool call
    // arrives with an empty input.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    partial_args: Vec<VertexPartialArg>,
    #[serde(skip_serializing_if = "Option::is_none")]
    will_continue: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VertexPartialArg {
    json_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    will_continue: Option<bool>,
    #[serde(flatten)]
    value: serde_json::Map<String, serde_json::Value>,
}

/// Function calls and their results carry no id in the Vertex API: results
/// answer the calls of the preceding model turn by name and in order.
#[derive(Debug, Serialize, Deserialize)]
struct VertexFunctionResponse {
    name: String,
    response: serde_json::Value,
    /// Media of a multimodal function response (screenshots), which the JSON
    /// `response` cannot carry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parts: Vec<VertexFunctionResponsePart>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VertexFunctionResponsePart {
    inline_data: VertexInlineData,
}

/// Rate limit information from response headers. No Vertex AI rate-limit
/// headers are parsed yet, so it is always empty and retries use a fixed
/// delay.
#[derive(Debug)]
struct VertexRateLimitInfo {
    requests_remaining: Option<u32>,
}

impl RateLimitHandler for VertexRateLimitInfo {
    fn from_response(_response: &Response) -> Self {
        Self {
            requests_remaining: None,
        }
    }

    fn get_retry_delay(&self) -> Duration {
        // Default exponential backoff strategy
        Duration::from_secs(2)
    }

    fn log_status(&self) {
        debug!(
            "Vertex AI Rate limits - Requests remaining: {}",
            self.requests_remaining
                .map_or("unknown".to_string(), |r| r.to_string())
        );
    }
}

/// Convert a non-streaming Vertex response into an `LLMResponse`. Fails with
/// `ProviderRefusal` when the provider blocked the prompt or filtered the
/// answer and nothing usable came back, as the streaming path does.
fn convert_vertex_response(
    vertex_response: VertexResponse,
    request_id: u64,
) -> Result<LLMResponse> {
    let block = vertex_response.block();
    let stop_reason = vertex_stop_reason(
        vertex_response
            .candidates
            .first()
            .and_then(|candidate| candidate.finish_reason.as_deref()),
    );
    let mut tool_counter = 0;
    let response = LLMResponse {
        content: vertex_response
            .candidates
            .into_iter()
            .flat_map(|candidate| {
                candidate
                    .content
                    .parts
                    .into_iter()
                    .map(|part| {
                        if let Some(function_call) = part.function_call {
                            tool_counter += 1;
                            let tool_id = format!("tool-{request_id}-{tool_counter}");
                            ContentBlock::ToolUse {
                                id: tool_id,
                                name: function_call.name.unwrap_or_default(),
                                input: function_call.args.unwrap_or_default(),
                                thought_signature: part.thought_signature.clone(),
                                start_time: None,
                                end_time: None,
                            }
                        } else if let Some(text) = part.text {
                            // Check if this is a thinking part
                            if part.thought == Some(true) {
                                ContentBlock::Thinking {
                                    thinking: text,
                                    signature: part.thought_signature.unwrap_or_default(),
                                    start_time: None,
                                    end_time: None,
                                }
                            } else {
                                ContentBlock::Text {
                                    phase: None,
                                    text,
                                    start_time: None,
                                    end_time: None,
                                }
                            }
                        } else {
                            // Fallback if neither function_call nor text is present
                            ContentBlock::Text {
                                text: "Empty response part".to_string(),
                                phase: None,
                                start_time: None,
                                end_time: None,
                            }
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .collect(),
        usage: vertex_response
            .usage_metadata
            .map(|usage_metadata| usage_metadata.to_usage())
            .unwrap_or_default(),
        rate_limit_info: None,
        stop_reason,
    };

    if let Some(refusal) = vertex_refusal(block, &response.content) {
        return Err(refusal.into());
    }
    Ok(response)
}

#[derive(Debug)]
struct VertexStreamingState {
    content_blocks: Vec<ContentBlock>,
    active_tool_calls: Vec<ActiveVertexToolCall>,
    tool_counter: u32,
    last_usage: Option<VertexUsageMetadata>,
    /// The last block the stream reported; see `VertexResponse::block`.
    block: Option<ProviderRefusal>,
    /// The first candidate's last `finishReason`.
    finish_reason: Option<String>,
}

impl VertexStreamingState {
    fn new() -> Self {
        Self {
            content_blocks: Vec::new(),
            active_tool_calls: Vec::new(),
            tool_counter: 0,
            last_usage: None,
            block: None,
            finish_reason: None,
        }
    }
}

#[derive(Debug)]
struct ActiveVertexToolCall {
    block_index: usize,
    id: String,
    name: String,
    completed: bool,
    final_input_emitted: bool,
}

fn finish_last_block(blocks: &mut [ContentBlock]) {
    let now = SystemTime::now();
    if let Some(
        ContentBlock::Text { end_time, .. }
        | ContentBlock::Thinking { end_time, .. }
        | ContentBlock::ToolUse { end_time, .. },
    ) = blocks.last_mut()
        && end_time.is_none()
    {
        *end_time = Some(now);
    }
}

fn enable_streaming_function_call_arguments(request_json: &mut serde_json::Value) {
    if request_json
        .get("tools")
        .is_none_or(|tools| tools.is_null())
    {
        return;
    }

    request_json["tool_config"]["function_calling_config"] = json!({
        "mode": "AUTO",
        "stream_function_call_arguments": true,
    });
}

/// The JSON-Schema keywords Google's `Schema` type knows.
///
/// Its parser is strict and rejects the *whole request* over a single
/// unknown key anywhere in a tool declaration:
///
/// ```text
/// 400 Invalid JSON payload received. Unknown name "exclusiveMinimum" at
/// 'tools[0].function_declarations[4].parameters.properties[0].value'
/// ```
///
/// Tool schemas written against full JSON Schema (which Anthropic and
/// OpenAI accept verbatim) therefore have to be projected onto this set
/// before they go on the wire. Keep in sync with
/// <https://ai.google.dev/api/caching#Schema>.
pub const GOOGLE_SCHEMA_KEYS: &[&str] = &[
    "type",
    "format",
    "title",
    "description",
    "nullable",
    "enum",
    "items",
    "properties",
    "required",
    "anyOf",
    "default",
    "example",
    "pattern",
    "minimum",
    "maximum",
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "minProperties",
    "maxProperties",
    "propertyOrdering",
];

/// Project a JSON Schema onto the subset Google accepts, recursively.
///
/// Dropping a constraint (`exclusiveMinimum`, `additionalProperties`,
/// `oneOf`, `$schema`, …) is deliberate and lossy: the tool's own
/// description carries the intent for the model, and the caller validates
/// arguments anyway. Losing a bound is survivable; losing every request to
/// a 400 is not.
///
/// Public because the Gemini Live (BidiGenerateContent) WebSocket API uses
/// the very same `Schema` type, so realtime callers need the same
/// projection.
pub fn sanitize_google_schema(schema: &serde_json::Value) -> serde_json::Value {
    use serde_json::{Map, Value};
    match schema {
        Value::Object(map) => {
            let mut sanitized: Map<String, Value> = map
                .iter()
                .filter(|(key, _)| GOOGLE_SCHEMA_KEYS.contains(&key.as_str()))
                .map(|(key, value)| {
                    let value = match key.as_str() {
                        // Sub-schemas: recurse into the shape itself.
                        "items" | "anyOf" => sanitize_google_schema(value),
                        // A map of property name → sub-schema.
                        "properties" => match value {
                            Value::Object(properties) => Value::Object(
                                properties
                                    .iter()
                                    .map(|(name, sub)| (name.clone(), sanitize_google_schema(sub)))
                                    .collect(),
                            ),
                            other => other.clone(),
                        },
                        // Plain values (type, enum, description, bounds…).
                        _ => value.clone(),
                    };
                    (key.clone(), value)
                })
                .collect();

            // JSON Schema permits union types such as
            // `"type": ["string", "number", "boolean"]`, while Gemini's
            // Schema.type accepts only one scalar enum value. Preserve the
            // union by expressing it with the supported `anyOf` keyword.
            if sanitized.get("type").is_some_and(Value::is_array)
                && let Some(Value::Array(types)) = sanitized.remove("type")
            {
                sanitized.entry("anyOf".to_string()).or_insert_with(|| {
                    Value::Array(
                        types
                            .into_iter()
                            .map(|schema_type| json!({ "type": schema_type }))
                            .collect(),
                    )
                });
            }

            Value::Object(sanitized)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_google_schema).collect()),
        other => other.clone(),
    }
}

fn emit_vertex_input_json_snapshot(
    callback: CallbackRef<'_>,
    tool: &ActiveVertexToolCall,
    input: &serde_json::Value,
) -> Result<()> {
    callback(&StreamingChunk::InputJson {
        content: serde_json::to_string(input)?,
        tool_name: Some(tool.name.clone()),
        tool_id: Some(tool.id.clone()),
    })
}

fn emit_vertex_tool_start(callback: CallbackRef<'_>, tool: &ActiveVertexToolCall) -> Result<()> {
    callback(&StreamingChunk::InputJson {
        content: String::new(),
        tool_name: Some(tool.name.clone()),
        tool_id: Some(tool.id.clone()),
    })
}

fn vertex_tool_input_mut<'a>(
    blocks: &'a mut [ContentBlock],
    tool: &ActiveVertexToolCall,
) -> Result<&'a mut serde_json::Value> {
    match blocks.get_mut(tool.block_index) {
        Some(ContentBlock::ToolUse { input, .. }) => Ok(input),
        _ => bail!("Vertex streaming tool state points to a non-tool block"),
    }
}

fn vertex_tool_input<'a>(
    blocks: &'a [ContentBlock],
    tool: &ActiveVertexToolCall,
) -> Result<&'a serde_json::Value> {
    match blocks.get(tool.block_index) {
        Some(ContentBlock::ToolUse { input, .. }) => Ok(input),
        _ => bail!("Vertex streaming tool state points to a non-tool block"),
    }
}

fn start_vertex_tool_call(
    state: &mut VertexStreamingState,
    request_id: u64,
    name: String,
    thought_signature: Option<String>,
    callback: CallbackRef<'_>,
) -> Result<usize> {
    finish_last_block(&mut state.content_blocks);

    state.tool_counter += 1;
    let tool_id = format!("tool-{}-{}", request_id, state.tool_counter);
    let block_index = state.content_blocks.len();

    state.content_blocks.push(ContentBlock::ToolUse {
        id: tool_id.clone(),
        name: name.clone(),
        input: json!({}),
        thought_signature,
        start_time: Some(SystemTime::now()),
        end_time: None,
    });

    state.active_tool_calls.push(ActiveVertexToolCall {
        block_index,
        id: tool_id,
        name,
        completed: false,
        final_input_emitted: false,
    });

    let tool = state
        .active_tool_calls
        .last()
        .expect("newly pushed Vertex tool call must exist");
    emit_vertex_tool_start(callback, tool)?;

    Ok(state.active_tool_calls.len() - 1)
}

fn active_vertex_tool_call_index(state: &VertexStreamingState) -> Option<usize> {
    state
        .active_tool_calls
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, tool)| (!tool.completed).then_some(index))
}

fn active_vertex_tool_call_index_by_name(
    state: &VertexStreamingState,
    name: &str,
) -> Option<usize> {
    state
        .active_tool_calls
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, tool)| (!tool.completed && tool.name == name).then_some(index))
}

fn handle_vertex_function_call(
    function_call: &VertexFunctionCall,
    thought_signature: Option<String>,
    state: &mut VertexStreamingState,
    request_id: u64,
    callback: CallbackRef<'_>,
) -> Result<()> {
    let has_name = function_call
        .name
        .as_deref()
        .is_some_and(|name| !name.is_empty());

    let tool_index = if let Some(name) = function_call
        .name
        .as_deref()
        .filter(|name| !name.is_empty())
    {
        if let Some(index) = active_vertex_tool_call_index_by_name(state, name) {
            index
        } else {
            start_vertex_tool_call(
                state,
                request_id,
                name.to_string(),
                thought_signature,
                callback,
            )?
        }
    } else {
        match active_vertex_tool_call_index(state) {
            Some(index) => index,
            None => {
                warn!("Vertex functionCall continuation arrived without an active tool call");
                return Ok(());
            }
        }
    };

    if let Some(args) = &function_call.args {
        let tool = &state.active_tool_calls[tool_index];
        *vertex_tool_input_mut(&mut state.content_blocks, tool)? = args.clone();
    }

    for partial_arg in &function_call.partial_args {
        let tool = &state.active_tool_calls[tool_index];
        let input = vertex_tool_input_mut(&mut state.content_blocks, tool)?;
        apply_vertex_partial_arg(input, partial_arg)?;
    }

    let should_complete = function_call.args.is_some()
        || function_call.will_continue == Some(false)
        || (!has_name
            && function_call.args.is_none()
            && function_call.partial_args.is_empty()
            && function_call.will_continue.is_none());

    if should_complete {
        let tool = &state.active_tool_calls[tool_index];
        let input = vertex_tool_input(&state.content_blocks, tool)?;
        if !tool.final_input_emitted {
            emit_vertex_input_json_snapshot(callback, tool, input)?;
        }

        if let Some(ContentBlock::ToolUse { end_time, .. }) =
            state.content_blocks.get_mut(tool.block_index)
        {
            *end_time = Some(SystemTime::now());
        }

        if let Some(tool) = state.active_tool_calls.get_mut(tool_index) {
            tool.completed = true;
            tool.final_input_emitted = true;
        }
    }

    Ok(())
}

fn finish_open_vertex_tool_calls(
    state: &mut VertexStreamingState,
    callback: CallbackRef<'_>,
) -> Result<()> {
    for tool in &mut state.active_tool_calls {
        if tool.completed {
            continue;
        }

        let input = vertex_tool_input(&state.content_blocks, tool)?;
        if !tool.final_input_emitted {
            emit_vertex_input_json_snapshot(callback, tool, input)?;
            tool.final_input_emitted = true;
        }

        if let Some(ContentBlock::ToolUse { end_time, .. }) =
            state.content_blocks.get_mut(tool.block_index)
        {
            *end_time = Some(SystemTime::now());
        }

        tool.completed = true;
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VertexJsonPathToken {
    ObjectKey(String),
    ArrayIndex(usize),
}

fn parse_vertex_json_path(path: &str) -> Result<Vec<VertexJsonPathToken>> {
    let mut chars = path.chars().peekable();
    if chars.next() != Some('$') {
        bail!("Vertex partialArgs jsonPath must start with '$': {path}");
    }

    let mut tokens = Vec::new();
    while let Some(ch) = chars.next() {
        match ch {
            '.' => {
                let mut key = String::new();
                while let Some(next) = chars.peek().copied() {
                    if next == '.' || next == '[' {
                        break;
                    }
                    key.push(next);
                    chars.next();
                }
                if key.is_empty() {
                    bail!("Vertex partialArgs jsonPath has an empty object key: {path}");
                }
                tokens.push(VertexJsonPathToken::ObjectKey(key));
            }
            '[' => {
                let mut index = String::new();
                for next in chars.by_ref() {
                    if next == ']' {
                        break;
                    }
                    index.push(next);
                }
                let index = index
                    .parse::<usize>()
                    .map_err(|_| anyhow::anyhow!("Unsupported Vertex jsonPath index in {path}"))?;
                tokens.push(VertexJsonPathToken::ArrayIndex(index));
            }
            _ => bail!("Unsupported Vertex partialArgs jsonPath syntax: {path}"),
        }
    }

    Ok(tokens)
}

fn vertex_partial_arg_value(partial_arg: &VertexPartialArg) -> Option<serde_json::Value> {
    if let Some(value) = partial_arg.value.get("stringValue") {
        return value.as_str().map(|value| json!(value));
    }
    if let Some(value) = partial_arg.value.get("numberValue") {
        return Some(value.clone());
    }
    if let Some(value) = partial_arg.value.get("boolValue") {
        return value.as_bool().map(|value| json!(value));
    }
    if partial_arg.value.contains_key("nullValue") {
        return Some(serde_json::Value::Null);
    }
    None
}

fn apply_vertex_partial_arg(
    target: &mut serde_json::Value,
    partial_arg: &VertexPartialArg,
) -> Result<()> {
    let Some(value) = vertex_partial_arg_value(partial_arg) else {
        return Ok(());
    };
    let tokens = parse_vertex_json_path(&partial_arg.json_path)?;
    if tokens.is_empty() {
        merge_vertex_partial_value(target, value);
        return Ok(());
    }

    let mut current = target;
    for (index, token) in tokens.iter().enumerate() {
        let is_last = index + 1 == tokens.len();
        match token {
            VertexJsonPathToken::ObjectKey(key) => {
                if !current.is_object() {
                    *current = json!({});
                }
                let object = current.as_object_mut().expect("object just created");
                if is_last {
                    let slot = object.entry(key.clone()).or_insert(serde_json::Value::Null);
                    merge_vertex_partial_value(slot, value);
                    return Ok(());
                }
                current = object
                    .entry(key.clone())
                    .or_insert_with(|| match tokens[index + 1] {
                        VertexJsonPathToken::ObjectKey(_) => json!({}),
                        VertexJsonPathToken::ArrayIndex(_) => json!([]),
                    });
            }
            VertexJsonPathToken::ArrayIndex(array_index) => {
                if !current.is_array() {
                    *current = json!([]);
                }
                let array = current.as_array_mut().expect("array just created");
                while array.len() <= *array_index {
                    array.push(serde_json::Value::Null);
                }
                if is_last {
                    merge_vertex_partial_value(&mut array[*array_index], value);
                    return Ok(());
                }
                if array[*array_index].is_null() {
                    array[*array_index] = match tokens[index + 1] {
                        VertexJsonPathToken::ObjectKey(_) => json!({}),
                        VertexJsonPathToken::ArrayIndex(_) => json!([]),
                    };
                }
                current = &mut array[*array_index];
            }
        }
    }

    Ok(())
}

fn merge_vertex_partial_value(target: &mut serde_json::Value, value: serde_json::Value) {
    match (target, value) {
        (serde_json::Value::String(existing), serde_json::Value::String(delta)) => {
            existing.push_str(&delta);
        }
        (slot, value) => *slot = value,
    }
}

pub struct VertexClient {
    client: Client,
    model: String,
    /// How often and how patiently failed requests are sent again.
    retry_policy: crate::RetryPolicy,
    base_url: String,
    recorder: Option<APIRecorder>,
    custom_config: Option<serde_json::Value>,
    // Customization points
    auth_provider: Box<dyn AuthProvider>,
    request_customizer: Box<dyn RequestCustomizer>,
}

impl VertexClient {
    pub fn default_base_url() -> String {
        "https://generativelanguage.googleapis.com/v1beta".to_string()
    }

    pub fn new(api_key: String, model: String, base_url: String) -> Self {
        Self {
            client: utils::http_client(),
            model,
            retry_policy: crate::RetryPolicy::default(),
            base_url,
            recorder: None,
            custom_config: None,
            auth_provider: Box::new(ApiKeyAuth::new(api_key)),
            request_customizer: Box::new(DefaultRequestCustomizer),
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
            model,
            retry_policy: crate::RetryPolicy::default(),
            base_url,
            recorder: Some(APIRecorder::new(recording_path)),
            custom_config: None,
            auth_provider: Box::new(ApiKeyAuth::new(api_key)),
            request_customizer: Box::new(DefaultRequestCustomizer),
        }
    }

    /// Create a new client with custom authentication and request handling
    pub fn with_customization(
        model: String,
        base_url: String,
        auth_provider: Box<dyn AuthProvider>,
        request_customizer: Box<dyn RequestCustomizer>,
    ) -> Self {
        Self {
            client: utils::http_client(),
            model,
            retry_policy: crate::RetryPolicy::default(),
            base_url,
            recorder: None,
            custom_config: None,
            auth_provider,
            request_customizer,
        }
    }

    /// Add recording capability to an existing client
    pub fn with_recorder<P: AsRef<std::path::Path>>(mut self, recording_path: P) -> Self {
        self.recorder = Some(APIRecorder::new(recording_path));
        self
    }

    /// Set custom model configuration to be merged into API requests
    pub fn with_custom_config(mut self, custom_config: serde_json::Value) -> Self {
        self.custom_config = Some(custom_config);
        self
    }

    fn get_url(&self, streaming: bool) -> String {
        self.request_customizer
            .customize_url(&self.base_url, &self.model, streaming)
    }

    fn convert_message(
        message: &Message,
        tool_names: &std::collections::HashMap<String, String>,
    ) -> VertexMessage {
        let role = Some(match message.role {
            MessageRole::User => "user".to_string(),
            MessageRole::Assistant => "model".to_string(),
        });

        let parts = match &message.content {
            // An empty text part is no valid part (see below)
            MessageContent::Text(text) if text.is_empty() => Vec::new(),
            MessageContent::Text(text) => vec![VertexPart {
                text: Some(text.clone()),
                inline_data: None,
                thought: None,
                thought_signature: None,
                function_call: None,
                function_response: None,
            }],
            MessageContent::Structured(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    // Reasoning without text or signature carries nothing
                    // (interrupted streams, other providers) and is an empty
                    // text part like the ones below
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                        ..
                    } if thinking.is_empty() && signature.is_empty() => None,
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                        ..
                    } => Some(VertexPart {
                        text: Some(thinking.clone()),
                        inline_data: None,
                        thought: Some(true),
                        thought_signature: Some(signature.clone()),
                        function_call: None,
                        function_response: None,
                    }),
                    // Skip empty text parts. Models frequently emit an empty
                    // text block alongside a function call; an empty string is
                    // not a valid `data` oneof member for Gemini and the
                    // upstream rejects the whole request with
                    // "parts[..].data: required oneof field 'data' must have
                    // one initialized field".
                    ContentBlock::Text { text, .. } if text.is_empty() => None,
                    ContentBlock::Text { text, .. } => Some(VertexPart {
                        text: Some(text.clone()),
                        inline_data: None,
                        thought: None,
                        thought_signature: None,
                        function_call: None,
                        function_response: None,
                    }),
                    ContentBlock::Image {
                        media_type, data, ..
                    } => Some(VertexPart {
                        text: None,
                        inline_data: Some(VertexInlineData {
                            mime_type: media_type.clone(),
                            data: data.clone(),
                        }),
                        thought: None,
                        thought_signature: None,
                        function_call: None,
                        function_response: None,
                    }),
                    ContentBlock::ToolUse {
                        name,
                        input,
                        thought_signature,
                        ..
                    } => Some(VertexPart {
                        text: None,
                        inline_data: None,
                        thought: None,
                        thought_signature: thought_signature.clone(),
                        function_call: Some(VertexFunctionCall {
                            name: Some(name.clone()),
                            args: Some(tool_input_object(input)),
                            partial_args: Vec::new(),
                            will_continue: None,
                        }),
                        function_response: None,
                    }),

                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => Some(VertexPart {
                        text: None,
                        inline_data: None,
                        thought: None,
                        thought_signature: None,
                        function_call: None,
                        function_response: Some(VertexFunctionResponse {
                            // Gemini pairs functionResponse to functionCall by
                            // name (there are no tool-call ids on the wire), so
                            // resolve the real tool name from the corresponding
                            // ToolUse. The tool_use_id here is `tool-{req}-{n}`
                            // and does NOT contain the name, so the previous
                            // `split('-').nth(1)` heuristic produced a number
                            // (e.g. "1"). Fall back to it only if the lookup
                            // fails.
                            name: tool_names.get(tool_use_id).cloned().unwrap_or_else(|| {
                                tool_use_id
                                    .split('-')
                                    .nth(1)
                                    .unwrap_or(tool_use_id)
                                    .to_string()
                            }),
                            response: json!({ "result": content.text_content() }),
                            parts: content
                                .images()
                                .iter()
                                .map(|image| VertexFunctionResponsePart {
                                    inline_data: VertexInlineData {
                                        mime_type: image.media_type.clone(),
                                        data: image.base64_data.clone(),
                                    },
                                })
                                .collect(),
                        }),
                    }),
                    _ => None,
                })
                .collect(),
        };

        VertexMessage { role, parts }
    }

    /// The contents for `messages`. A message left without parts is left
    /// out: the API rejects contents without parts.
    fn convert_messages(
        messages: &[Message],
        tool_names: &std::collections::HashMap<String, String>,
    ) -> Vec<VertexMessage> {
        messages
            .iter()
            .map(|message| Self::convert_message(message, tool_names))
            .filter(|message| !message.parts.is_empty())
            .collect()
    }

    async fn send_with_retry(
        &self,
        request: &VertexRequest,
        request_id: u64,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        let policy = self.retry_policy;
        let mut attempts = 0;
        let output = utils::OutputTracker::default();
        let tracking_callback = streaming_callback.map(|cb| output.track(cb.as_ref()));

        loop {
            output.reset();
            match if let Some(callback) = &tracking_callback {
                self.try_send_request_streaming(request, request_id, callback)
                    .await
            } else {
                self.try_send_request(request, request_id).await
            } {
                Ok((response, rate_limits)) => {
                    rate_limits.log_status();
                    return Ok(response);
                }
                Err(e) => {
                    utils::retry_unless_streamed::<VertexRateLimitInfo>(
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
        request: &VertexRequest,
        request_id: u64,
    ) -> Result<(LLMResponse, VertexRateLimitInfo)> {
        let url = self.get_url(false);

        let mut request_json = serde_json::to_value(request)?;

        // Apply custom model configuration if present.
        if let Some(ref custom_config) = self.custom_config {
            request_json = crate::config_merge::merge_patch(request_json, custom_config.clone());
        }

        // Allow request customizer to modify the request
        self.request_customizer
            .customize_request(&mut request_json)?;

        debug!(
            "Sending Vertex request to {}:\n{}",
            self.model,
            serde_json::to_string_pretty(&request_json)?
        );

        // Get authentication
        let auth = self.auth_provider.get_auth().await?;

        // Build request
        let mut request_builder = self.client.post(&url);

        // Add query parameters from auth
        if !auth.query_params.is_empty() {
            request_builder = request_builder.query(&auth.query_params);
        }

        // Add headers from auth
        for (key, value) in auth.headers {
            request_builder = request_builder.header(key, value);
        }

        // Add additional headers from customizer
        for (key, value) in self.request_customizer.get_additional_headers() {
            request_builder = request_builder.header(key, value);
        }

        let response = utils::send_request(request_builder.json(&request_json), false).await?;

        let response = utils::check_response_error::<VertexRateLimitInfo>(response).await?;
        let rate_limits = VertexRateLimitInfo::from_response(&response);

        trace!("Response headers: {:?}", response.headers());

        let response_text = response
            .text()
            .await
            .map_err(|e| ApiError::NetworkError(e.to_string()))?;

        trace!(
            "Vertex response: {}",
            serde_json::to_string_pretty(&serde_json::from_str::<serde_json::Value>(
                &response_text
            )?)?
        );

        let vertex_response: VertexResponse = serde_json::from_str(&response_text)
            .map_err(|e| ApiError::Unknown(format!("Failed to parse response: {e}")))?;

        let response = convert_vertex_response(vertex_response, request_id)?;

        Ok((response, rate_limits))
    }

    async fn try_send_request_streaming(
        &self,
        request: &VertexRequest,
        request_id: u64,
        streaming_callback: CallbackRef<'_>,
    ) -> Result<(LLMResponse, VertexRateLimitInfo)> {
        let mut request_json = serde_json::to_value(request)?;

        // Enable incremental function-call argument streaming on the base
        // request FIRST, so that a custom `tool_config` from the model config
        // can still override (or strip) it in the merge step below. Some
        // Gemini-compatible proxies (and older models like gemini-3.5-flash)
        // reject the experimental `stream_function_call_arguments` field, so
        // this ordering is what lets a model config turn it off.
        enable_streaming_function_call_arguments(&mut request_json);

        // Apply custom model configuration if present. Because the merge is
        // shallow at the top level, a custom `tool_config` completely replaces
        // the injected one above.
        if let Some(ref custom_config) = self.custom_config {
            request_json = crate::config_merge::merge_patch(request_json, custom_config.clone());
        }

        // Allow request customizer to modify the request
        self.request_customizer
            .customize_request(&mut request_json)?;

        debug!(
            "Sending Vertex streaming request to {}:\n{}",
            self.model,
            serde_json::to_string_pretty(&request_json)?
        );

        // Start recording if a recorder is available
        if let Some(recorder) = &self.recorder {
            recorder.start_recording(request_json.clone())?;
        }

        // Get authentication
        let auth = self.auth_provider.get_auth().await?;

        // Build request - start with URL and add SSE alt parameter
        let mut request_builder = self.client.post(self.get_url(true));

        // Combine auth query params with alt=sse
        let mut query_params = auth.query_params;
        query_params.push(("alt".to_string(), "sse".to_string()));
        request_builder = request_builder.query(&query_params);

        // Add headers from auth
        for (key, value) in auth.headers {
            request_builder = request_builder.header(key, value);
        }

        // Add additional headers from customizer
        for (key, value) in self.request_customizer.get_additional_headers() {
            request_builder = request_builder.header(key, value);
        }

        let response = utils::send_request(request_builder.json(&request_json), true).await?;

        let response = utils::check_response_error::<VertexRateLimitInfo>(response).await?;
        let rate_limits = VertexRateLimitInfo::from_response(&response);

        let mut chunk_stream = crate::streaming::HttpChunkStream::new(response);
        let response = self
            .process_chunk_stream(&mut chunk_stream, request_id, streaming_callback)
            .await?;
        Ok((response, rate_limits))
    }

    /// Parse a Vertex SSE stream into a response, streaming its content to
    /// `callback`. Fails with `ProviderRefusal` when the provider blocked the
    /// prompt or filtered the answer and nothing usable came back.
    async fn process_chunk_stream(
        &self,
        chunk_stream: &mut dyn crate::streaming::ChunkStream,
        request_id: u64,
        callback: CallbackRef<'_>,
    ) -> Result<LLMResponse> {
        let mut state = VertexStreamingState::new();

        // Take the payload of one SSE event into the response.
        let process_event = |data: &str,
                             state: &mut VertexStreamingState,
                             callback: CallbackRef<'_>,
                             request_id: u64|
         -> Result<()> {
            debug!("Received data line: {}", data);
            if let Ok(response) = serde_json::from_str::<VertexResponse>(data) {
                if let Some(error) = &response.error {
                    warn!("Stream error: {data}");
                    return Err(utils::stream_error(error).into());
                }
                // Remember a blocked prompt or a filtered candidate; the
                // end of the stream decides whether it replaces the answer.
                if let Some(block) = response.block() {
                    state.block = Some(block);
                }
                // Always update usage metadata if present (including final responses)
                if let Some(usage_metadata) = response.usage_metadata {
                    state.last_usage = Some(usage_metadata);
                }
                // Process candidates and their content parts if present
                if let Some(candidate) = response.candidates.first() {
                    if let Some(reason) = &candidate.finish_reason {
                        state.finish_reason = Some(reason.clone());
                    }
                    for part in &candidate.content.parts {
                        if let Some(text) = &part.text {
                            // Check if this is a thinking part
                            if part.thought == Some(true) {
                                // Check if we can extend the last thinking block or need to create a new one
                                match state.content_blocks.last_mut() {
                                    Some(ContentBlock::Thinking {
                                        thinking,
                                        signature,
                                        ..
                                    }) => {
                                        // Extend existing thinking block
                                        thinking.push_str(text);
                                        // Update signature if provided
                                        if let Some(new_signature) = &part.thought_signature {
                                            *signature = new_signature.clone();
                                        }
                                    }
                                    _ => {
                                        // Complete the previous block if it exists
                                        finish_last_block(&mut state.content_blocks);

                                        // Create new thinking block
                                        state.content_blocks.push(ContentBlock::Thinking {
                                            thinking: text.clone(),
                                            signature: part
                                                .thought_signature
                                                .clone()
                                                .unwrap_or_default(),
                                            start_time: Some(SystemTime::now()),
                                            end_time: None,
                                        });
                                    }
                                }
                                // Stream thinking content
                                callback(&StreamingChunk::Thinking(text.clone()))?;
                            } else {
                                // Check if we can extend the last text block or need to create a new one
                                match state.content_blocks.last_mut() {
                                    Some(ContentBlock::Text {
                                        text: last_text, ..
                                    }) => {
                                        // Extend existing text block
                                        last_text.push_str(text);
                                    }
                                    _ => {
                                        finish_last_block(&mut state.content_blocks);

                                        // Create new text block
                                        state.content_blocks.push(ContentBlock::Text {
                                            text: text.clone(),
                                            phase: None,
                                            start_time: Some(SystemTime::now()),
                                            end_time: None,
                                        });
                                    }
                                }
                                // Regular text content
                                callback(&StreamingChunk::Text(text.clone()))?;
                            }
                        } else if let Some(function_call) = &part.function_call {
                            handle_vertex_function_call(
                                function_call,
                                part.thought_signature.clone(),
                                state,
                                request_id,
                                callback,
                            )?;
                        }
                    }
                }
            } else {
                warn!("Failed to parse Vertex response from data: {}", data);
            }
            Ok(())
        };

        let mut stopped_by_callback = false;
        let mut reader =
            SseReader::new(chunk_stream).record(self.recorder.as_ref(), Recorded::Payloads);
        while let Some(data) = reader.next_data().await? {
            match process_event(&data, &mut state, callback, request_id) {
                Ok(()) => {}
                Err(e) if crate::is_stop_streaming(&e) => {
                    debug!(
                        "Stopping the stream early ({e:#}). Collected {} blocks so far",
                        state.content_blocks.len()
                    );
                    finish_last_block(&mut state.content_blocks);
                    stopped_by_callback = true;
                    break;
                }
                Err(e) => return Err(e),
            }
        }

        finish_open_vertex_tool_calls(&mut state, callback)?;
        finish_last_block(&mut state.content_blocks);

        // A blocked prompt or filtered answer arrives as a successful stream
        // without content; report its reason instead of an empty answer.
        if let Some(refusal) = vertex_refusal(state.block.take(), &state.content_blocks) {
            if let Some(recorder) = &self.recorder {
                recorder.end_recording()?;
            }
            return Err(refusal.into());
        }

        // Send StreamingComplete to indicate streaming has finished
        callback(&StreamingChunk::StreamingComplete)?;

        // End recording if a recorder is available
        if let Some(recorder) = &self.recorder {
            recorder.end_recording()?;
        }

        Ok(LLMResponse {
            content: state.content_blocks,
            usage: state
                .last_usage
                .map(|usage_metadata| usage_metadata.to_usage())
                .unwrap_or_default(),
            rate_limit_info: None,
            stop_reason: if stopped_by_callback {
                Some(StopReason::StoppedByCallback)
            } else {
                vertex_stop_reason(state.finish_reason.as_deref())
            },
        })
    }
}

#[async_trait]
impl LLMProvider for VertexClient {
    fn set_retry_policy(&mut self, policy: crate::RetryPolicy) {
        self.retry_policy = policy;
    }

    async fn send_message(
        &mut self,
        request: LLMRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        let mut contents = Vec::new();

        // Map tool_use_id -> function name across all messages, so tool results
        // (which only carry the id) can be sent back with the matching function
        // name that Gemini uses to pair functionResponse with functionCall.
        let tool_names: std::collections::HashMap<String, String> = request
            .messages
            .iter()
            .filter_map(|message| match &message.content {
                MessageContent::Structured(blocks) => Some(blocks),
                _ => None,
            })
            .flatten()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, name, .. } => Some((id.clone(), name.clone())),
                _ => None,
            })
            .collect();

        // Convert messages
        contents.extend(Self::convert_messages(&request.messages, &tool_names));

        let vertex_request = VertexRequest {
            system_instruction: Some(SystemInstruction {
                parts: Parts {
                    text: request.system_prompt,
                },
            }),
            contents,
            generation_config: Some(GenerationConfig {
                temperature: 1.,
                max_output_tokens: 65536,
                response_mime_type: "text/plain".to_string(),
            }),
            // A request without tools names none
            tools: request
                .tools
                .filter(|tools| !tools.is_empty())
                .map(|tools| {
                    // The HAI/Hyperspace proxy accepts an intentionally mixed
                    // shape (empirically verified against gemini-3.5-flash):
                    //   - top-level request fields in snake_case
                    //     (`system_instruction`, `generation_config`)
                    //   - but the tool key in camelCase: `functionDeclarations`
                    // With snake_case `function_declarations` the proxy leaves the
                    // tool's `tool_type` oneof empty and the upstream rejects it
                    // ("tools[0].tool_type: required one_of ... must have one
                    // initialized field"). Google's own endpoint and the AI Core
                    // Vertex passthrough accept camelCase here too, so this is safe
                    // for every path.
                    vec![json!({
                        "functionDeclarations": tools.into_iter().map(|tool| {
                            json!({
                                "name": tool.name,
                                "description": tool.description,
                                "parameters": sanitize_google_schema(&tool.parameters),
                            })
                        }).collect::<Vec<_>>()
                    })]
                }),
            tool_config: None,
        };

        let request_id = request.request_id;

        let request_start = std::time::SystemTime::now();
        let mut response = self
            .send_with_retry(&vertex_request, request_id, streaming_callback)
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
    use std::sync::{Arc, Mutex};

    /// Gemini finish reasons, from the Vertex AI `FinishReason` reference.
    #[test]
    fn finish_reasons_are_mapped() {
        assert_eq!(vertex_stop_reason(Some("STOP")), Some(StopReason::Finished));
        assert_eq!(
            vertex_stop_reason(Some("MAX_TOKENS")),
            Some(StopReason::OutputLimit)
        );
        assert_eq!(
            vertex_stop_reason(Some("SAFETY")),
            Some(StopReason::Refused)
        );
        assert_eq!(
            vertex_stop_reason(Some("MODEL_ARMOR")),
            Some(StopReason::Refused)
        );
        assert_eq!(
            vertex_stop_reason(Some("OTHER")),
            Some(StopReason::Other("OTHER".into()))
        );
        assert_eq!(
            vertex_stop_reason(Some("MALFORMED_FUNCTION_CALL")),
            Some(StopReason::Other("MALFORMED_FUNCTION_CALL".into()))
        );
        assert_eq!(vertex_stop_reason(None), None);
    }

    /// Google rejects the whole request over one unknown keyword, so the
    /// projection has to reach every nesting level — while leaving the
    /// constraints it *does* understand untouched.
    #[test]
    fn sanitize_google_schema_drops_only_unsupported_keywords() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "description": "Animate a group",
            "properties": {
                "duration": {
                    "type": "number",
                    "description": "Seconds",
                    "exclusiveMinimum": 0,
                    "minimum": 0.1,
                    "maximum": 60
                },
                "params": {
                    "type": "object",
                    "additionalProperties": {
                        "oneOf": [{"type": "number"}, {"type": "array"}]
                    }
                },
                "steps": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "ease": {"type": "string", "enum": ["in", "out"], "const": "in"}
                        }
                    }
                }
            },
            "required": ["duration"],
            "additionalProperties": false
        });

        let sanitized = sanitize_google_schema(&schema);

        // Supported keywords survive at every level.
        assert_eq!(sanitized["type"], "object");
        assert_eq!(sanitized["description"], "Animate a group");
        assert_eq!(sanitized["required"], json!(["duration"]));
        assert_eq!(sanitized["properties"]["duration"]["minimum"], 0.1);
        assert_eq!(sanitized["properties"]["duration"]["maximum"], 60);
        assert_eq!(
            sanitized["properties"]["duration"]["description"],
            "Seconds"
        );
        assert_eq!(
            sanitized["properties"]["steps"]["items"]["properties"]["ease"]["enum"],
            json!(["in", "out"])
        );

        // Unsupported ones are gone at every level.
        assert!(sanitized["$schema"].is_null());
        assert!(sanitized["additionalProperties"].is_null());
        assert!(sanitized["properties"]["duration"]["exclusiveMinimum"].is_null());
        assert!(sanitized["properties"]["params"]["additionalProperties"].is_null());
        assert!(sanitized["properties"]["steps"]["items"]["additionalProperties"].is_null());
        assert!(sanitized["properties"]["steps"]["items"]["properties"]["ease"]["const"].is_null());
    }

    #[test]
    fn sanitize_google_schema_leaves_a_clean_schema_alone() {
        let schema = json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"]
        });
        assert_eq!(sanitize_google_schema(&schema), schema);
    }

    #[test]
    fn sanitize_google_schema_converts_union_type_arrays_to_any_of() {
        let schema = json!({
            "type": "object",
            "properties": {
                "value": {
                    "type": ["string", "number", "boolean"],
                    "description": "A scalar value"
                }
            }
        });

        assert_eq!(
            sanitize_google_schema(&schema),
            json!({
                "type": "object",
                "properties": {
                    "value": {
                        "description": "A scalar value",
                        "anyOf": [
                            {"type": "string"},
                            {"type": "number"},
                            {"type": "boolean"}
                        ]
                    }
                }
            })
        );
    }

    /// The declarations the request builder emits must be clean, not just
    /// the helper's output.
    #[test]
    fn tool_declarations_are_sanitized_before_they_go_on_the_wire() {
        let tools = vec![ToolDefinition {
            name: "animate_group".to_string(),
            description: "Animate a group".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "duration": {"type": "number", "exclusiveMinimum": 0}
                },
                "additionalProperties": false
            }),
            defer_loading: false,
        }];

        let declarations = json!({
            "functionDeclarations": tools.into_iter().map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": sanitize_google_schema(&tool.parameters),
                })
            }).collect::<Vec<_>>()
        });

        let parameters = &declarations["functionDeclarations"][0]["parameters"];
        assert!(parameters["additionalProperties"].is_null());
        assert!(parameters["properties"]["duration"]["exclusiveMinimum"].is_null());
        assert_eq!(parameters["properties"]["duration"]["type"], "number");
    }

    fn partial_string(path: &str, value: &str, will_continue: Option<bool>) -> VertexPartialArg {
        let mut partial_value = serde_json::Map::new();
        partial_value.insert("stringValue".to_string(), json!(value));
        VertexPartialArg {
            json_path: path.to_string(),
            will_continue,
            value: partial_value,
        }
    }

    fn partial_number(path: &str, value: i64) -> VertexPartialArg {
        let mut partial_value = serde_json::Map::new();
        partial_value.insert("numberValue".to_string(), json!(value));
        VertexPartialArg {
            json_path: path.to_string(),
            will_continue: None,
            value: partial_value,
        }
    }

    fn capture_callback() -> (StreamingCallback, Arc<Mutex<Vec<StreamingChunk>>>) {
        let chunks = Arc::new(Mutex::new(Vec::new()));
        let captured = chunks.clone();
        let callback = Box::new(move |chunk: &StreamingChunk| {
            captured.lock().unwrap().push(chunk.clone());
            Ok(())
        });
        (callback, chunks)
    }

    fn input_json_chunks(chunks: &Arc<Mutex<Vec<StreamingChunk>>>) -> Vec<StreamingChunk> {
        chunks
            .lock()
            .unwrap()
            .iter()
            .filter(|chunk| matches!(chunk, StreamingChunk::InputJson { .. }))
            .cloned()
            .collect()
    }

    #[test]
    fn streaming_requests_enable_vertex_function_call_argument_streaming() {
        let mut request = json!({
            "contents": [],
            "tools": [{
                "function_declarations": []
            }]
        });

        enable_streaming_function_call_arguments(&mut request);

        assert_eq!(
            request["tool_config"]["function_calling_config"],
            json!({
                "mode": "AUTO",
                "stream_function_call_arguments": true,
            })
        );

        let mut request_without_tools = json!({ "contents": [] });
        enable_streaming_function_call_arguments(&mut request_without_tools);
        assert!(request_without_tools.get("tool_config").is_none());
    }

    #[test]
    fn custom_tool_config_overrides_streamed_function_call_arguments() {
        // Base request: the experimental streaming flag is injected first.
        let mut request = json!({
            "contents": [],
            "tools": [{ "function_declarations": [] }]
        });
        enable_streaming_function_call_arguments(&mut request);
        assert_eq!(
            request["tool_config"]["function_calling_config"]["stream_function_call_arguments"],
            json!(true)
        );

        // A model config removes the injected flag with `null` (JSON Merge
        // Patch). This is the seam models like gemini-3.5-flash use to opt out.
        let custom = json!({
            "tool_config": {
                "function_calling_config": { "mode": "AUTO", "stream_function_call_arguments": null }
            }
        });
        let merged = crate::config_merge::merge_patch(request, custom);

        assert_eq!(
            merged["tool_config"]["function_calling_config"],
            json!({ "mode": "AUTO" })
        );
        assert!(
            merged["tool_config"]["function_calling_config"]
                .get("stream_function_call_arguments")
                .is_none()
        );
    }

    #[test]
    fn vertex_partial_args_merge_into_nested_tool_input() -> Result<()> {
        let mut input = json!({});

        apply_vertex_partial_arg(&mut input, &partial_string("$.scene", "dot ", Some(true)))?;
        apply_vertex_partial_arg(&mut input, &partial_string("$.scene", "A", Some(false)))?;
        apply_vertex_partial_arg(&mut input, &partial_number("$.items[0].count", 2))?;

        assert_eq!(
            input,
            json!({
                "scene": "dot A",
                "items": [{
                    "count": 2
                }]
            })
        );

        Ok(())
    }

    #[test]
    fn vertex_parts_use_camelcase_and_tool_result_name_is_resolved() {
        use std::collections::HashMap;

        // Message parts serialize (and read) in camelCase — that is what the
        // proxy/backend accepts for the part `data` oneof.
        let part = VertexPart {
            text: None,
            inline_data: None,
            thought: None,
            thought_signature: None,
            function_call: Some(VertexFunctionCall {
                name: Some("get_weather".to_string()),
                args: Some(json!({ "city": "Berlin" })),
                partial_args: Vec::new(),
                will_continue: None,
            }),
            function_response: None,
        };
        let serialized = serde_json::to_value(&part).unwrap();
        assert!(serialized.get("functionCall").is_some());
        assert!(serialized.get("function_call").is_none());

        let from_response: VertexPart = serde_json::from_value(json!({
            "functionCall": { "name": "get_weather", "args": { "city": "Berlin" } }
        }))
        .unwrap();
        assert!(from_response.function_call.is_some());

        // A tool result is sent back with the real function name resolved from
        // the matching ToolUse (not a number parsed out of the id).
        let mut tool_names = HashMap::new();
        tool_names.insert("tool-1-1".to_string(), "name_session".to_string());

        let message =
            Message::new_user_content(vec![ContentBlock::new_tool_result("tool-1-1", "done")]);
        let converted = VertexClient::convert_message(&message, &tool_names);
        let value = serde_json::to_value(&converted).unwrap();
        assert_eq!(
            value["parts"][0]["functionResponse"]["name"],
            "name_session"
        );
    }

    #[test]
    fn tool_result_images_travel_as_function_response_parts() {
        use std::collections::HashMap;

        let mut tool_names = HashMap::new();
        tool_names.insert("tool-1-1".to_string(), "browser_computer".to_string());
        let message = Message::new_user_content(vec![
            ContentBlock::new_tool_result("tool-1-0", "Clicked"),
            ContentBlock::new_tool_result_with_images(
                "tool-1-1",
                "Screenshot taken",
                vec![crate::types::ToolResultImage {
                    media_type: "image/jpeg".to_string(),
                    base64_data: "QUJD".to_string(),
                }],
            ),
        ]);
        let converted = VertexClient::convert_message(&message, &tool_names);
        let value = serde_json::to_value(&converted).unwrap();

        assert!(value["parts"][0]["functionResponse"].get("parts").is_none());
        assert_eq!(
            value["parts"][1]["functionResponse"],
            json!({
                "name": "browser_computer",
                "response": {"result": "Screenshot taken"},
                "parts": [{"inlineData": {"mimeType": "image/jpeg", "data": "QUJD"}}],
            })
        );
    }

    #[test]
    fn empty_text_parts_are_dropped() {
        // A model turn often carries an empty text block next to a function
        // call; it must not be serialized (empty string is not a valid `data`
        // oneof member and the upstream rejects the whole request).
        let tool_names = std::collections::HashMap::new();
        let message = Message::new_assistant_content(vec![
            ContentBlock::new_tool_use(
                "tool-1-1",
                "execute_command",
                json!({ "command_line": "ls" }),
            ),
            ContentBlock::new_text(""),
        ]);

        let converted = VertexClient::convert_message(&message, &tool_names);
        let value = serde_json::to_value(&converted).unwrap();
        let parts = value["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert!(parts[0].get("functionCall").is_some());
    }

    #[test]
    fn vertex_function_call_deserializes_camelcase_streaming_fields() -> Result<()> {
        // Gemini streams incremental arguments as camelCase `partialArgs` /
        // `willContinue`. They must deserialize into the struct rather than
        // being silently dropped (which leaves tool calls with empty input).
        let value = json!({
            "name": "set_scene",
            "partialArgs": [
                { "jsonPath": "$.scene", "stringValue": "hello", "willContinue": true }
            ],
            "willContinue": true
        });

        let function_call: VertexFunctionCall = serde_json::from_value(value)?;
        assert_eq!(function_call.name.as_deref(), Some("set_scene"));
        assert_eq!(function_call.will_continue, Some(true));
        assert_eq!(function_call.partial_args.len(), 1);
        assert_eq!(function_call.partial_args[0].json_path, "$.scene");
        assert_eq!(function_call.partial_args[0].will_continue, Some(true));

        Ok(())
    }

    #[test]
    fn vertex_streaming_extends_one_tool_call_across_partial_arg_events() -> Result<()> {
        let (callback, chunks) = capture_callback();
        let mut state = VertexStreamingState::new();

        handle_vertex_function_call(
            &VertexFunctionCall {
                name: Some("set_scene".to_string()),
                args: None,
                partial_args: Vec::new(),
                will_continue: Some(true),
            },
            None,
            &mut state,
            7,
            &callback,
        )?;
        handle_vertex_function_call(
            &VertexFunctionCall {
                name: Some("set_scene".to_string()),
                args: None,
                partial_args: vec![partial_string("$.scene", "#A 10 ", Some(true))],
                will_continue: Some(true),
            },
            None,
            &mut state,
            7,
            &callback,
        )?;
        handle_vertex_function_call(
            &VertexFunctionCall {
                name: None,
                args: None,
                partial_args: vec![partial_string("$.scene", "20", Some(false))],
                will_continue: Some(true),
            },
            None,
            &mut state,
            7,
            &callback,
        )?;
        handle_vertex_function_call(
            &VertexFunctionCall {
                name: None,
                args: None,
                partial_args: Vec::new(),
                will_continue: Some(false),
            },
            None,
            &mut state,
            7,
            &callback,
        )?;

        assert_eq!(state.content_blocks.len(), 1);
        match &state.content_blocks[0] {
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                assert_eq!(id, "tool-7-1");
                assert_eq!(name, "set_scene");
                assert_eq!(input, &json!({ "scene": "#A 10 20" }));
            }
            other => panic!("expected ToolUse block, got {other:?}"),
        }

        let chunks = input_json_chunks(&chunks);
        assert_eq!(chunks.len(), 2);
        match &chunks[0] {
            StreamingChunk::InputJson {
                content,
                tool_name,
                tool_id,
            } => {
                assert_eq!(content, "");
                assert_eq!(tool_name.as_deref(), Some("set_scene"));
                assert_eq!(tool_id.as_deref(), Some("tool-7-1"));
            }
            other => panic!("expected InputJson chunk, got {other:?}"),
        }
        match &chunks[1] {
            StreamingChunk::InputJson {
                content,
                tool_name,
                tool_id,
            } => {
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(content)?,
                    json!({ "scene": "#A 10 20" })
                );
                assert_eq!(tool_name.as_deref(), Some("set_scene"));
                assert_eq!(tool_id.as_deref(), Some("tool-7-1"));
            }
            other => panic!("expected InputJson chunk, got {other:?}"),
        }

        Ok(())
    }

    #[test]
    fn vertex_streaming_keeps_multiple_tool_calls_as_separate_blocks() -> Result<()> {
        let (callback, chunks) = capture_callback();
        let mut state = VertexStreamingState::new();

        handle_vertex_function_call(
            &VertexFunctionCall {
                name: Some("get_weather".to_string()),
                args: Some(json!({ "location": "New Delhi" })),
                partial_args: Vec::new(),
                will_continue: None,
            },
            None,
            &mut state,
            3,
            &callback,
        )?;
        handle_vertex_function_call(
            &VertexFunctionCall {
                name: Some("get_weather".to_string()),
                args: Some(json!({ "location": "San Francisco" })),
                partial_args: Vec::new(),
                will_continue: None,
            },
            None,
            &mut state,
            3,
            &callback,
        )?;

        assert_eq!(state.content_blocks.len(), 2);
        match &state.content_blocks[0] {
            ContentBlock::ToolUse { id, input, .. } => {
                assert_eq!(id, "tool-3-1");
                assert_eq!(input, &json!({ "location": "New Delhi" }));
            }
            other => panic!("expected first ToolUse block, got {other:?}"),
        }
        match &state.content_blocks[1] {
            ContentBlock::ToolUse { id, input, .. } => {
                assert_eq!(id, "tool-3-2");
                assert_eq!(input, &json!({ "location": "San Francisco" }));
            }
            other => panic!("expected second ToolUse block, got {other:?}"),
        }

        let chunks = input_json_chunks(&chunks);
        assert_eq!(chunks.len(), 4);
        assert!(matches!(
            &chunks[0],
            StreamingChunk::InputJson { content, tool_id, .. }
                if content.is_empty() && tool_id.as_deref() == Some("tool-3-1")
        ));
        assert!(matches!(
            &chunks[2],
            StreamingChunk::InputJson { content, tool_id, .. }
                if content.is_empty() && tool_id.as_deref() == Some("tool-3-2")
        ));

        Ok(())
    }

    /// Stream the given SSE `data:` payloads through the Vertex parser.
    async fn stream_events(events: &[serde_json::Value]) -> Result<LLMResponse> {
        let client = VertexClient::new(
            "test_key".to_string(),
            "gemini-test".to_string(),
            VertexClient::default_base_url(),
        );
        let chunks = events
            .iter()
            .map(|event| crate::recording::RecordedChunk {
                data: format!("data: {event}"),
                timestamp_ms: 0,
            })
            .collect();
        let mut stream = crate::streaming::PlaybackChunkStream::new(chunks, true);
        let callback: StreamingCallback = Box::new(|_| Ok(()));
        client.process_chunk_stream(&mut stream, 1, &callback).await
    }

    fn refusal_message(result: Result<LLMResponse>) -> String {
        let error = result.expect_err("a blocked response must fail the turn");
        assert!(error.is::<ProviderRefusal>(), "{error:#}");
        error.to_string()
    }

    /// The body Vertex streams when it blocks the prompt: no `candidates`,
    /// only `promptFeedback`.
    fn prompt_blocked(reason: &str, message: Option<&str>) -> serde_json::Value {
        let mut feedback = json!({"blockReason": reason});
        if let Some(message) = message {
            feedback["blockReasonMessage"] = json!(message);
        }
        json!({
            "promptFeedback": feedback,
            "usageMetadata": {"trafficType": "ON_DEMAND"},
            "modelVersion": "gemini-test",
            "createTime": "2026-12-09T10:00:00.000000Z",
            "responseId": "resp-1"
        })
    }

    fn candidate(parts: serde_json::Value, finish_reason: Option<&str>) -> serde_json::Value {
        let mut candidate = json!({"content": {"role": "model", "parts": parts}});
        if let Some(reason) = finish_reason {
            candidate["finishReason"] = json!(reason);
        }
        json!({
            "candidates": [candidate],
            "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 3}
        })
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

    /// A blocked prompt arrives as a successful stream with a body that has
    /// no `candidates`; its reason must reach the user instead of an empty
    /// answer.
    #[tokio::test]
    async fn streamed_prompt_block_is_reported_with_its_reason_and_message() {
        let message = refusal_message(
            stream_events(&[prompt_blocked(
                "SAFETY",
                Some("The prompt is blocked due to safety"),
            )])
            .await,
        );
        assert_eq!(
            message,
            "The provider refused this request: the prompt was blocked (SAFETY) — \
             The prompt is blocked due to safety"
        );
    }

    #[tokio::test]
    async fn streamed_prompt_block_without_message_names_the_reason() {
        let message =
            refusal_message(stream_events(&[prompt_blocked("PROHIBITED_CONTENT", None)]).await);
        assert_eq!(
            message,
            "The provider refused this request: the prompt was blocked (PROHIBITED_CONTENT)."
        );
    }

    /// A filtered candidate keeps `candidates` but has a blocking
    /// `finishReason` and no parts.
    #[tokio::test]
    async fn streamed_safety_finish_reason_without_content_is_reported() {
        let message = refusal_message(stream_events(&[candidate(json!([]), Some("SAFETY"))]).await);
        assert!(message.contains("(SAFETY)"), "{message}");
    }

    /// Model Armor (Vertex) and account restrictions (Gemini API) stop a
    /// candidate the same way.
    #[tokio::test]
    async fn streamed_model_armor_and_policy_finish_reasons_are_reported() {
        for reason in ["MODEL_ARMOR", "PUP_LIMITED_DISABLED", "LANGUAGE"] {
            let message =
                refusal_message(stream_events(&[candidate(json!([]), Some(reason))]).await);
            assert!(message.contains(&format!("({reason})")), "{message}");
        }
    }

    #[tokio::test]
    async fn streamed_safety_candidate_without_content_object_is_reported() {
        let event = json!({
            "candidates": [{"finishReason": "RECITATION", "finishMessage": "Matches a source."}]
        });
        let message = refusal_message(stream_events(&[event]).await);
        assert!(
            message.contains("(RECITATION) — Matches a source."),
            "{message}"
        );
    }

    #[tokio::test]
    async fn streamed_normal_answer_is_unaffected() -> Result<()> {
        let response = stream_events(&[
            candidate(json!([{"text": "Hello"}]), None),
            candidate(json!([{"text": " world"}]), Some("STOP")),
        ])
        .await?;
        assert_eq!(text_of(&response), "Hello world");
        assert_eq!(response.usage.input_tokens, 12);
        Ok(())
    }

    /// A filter that stops the answer after some text keeps that text, as
    /// for the other providers.
    #[tokio::test]
    async fn streamed_filter_after_partial_answer_keeps_the_answer() -> Result<()> {
        let response = stream_events(&[
            candidate(json!([{"text": "Partial"}]), None),
            candidate(json!([]), Some("SAFETY")),
        ])
        .await?;
        assert_eq!(text_of(&response), "Partial");
        Ok(())
    }

    fn convert(body: serde_json::Value) -> Result<LLMResponse> {
        convert_vertex_response(serde_json::from_value(body)?, 1)
    }

    #[test]
    fn non_streaming_prompt_block_is_reported() {
        let message = refusal_message(convert(prompt_blocked(
            "SAFETY",
            Some("The prompt is blocked due to safety"),
        )));
        assert!(
            message.ends_with("(SAFETY) — The prompt is blocked due to safety"),
            "{message}"
        );
    }

    #[test]
    fn non_streaming_safety_finish_reason_without_content_is_reported() {
        let message = refusal_message(convert(candidate(json!([]), Some("PROHIBITED_CONTENT"))));
        assert!(message.contains("(PROHIBITED_CONTENT)"), "{message}");
    }

    #[test]
    fn non_streaming_normal_answer_is_unaffected() -> Result<()> {
        let response = convert(candidate(json!([{"text": "Hello"}]), Some("STOP")))?;
        assert_eq!(text_of(&response), "Hello");
        Ok(())
    }

    /// `promptTokenCount` includes `cachedContentTokenCount`; `Usage` counts
    /// the cached part only once, as cache reads.
    fn cached_answer() -> serde_json::Value {
        json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "Hi"}]},
                "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 100, "candidatesTokenCount": 5,
                "cachedContentTokenCount": 80}
        })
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

    #[test]
    fn non_streaming_cached_tokens_are_counted_once() -> Result<()> {
        assert_cached_usage(&convert(cached_answer())?.usage);
        Ok(())
    }

    #[tokio::test]
    async fn streamed_cached_tokens_are_counted_once() -> Result<()> {
        assert_cached_usage(&stream_events(&[cached_answer()]).await?.usage);
        Ok(())
    }

    /// Only filter and policy reasons count as a block; an empty answer cut
    /// off by the length limit is left to the generic empty-response check.
    #[test]
    fn max_tokens_without_content_is_not_a_refusal() -> Result<()> {
        let response = convert(candidate(json!([]), Some("MAX_TOKENS")))?;
        assert!(response.content.is_empty());
        Ok(())
    }
}
