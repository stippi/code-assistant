//! OpenAI Responses API Provider — WebSocket Transport
//!
//! This module implements an LLM provider that uses a persistent WebSocket connection
//! to the OpenAI Responses API, matching the protocol used by the Codex CLI.
//!
//! ## Key differences from the HTTP/SSE transport (`openai_responses.rs`)
//!
//! - **Persistent connection**: A single WebSocket connection is reused across multiple
//!   requests within a session instead of creating a new HTTP POST per turn.
//! - **Message framing**: Requests are sent as JSON text frames tagged with
//!   `{"type": "response.create", ...}`. Responses arrive as individual JSON text frames
//!   (the same event types as SSE but without the `data: ` prefix).
//! - **Incremental input**: When the current input is a strict extension of the previous
//!   request, only the delta items are sent along with `previous_response_id`.
//! - **Wrapped errors**: The server may send top-level `{"type": "error", "status": 429, ...}`
//!   frames in addition to `response.failed` events.
//!
//! ## Keepalive
//!
//! A background reader task continuously reads from the WebSocket stream. It responds
//! to server pings with pongs even when no request is active, preventing the server
//! from closing the connection due to keepalive timeout. Application-level frames
//! (Text, Close) are forwarded through an mpsc channel to `process_ws_stream`.
//!
//! ## Abandoned responses
//!
//! The socket carries at most one response at a time and there is no per-event
//! correlation to a request, so a request abandoned mid-stream (the caller drops the
//! future, e.g. a task abort on user interrupt) leaves the server streaming a response
//! nobody reads. Reusing that socket would hand the dead response's tail to the next
//! request as its answer and shift every later reply by one, until the server rejects
//! the incremental chain with `previous_response_not_found`. Three guards prevent it:
//! the connection is marked busy before a request goes out and only a terminal event
//! clears the mark (`ensure_connection` retires a marked socket); output events before
//! this request's `response.created` fail the request as stale; and a rejected chain or
//! a stale stream is sent again on a fresh connection with the full input.
//!
//! ## Retries
//!
//! Failed requests follow the workspace's retry policy like the HTTP clients
//! (`utils::handle_retryable_error`, set with `set_retry_policy`): rate limits wait as
//! long as the error frame names, server errors and broken or silent connections back
//! off, permanent errors (`context_length_exceeded`, …) fail at once, classified by
//! the code like in the HTTP client. Each retry reconnects. A reason to start over
//! that a fresh connection resolves (`Reconnect`: a rejected chain, a stale
//! response, the connection limit) reconnects once at once without counting against
//! the policy; a second one in the same request counts like a broken connection.
//! Once a response has streamed output, a failure goes to the caller instead of
//! streaming the answer again (see `with_retry_after_partial_output`).
//!
//! ## Usage
//!
//! The provider is created via [`OpenAIResponsesWsClient::new`] (API-key auth) or
//! [`OpenAIResponsesWsClient::with_customization`] (custom auth, e.g. Codex OAuth).
//! It implements the same [`LLMProvider`] trait as all other providers.

use crate::utils::{
    self, CONNECT_TIMEOUT, RESPONSE_START_TIMEOUT, STREAM_IDLE_TIMEOUT, connect_websocket_within,
};
use crate::{
    LLMProvider, RetryPolicy, StreamingCallback, StreamingChunk,
    openai_responses::{
        ApiKeyAuth, AuthProvider, RequestCustomizer, ResponsesRateLimitInfo, failed_response_error,
        response_error,
    },
    types::*,
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};
use tokio::sync::{Mutex as TokioMutex, mpsc};
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest,
    http::{HeaderName, HeaderValue},
    protocol::Message as WsMessage,
};
use tracing::{debug, info, warn};

// Re-export types shared with the HTTP provider
use crate::openai_responses::{
    PromptCacheBreakpoint, function_tool, model_supports_explicit_cache, refusal_error,
    request_encrypted_reasoning,
};

// ============================================================================
// Request / Response types (WebSocket-specific envelope)
// ============================================================================

/// WebSocket request envelope — tagged with `"type": "response.create"`.
#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum WsRequest {
    #[serde(rename = "response.create")]
    ResponseCreate(WsResponseCreateRequest),
}

/// The body of a `response.create` WebSocket message.
#[derive(Debug, Serialize)]
struct WsResponseCreateRequest {
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<String>,
    input: Vec<WsInputItem>,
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

// ---------------------------------------------------------------------------
// Input items (sent to the API)
// ---------------------------------------------------------------------------

/// Input item in the WebSocket request payload.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsInputItem {
    Message {
        role: String,
        content: Vec<WsContentItem>,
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

/// `output` of a `function_call_output` item: plain text, or a list of
/// input content when the tool result carries images (screenshots), which a
/// string cannot hold.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum FunctionCallOutput {
    Text(String),
    Content(Vec<WsContentItem>),
}

impl From<&ToolResultContent> for FunctionCallOutput {
    fn from(content: &ToolResultContent) -> Self {
        if !content.has_images() {
            return Self::Text(content.text_content().to_string());
        }
        let mut items = vec![WsContentItem::input_text(
            content.text_content().to_string(),
        )];
        items.extend(content.images().iter().map(|image| {
            WsContentItem::input_image(format!(
                "data:{};base64,{}",
                image.media_type, image.base64_data
            ))
        }));
        Self::Content(items)
    }
}

/// Content item within messages.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsContentItem {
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

impl WsContentItem {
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
/// Markers serialize as part of the input items, so `compute_delta` naturally
/// forces a full resend whenever marker positions move — the previously
/// cached token prefix stays valid because markers are not prompt content.
fn apply_cache_breakpoint(items: &mut [WsInputItem], end: usize) {
    for item in items[..end].iter_mut().rev() {
        if let WsInputItem::Message { content, .. } = item {
            for content_item in content.iter_mut().rev() {
                if content_item.try_mark_cache_breakpoint() {
                    return;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Output / event types (received from the API)
// ---------------------------------------------------------------------------

/// A streaming event received as a JSON text frame over WebSocket.
/// The same event types as SSE but delivered as bare JSON objects.
#[derive(Debug, Deserialize)]
struct WsStreamEvent {
    #[serde(rename = "type")]
    event_type: String,
    #[serde(default)]
    response: Option<serde_json::Value>,
    #[serde(default)]
    item: Option<serde_json::Value>,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    summary_index: Option<u32>,

    // WebSocket-specific fields for wrapped errors
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    error: Option<serde_json::Value>,
    #[serde(default)]
    headers: Option<serde_json::Value>,
}

/// Output item from a completed response.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsResponseOutputItem {
    Message {
        #[serde(default)]
        #[allow(dead_code)]
        id: Option<String>,
        #[allow(dead_code)]
        role: String,
        content: Vec<WsResponseOutputContent>,
        /// Phase label the model attached to this message; carried on the
        /// resulting text blocks and resent with them.
        #[serde(default)]
        phase: Option<MessagePhase>,
    },
    Reasoning {
        id: String,
        #[serde(default)]
        summary: Vec<WsReasoningSummary>,
        #[serde(default)]
        content: Vec<WsReasoningContent>,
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

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsResponseOutputContent {
    OutputText {
        text: String,
    },
    /// The model declined to answer; `refusal` is its explanation.
    Refusal {
        refusal: String,
    },
}

impl WsResponseOutputItem {
    /// The refusal text of a message that holds one.
    fn refusal(&self) -> Option<String> {
        let Self::Message { content, .. } = self else {
            return None;
        };
        let refusals: Vec<&str> = content
            .iter()
            .filter_map(|part| match part {
                WsResponseOutputContent::Refusal { refusal } => Some(refusal.as_str()),
                WsResponseOutputContent::OutputText { .. } => None,
            })
            .collect();
        (!refusals.is_empty()).then(|| refusals.join("\n"))
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsReasoningSummary {
    SummaryText { text: String },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsReasoningContent {
    ReasoningText { text: String },
}

/// Usage information from the completed response.
#[derive(Debug, Deserialize)]
struct WsResponsesUsage {
    input_tokens: u32,
    output_tokens: u32,
    #[allow(dead_code)]
    total_tokens: u32,
    #[serde(default)]
    input_tokens_details: Option<WsInputTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct WsInputTokensDetails {
    cached_tokens: u32,
    /// Tokens written to the prompt cache (explicit caching, GPT-5.6+).
    #[serde(default)]
    cache_write_tokens: u32,
}

impl WsResponsesUsage {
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

// ============================================================================
// Connection wrapper with background keepalive
// ============================================================================

type WsSink = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    WsMessage,
>;

type WsStream = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

/// Borrowed streaming callback, so a wrapper closure can stand in for the
/// caller's boxed callback without needing a `'static` box of its own.
type CallbackRef<'a> = &'a (dyn Fn(&StreamingChunk) -> Result<()> + Send + Sync);

/// Chunks that carry model output the caller may already have acted on
/// (as opposed to rate-limit notices and lifecycle markers).
fn is_model_output(chunk: &StreamingChunk) -> bool {
    matches!(
        chunk,
        StreamingChunk::Text(_)
            | StreamingChunk::Thinking(_)
            | StreamingChunk::InputJson { .. }
            | StreamingChunk::ReasoningSummaryDelta(_)
    )
}

/// Frame forwarded from the background reader to the foreground consumer.
/// Ping/Pong are handled internally by the reader task and never forwarded.
enum ReaderFrame {
    /// A JSON text frame (API event).
    Text(String),
    /// The server closed the connection.
    Close(Option<tokio_tungstenite::tungstenite::protocol::CloseFrame>),
    /// The WebSocket stream ended or encountered a read error.
    Error(String),
}

/// A persistent WebSocket connection with background keepalive.
///
/// The background reader task continuously reads from the raw `WsStream`,
/// responds to server pings with pongs (keeping the connection alive), and
/// forwards application-level frames through the `rx` channel.
struct WsConnection {
    /// Shared sink — used by both the background reader (for pong) and the
    /// foreground (for sending requests).
    sink: Arc<TokioMutex<WsSink>>,
    /// Receiver for frames forwarded by the background reader.
    rx: mpsc::UnboundedReceiver<ReaderFrame>,
    /// Handle to the background reader task (aborted on drop).
    _reader_handle: tokio::task::JoinHandle<()>,
    /// Set when a `response.create` goes out, cleared by that response's
    /// terminal event. A request abandoned mid-stream — the caller dropped
    /// the future, e.g. a task abort on user interrupt — leaves it set: the
    /// server keeps streaming the dead response on this socket, and the
    /// next request would read its tail as its own answer, shifting every
    /// reply after it by one. Such a connection is never reused (see
    /// [`OpenAIResponsesWsClient::ensure_connection`]).
    unfinished_response: bool,
}

/// What the stream reader established about the response it read.
#[derive(Debug, Default)]
struct ResponseProgress {
    /// `response.created` was seen: the events that follow are this request's.
    created: bool,
    /// A terminal event was consumed (`completed`, `failed`, `incomplete`):
    /// the server sends nothing more for this response and the connection
    /// is clean for the next request.
    finished: bool,
}

/// How long the stream reader waits for the next event: up to the first
/// event of a response, and between later ones.
#[derive(Debug, Clone, Copy)]
struct StreamBounds {
    start: Duration,
    idle: Duration,
}

/// Events that carry or close a response's output. One of these before this
/// request's own `response.created` can only be the tail of a previous,
/// abandoned response still arriving on the socket.
fn is_response_output_event(event_type: &str) -> bool {
    event_type.starts_with("response.output_")
        || event_type.ends_with(".delta")
        || matches!(
            event_type,
            "response.completed" | "response.failed" | "response.incomplete"
        )
}

/// Why a request is sent again on a fresh connection although the provider
/// did not fail: this socket, or the server's view of the conversation on it,
/// is unusable, while a new connection is not. Dropping the connection resets
/// the incremental chain, so the next attempt sends the full input.
#[derive(Debug, thiserror::Error)]
enum Reconnect {
    /// The server no longer knows the response our incremental input chains
    /// to (it keeps previous responses only per connection, `store: false`).
    #[error("previous_response_not_found: {0}")]
    PreviousResponseNotFound(String),
    /// Events of another response arrived before this request's own
    /// `response.created`: the tail of an abandoned response.
    #[error(
        "stale WebSocket response event '{0}' before response.created: the connection \
         still carried a previous response"
    )]
    StaleResponse(String),
    /// The server refuses to go on with this connection
    /// (`websocket_connection_limit_reached`).
    #[error("WebSocket connection limit reached: {0}")]
    ConnectionLimit(String),
}

impl Reconnect {
    /// The reconnect an error code calls for, if any.
    fn for_code(code: &str, message: &str) -> Option<Self> {
        match code {
            "previous_response_not_found" => {
                Some(Self::PreviousResponseNotFound(message.to_string()))
            }
            "websocket_connection_limit_reached" => {
                Some(Self::ConnectionLimit(message.to_string()))
            }
            _ => None,
        }
    }
}

/// The error a top-level `{"type": "error", "status": …}` frame stands for.
///
/// The frame is the WebSocket form of a rejected HTTP request: its status
/// decides like an HTTP status (429 rate limit, 401 authentication, 5xx
/// server error), otherwise the code is classified like in the HTTP client.
fn error_frame_error(event: &WsStreamEvent) -> anyhow::Error {
    let field = |name: &str| {
        event
            .error
            .as_ref()
            .and_then(|e| e.get(name))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
    };
    let (error_type, code, message) = (field("type"), field("code"), field("message"));
    if let Some(reconnect) =
        Reconnect::for_code(code, message).or_else(|| Reconnect::for_code(error_type, message))
    {
        return reconnect.into();
    }
    let classified = response_error(error_type, code, message);
    let error = match (event.status, classified) {
        (Some(429), error) => ApiError::RateLimit(api_error_message(error)),
        (Some(401), error) => ApiError::Authentication(api_error_message(error)),
        (Some(500..=599), error @ (ApiError::Overloaded(_) | ApiError::ServiceError(_))) => error,
        (Some(500..=599), error) => ApiError::ServiceError(api_error_message(error)),
        (_, error) => error,
    };
    ApiErrorContext {
        error,
        rate_limits: Some(ResponsesRateLimitInfo {
            retry_after: named_retry_delay(event.headers.as_ref(), message),
        }),
    }
    .into()
}

/// The error a `response.failed` event stands for.
fn failed_event_error(response: Option<&serde_json::Value>) -> anyhow::Error {
    let field = |name: &str| {
        response
            .and_then(|r| r.get("error"))
            .and_then(|e| e.get(name))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
    };
    match Reconnect::for_code(field("code"), field("message")) {
        Some(reconnect) => reconnect.into(),
        None => failed_response_error(response),
    }
}

fn api_error_message(error: ApiError) -> String {
    match error {
        ApiError::RateLimit(m)
        | ApiError::Authentication(m)
        | ApiError::InvalidRequest(m)
        | ApiError::ServiceError(m)
        | ApiError::Overloaded(m)
        | ApiError::NetworkError(m)
        | ApiError::Unknown(m) => m,
    }
}

/// The wait an error frame asks for: its `retry-after` header, else the
/// "try again in 1.5s" (or "…in 250ms") of the message.
fn named_retry_delay(headers: Option<&serde_json::Value>, message: &str) -> Option<Duration> {
    let header = headers.and_then(|h| h.get("retry-after")).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    });
    if let Some(seconds) = header {
        return Some(Duration::from_secs(seconds));
    }
    let lower = message.to_lowercase();
    let rest = &lower[lower.find("try again in ")? + "try again in ".len()..];
    let number: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let value: f64 = number.parse().ok()?;
    let unit = rest[number.len()..].trim_start();
    let seconds = if unit.starts_with("ms") {
        value / 1000.0
    } else if unit.starts_with('s') {
        value
    } else {
        return None;
    };
    Duration::try_from_secs_f64(seconds).ok()
}

/// A failure of the connection itself; nothing was wrong with the request.
fn connection_error(message: impl Into<String>) -> anyhow::Error {
    ApiError::NetworkError(message.into()).into()
}

/// The error a failed connection attempt stands for. A handshake the server
/// answered with an HTTP error status is classified like that status in the
/// HTTP client; anything else is a connection failure.
fn connect_error(error: anyhow::Error) -> anyhow::Error {
    use tokio_tungstenite::tungstenite::Error as WsError;
    if error.is::<ApiError>() {
        // Classified already (the connect timeout).
        return error;
    }
    let Some(WsError::Http(response)) = error.downcast_ref::<WsError>() else {
        return connection_error(format!("WebSocket connection failed: {error:#}"));
    };
    let status = response.status();
    let body = response
        .body()
        .as_deref()
        .map(String::from_utf8_lossy)
        .unwrap_or_default();
    let text = format!("WebSocket handshake rejected ({status}): {body}");
    let error = match status.as_u16() {
        429 => ApiError::RateLimit(text),
        401 => ApiError::Authentication(text),
        500..=599 => ApiError::ServiceError(text),
        400..=499 => ApiError::InvalidRequest(text),
        _ => ApiError::Unknown(text),
    };
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
        .map(Duration::from_secs);
    ApiErrorContext {
        error,
        rate_limits: Some(ResponsesRateLimitInfo { retry_after }),
    }
    .into()
}

/// Spawn the background reader task.
///
/// Reads frames from `stream`, responds to Ping with Pong via `sink`,
/// and forwards Text / Close / error frames through `tx`.
fn spawn_reader_task(
    mut stream: WsStream,
    sink: Arc<TokioMutex<WsSink>>,
    tx: mpsc::UnboundedSender<ReaderFrame>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match stream.next().await {
                Some(Ok(msg)) => match msg {
                    WsMessage::Ping(data) => {
                        let mut sink_guard = sink.lock().await;
                        if sink_guard.send(WsMessage::Pong(data)).await.is_err() {
                            debug!("WS reader: failed to send pong, sink closed");
                            let _ = tx.send(ReaderFrame::Error(
                                "Failed to send pong — sink closed".into(),
                            ));
                            break;
                        }
                    }
                    WsMessage::Pong(_) => {
                        // Ignore unsolicited pongs
                    }
                    WsMessage::Text(text) => {
                        if tx.send(ReaderFrame::Text(text.to_string())).is_err() {
                            // Receiver dropped — stop reading
                            break;
                        }
                    }
                    WsMessage::Close(frame) => {
                        let _ = tx.send(ReaderFrame::Close(frame));
                        break;
                    }
                    WsMessage::Binary(_) => {
                        debug!("WS reader: ignoring unexpected binary frame");
                    }
                    _ => {
                        debug!("WS reader: ignoring unexpected frame type");
                    }
                },
                Some(Err(e)) => {
                    let _ = tx.send(ReaderFrame::Error(format!("WebSocket read error: {e}")));
                    break;
                }
                None => {
                    // Stream ended
                    let _ = tx.send(ReaderFrame::Error(
                        "WebSocket stream ended unexpectedly".into(),
                    ));
                    break;
                }
            }
        }
    })
}

// ============================================================================
// The WebSocket LLM Provider
// ============================================================================

/// An LLM provider that communicates with the OpenAI Responses API over WebSocket.
pub struct OpenAIResponsesWsClient {
    base_url: String,
    model: String,
    auth_provider: Box<dyn AuthProvider>,
    request_customizer: Box<dyn RequestCustomizer>,
    custom_config: Option<serde_json::Value>,
    /// Persistent WebSocket connection, reused across turns.
    connection: Option<WsConnection>,
    /// The response ID from the last completed response (for incremental input).
    last_response_id: Option<String>,
    /// The input items sent in the previous request (for delta computation).
    last_input_items: Vec<WsInputItem>,
    /// How often and how patiently failed requests are sent again.
    retry_policy: RetryPolicy,
    /// How long connecting, including the TLS and upgrade handshakes, may take.
    connect_timeout: Duration,
    /// How long a request may wait for the first event of its response.
    start_timeout: Duration,
    /// How long a response may stay silent between two events.
    idle_timeout: Duration,
    /// Whether explicit cache breakpoints may be sent at all. Some backends
    /// (e.g. the ChatGPT/Codex backend) reject `prompt_cache_breakpoint`
    /// even for models that support it on the OpenAI API.
    explicit_cache_enabled: bool,
    /// Whether a request whose response was already partially streamed to
    /// the callback may be sent again. A retry streams a fresh generation
    /// from the start into the same callback, so a consumer that shows or
    /// speaks deltas as they arrive would deliver the beginning twice.
    /// Defaults to `false`: the error goes to the caller, as with the HTTP
    /// client when a stream breaks after output (the agent loop discards the
    /// partial output and sends the request again itself).
    retry_after_partial_output: bool,
}

impl OpenAIResponsesWsClient {
    pub fn default_base_url() -> String {
        "https://api.openai.com/v1".to_string()
    }

    /// Create a new WebSocket Responses API client with API key authentication.
    pub fn new(api_key: String, model: String, base_url: String) -> Self {
        Self {
            base_url,
            model,
            auth_provider: Box::new(ApiKeyAuth::new(api_key)),
            request_customizer: Box::new(WsDefaultRequestCustomizer),
            custom_config: None,
            connection: None,
            last_response_id: None,
            last_input_items: Vec::new(),
            retry_policy: RetryPolicy::default(),
            connect_timeout: CONNECT_TIMEOUT,
            start_timeout: RESPONSE_START_TIMEOUT,
            idle_timeout: STREAM_IDLE_TIMEOUT,
            explicit_cache_enabled: true,
            retry_after_partial_output: false,
        }
    }

    /// Create a new WebSocket Responses API client with custom auth/request handling.
    pub fn with_customization(
        model: String,
        base_url: String,
        auth_provider: Box<dyn AuthProvider>,
        request_customizer: Box<dyn RequestCustomizer>,
    ) -> Self {
        Self {
            base_url,
            model,
            auth_provider,
            request_customizer,
            custom_config: None,
            connection: None,
            last_response_id: None,
            last_input_items: Vec::new(),
            retry_policy: RetryPolicy::default(),
            connect_timeout: CONNECT_TIMEOUT,
            start_timeout: RESPONSE_START_TIMEOUT,
            idle_timeout: STREAM_IDLE_TIMEOUT,
            explicit_cache_enabled: true,
            retry_after_partial_output: false,
        }
    }

    /// Set custom model configuration to be merged into API requests.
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

    /// Allow or forbid retrying a request after part of its response was
    /// already streamed to the callback (see `retry_after_partial_output`).
    /// With `false` (the default), a failure mid-response surfaces as an
    /// error; requests that had not produced any output are still retried.
    /// With `true`, such a failure is retried like any other, under the
    /// retry policy; for consumers that only use the final response.
    pub fn with_retry_after_partial_output(mut self, enabled: bool) -> Self {
        self.retry_after_partial_output = enabled;
        self
    }

    // -----------------------------------------------------------------------
    // Connection management
    // -----------------------------------------------------------------------

    /// Get the WebSocket URL by converting https → wss (or http → ws).
    fn ws_url(&self) -> Result<String> {
        let http_url = self.request_customizer.customize_url(&self.base_url, true);

        let ws_url = if http_url.starts_with("https://") {
            http_url.replacen("https://", "wss://", 1)
        } else if http_url.starts_with("http://") {
            http_url.replacen("http://", "ws://", 1)
        } else {
            http_url
        };
        Ok(ws_url)
    }

    /// Ensure we have a live WebSocket connection, creating one if necessary.
    ///
    /// If a connection exists but the background reader task has already
    /// exited (server closed the socket, TCP timeout, etc.) the stale
    /// connection is dropped and a fresh one is established.
    async fn ensure_connection(&mut self) -> Result<()> {
        if let Some(conn) = self.connection.as_ref() {
            if conn._reader_handle.is_finished() {
                info!("WebSocket reader task has ended — connection is stale, reconnecting");
                self.drop_connection();
            } else if conn.unfinished_response {
                warn!(
                    "WebSocket connection still carries a response whose request was \
                     abandoned mid-stream — dropping it so the next request cannot read \
                     that response's tail as its own"
                );
                self.drop_connection();
            } else {
                return Ok(());
            }
        }

        let url_str = self.ws_url()?;
        info!("Connecting WebSocket to {}", url_str);

        // Build the request with auth + custom headers
        let mut request = url_str
            .clone()
            .into_client_request()
            .context("Failed to build WebSocket request")?;
        let auth_headers = self.auth_provider.get_auth_headers().await?;
        info!("  WS auth: {} header(s) provided", auth_headers.len());
        for (key, value) in &auth_headers {
            let redacted = if value.len() > 12 {
                format!("{}…{}", &value[..6], &value[value.len() - 4..])
            } else {
                "(short)".to_string()
            };
            debug!("  WS auth header: {} = {}", key, redacted);
            request.headers_mut().insert(
                HeaderName::from_bytes(key.as_bytes()).context("Invalid header name")?,
                HeaderValue::from_str(value).context("Invalid header value")?,
            );
        }
        for (key, value) in self.request_customizer.get_additional_headers() {
            debug!("  WS custom header: {} = {}", key, value);
            request.headers_mut().insert(
                HeaderName::from_bytes(key.as_bytes()).context("Invalid header name")?,
                HeaderValue::from_str(&value).context("Invalid header value")?,
            );
        }

        let connected = connect_websocket_within(request, self.connect_timeout).await;
        let (ws_stream, response) = connected.map_err(|e| {
            warn!("WebSocket connection to {} failed: {:#}", url_str, e);
            connect_error(e)
        })?;

        // Log handshake response details for debugging
        info!(
            "WebSocket connected to {} — status: {}, headers: {:?}",
            url_str,
            response.status(),
            response.headers()
        );

        let (sink, stream) = ws_stream.split();
        let shared_sink = Arc::new(TokioMutex::new(sink));
        let (tx, rx) = mpsc::unbounded_channel();
        let reader_handle = spawn_reader_task(stream, Arc::clone(&shared_sink), tx);

        self.connection = Some(WsConnection {
            sink: shared_sink,
            rx,
            _reader_handle: reader_handle,
            unfinished_response: false,
        });
        Ok(())
    }

    /// Drop the current connection (e.g. after an error).
    ///
    /// This aborts the background reader task and clears incremental state.
    fn drop_connection(&mut self) {
        if let Some(conn) = self.connection.take() {
            conn._reader_handle.abort();
        }
        self.last_response_id = None;
        self.last_input_items.clear();
    }

    // -----------------------------------------------------------------------
    // Message conversion (internal types → WS input items)
    // -----------------------------------------------------------------------

    /// The request's full `input`: the system prompt as a leading developer
    /// message, then the converted history. Newer models (gpt-6.2) render a
    /// top-level `instructions` field after the input and never cache it; a
    /// leading developer message is cached with every model, as in the HTTP
    /// client. Being the first item, it also belongs to the prefix the
    /// incremental delta compares.
    fn request_input(
        &self,
        system_prompt: String,
        messages: Vec<Message>,
        explicit_cache: bool,
    ) -> Vec<WsInputItem> {
        let mut input = self.convert_messages_with_cache(messages, explicit_cache);
        if !system_prompt.is_empty() {
            // The system prompt (plus tools rendered before it) is the largest
            // stable prefix — always mark it, mirroring the HTTP client.
            let mut system_item = WsContentItem::input_text(system_prompt);
            if explicit_cache {
                system_item.try_mark_cache_breakpoint();
            }
            input.insert(
                0,
                WsInputItem::Message {
                    role: "developer".to_string(),
                    content: vec![system_item],
                    phase: None,
                },
            );
        }
        input
    }

    /// Convert internal messages to WS input items, optionally placing
    /// explicit cache breakpoints at stable history positions.
    fn convert_messages_with_cache(
        &self,
        messages: Vec<Message>,
        explicit_cache: bool,
    ) -> Vec<WsInputItem> {
        let cache_positions = if explicit_cache {
            crate::prompt_caching::cache_marker_positions(&messages)
        } else {
            Vec::new()
        };

        let mut items = Vec::new();
        // Number of converted items after each message, so marker positions
        // (message indices) can be mapped back to converted input items.
        let mut items_after_message = Vec::with_capacity(messages.len());

        for message in messages {
            match message.content {
                MessageContent::Text(text) => {
                    // Assistant text must use OutputText; InputText is only
                    // valid for user-role messages. A plain text message has
                    // no tool use, so assistant text is the final answer.
                    let (role, content_item, phase) = match message.role {
                        MessageRole::User => ("user", WsContentItem::input_text(text), None),
                        MessageRole::Assistant => (
                            "assistant",
                            WsContentItem::OutputText { text },
                            Some(MessagePhase::FinalAnswer),
                        ),
                    };
                    items.push(WsInputItem::Message {
                        role: role.to_string(),
                        content: vec![content_item],
                        phase,
                    });
                }
                MessageContent::Structured(blocks) => {
                    convert_structured_message(&message.role, &blocks, &mut items);
                }
            }
            items_after_message.push(items.len());
        }

        for &position in &cache_positions {
            apply_cache_breakpoint(&mut items, items_after_message[position]);
        }

        items
    }

    /// Convert response ContentBlocks back into WsInputItems so they can be
    /// appended to `last_input_items`. This lets the delta computation know
    /// which items the server already has (from its own response output).
    /// Uses the same conversion as history so that the next request's
    /// rendering of this response compares equal to what was recorded.
    fn response_blocks_to_input_items(blocks: &[ContentBlock]) -> Vec<WsInputItem> {
        let mut items = Vec::new();
        convert_structured_message(&MessageRole::Assistant, blocks, &mut items);
        items
    }

    // -----------------------------------------------------------------------
    // Incremental input (delta computation)
    // -----------------------------------------------------------------------

    /// Check if `current` is a strict prefix-extension of the previous input
    /// and return (previous_response_id, delta_items) if so.
    fn compute_delta(&self, current: &[WsInputItem]) -> Option<(String, Vec<WsInputItem>)> {
        let prev_id = self.last_response_id.as_ref()?;
        let prev = &self.last_input_items;

        if current.len() < prev.len() {
            return None;
        }

        // Check that the prefix matches by comparing JSON serialization
        for (old, new) in prev.iter().zip(current.iter()) {
            let old_json = serde_json::to_string(old).unwrap_or_default();
            let new_json = serde_json::to_string(new).unwrap_or_default();
            if old_json != new_json {
                return None;
            }
        }

        let delta: Vec<WsInputItem> = current[prev.len()..].to_vec();
        Some((prev_id.clone(), delta))
    }

    // -----------------------------------------------------------------------
    // Core: send a request and process the response stream
    // -----------------------------------------------------------------------

    async fn send_ws_request(
        &mut self,
        request: LLMRequest,
        streaming_callback: Option<CallbackRef<'_>>,
    ) -> Result<LLMResponse> {
        // Explicit cache breakpoints are only sent to models that support
        // them (older models reject the field) and only when the client
        // allows them (some backends reject the field for every model).
        let explicit_cache = model_supports_explicit_cache(&self.model.to_lowercase())
            && self.explicit_cache_enabled;
        let input = self.request_input(request.system_prompt, request.messages, explicit_cache);

        let tools = request
            .tools
            .filter(|tools| !tools.is_empty())
            .map(|tools| tools.into_iter().map(function_tool).collect());

        // Ensure the connection is live BEFORE computing the incremental
        // delta: a stale connection is dropped here, which clears
        // `last_response_id`. The server only knows previous responses for
        // the lifetime of one WebSocket connection (store: false), so a
        // delta computed against a dead connection's response id would be
        // rejected with `previous_response_not_found`.
        self.ensure_connection().await?;

        // Compute incremental delta if possible
        let (previous_response_id, send_input) =
            if let Some((prev_id, delta)) = self.compute_delta(&input) {
                debug!(
                    "Using incremental input: {} delta items (prev_response_id={})",
                    delta.len(),
                    prev_id
                );
                (Some(prev_id), delta)
            } else {
                (None, input.clone())
            };

        let ws_request = WsResponseCreateRequest {
            model: self.model.clone(),
            previous_response_id,
            input: send_input,
            // The API rejects a tool choice for a request without tools.
            tool_choice: tools.as_ref().map(|_| "auto".to_string()),
            tools,
            parallel_tool_calls: false,
            store: false,
            stream: true, // Always stream over WebSocket
            prompt_cache_key: Some(crate::prompt_caching::prompt_cache_key(&request.session_id)),
        };

        // Apply custom config if present
        let mut request_json = serde_json::to_value(WsRequest::ResponseCreate(ws_request))?;
        if let Some(ref custom_config) = self.custom_config {
            // Merge custom config into the request (not the envelope `type` field)
            request_json = crate::config_merge::merge_patch(request_json, custom_config.clone());
        }
        request_encrypted_reasoning(&mut request_json);
        self.request_customizer
            .customize_request(&mut request_json)?;

        let request_text = serde_json::to_string(&request_json)?;
        info!(
            "WS request ({} bytes): {}",
            request_text.len(),
            log_excerpt(&request_text, 1000)
        );

        // Send the request via the shared sink
        {
            let conn = self
                .connection
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("WebSocket connection not established"))?;
            // Marked before the frame goes out: from here on the server owns a
            // response on this socket until its terminal event clears the mark.
            // If this future is dropped before that, the mark stays and
            // `ensure_connection` retires the socket instead of reusing it.
            conn.unfinished_response = true;
            let sent = conn
                .sink
                .lock()
                .await
                .send(WsMessage::Text(request_text.into()))
                .await;
            if let Err(e) = sent {
                self.drop_connection();
                return Err(connection_error(format!(
                    "WebSocket connection closed: failed to send the request: {e}"
                )));
            }
        }

        // Process response events
        let request_start = SystemTime::now();
        let mut progress = ResponseProgress::default();
        let result = {
            let bounds = StreamBounds {
                start: self.start_timeout,
                idle: self.idle_timeout,
            };
            let conn = self
                .connection
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("No WebSocket connection"))?;
            Self::process_ws_stream(&mut conn.rx, bounds, streaming_callback, &mut progress).await
        };
        if let Some(conn) = self.connection.as_mut() {
            conn.unfinished_response = !progress.finished;
        }

        match result {
            Ok((mut response, response_id)) => {
                let response_end = SystemTime::now();

                // Store state for incremental requests.
                // The server now knows about:
                //   1. Everything we sent as input
                //   2. Everything it produced as output (reasoning, text, tool calls)
                // We must track both so the next delta only contains truly new items.
                let response_output_items = Self::response_blocks_to_input_items(&response.content);
                let mut server_known_items = input;
                server_known_items.extend(response_output_items);

                self.last_response_id = response_id;
                self.last_input_items = server_known_items;

                // For non-streaming, distribute timestamps
                if streaming_callback.is_none() {
                    response.set_distributed_timestamps(request_start, response_end);
                }

                Ok(response)
            }
            Err(e) => {
                warn!("WebSocket request failed, dropping connection: {}", e);
                self.drop_connection();
                Err(e)
            }
        }
    }

    /// Read events from the channel (fed by the background reader) until
    /// `response.completed` or error. Returns (LLMResponse, Option<response_id>).
    ///
    /// Errors are typed for the retry decision: a provider error as
    /// `ApiErrorContext`, a broken or silent connection as
    /// `ApiError::NetworkError`, a reason to start over on a fresh connection
    /// as [`Reconnect`].
    ///
    /// `progress` records what was established about the response even when
    /// the result is an error: whether its terminal event was consumed
    /// decides if the connection may serve the next request.
    async fn process_ws_stream(
        rx: &mut mpsc::UnboundedReceiver<ReaderFrame>,
        bounds: StreamBounds,
        streaming_callback: Option<CallbackRef<'_>>,
        progress: &mut ResponseProgress,
    ) -> Result<(LLMResponse, Option<String>)> {
        let mut content_blocks: Vec<ContentBlock> = Vec::new();
        let mut usage = Usage::zero();
        let mut response_id: Option<String> = None;

        // Stream processing state
        let mut active_function_calls: HashMap<String, FunctionCallInfo> = HashMap::new();
        let mut block_start_times: HashMap<String, SystemTime> = HashMap::new();
        let mut reasoning_state = ReasoningState::default();
        // The model's refusal text, when it declined to answer.
        let mut refusal: Option<String> = None;

        let mut received_any = false;
        loop {
            let timeout = if received_any {
                bounds.idle
            } else {
                bounds.start
            };
            let frame = tokio::time::timeout(timeout, rx.recv())
                .await
                .map_err(|_| {
                    connection_error(format!(
                        "LLM stream stalled: no data received over the WebSocket for {}s",
                        timeout.as_secs()
                    ))
                })?
                .ok_or_else(|| {
                    connection_error("WebSocket connection closed: reader task ended")
                })?;
            received_any = true;

            match frame {
                ReaderFrame::Text(text) => {
                    debug!("WS event: {}", text);

                    let event: WsStreamEvent = serde_json::from_str(&text)
                        .with_context(|| format!("Failed to parse WS event: {}", text))?;

                    // Wrapped WebSocket errors (top-level `"type": "error"`)
                    if event.event_type == "error" {
                        warn!("WebSocket error frame: {}", text);
                        return Err(error_frame_error(&event));
                    }

                    // Output arriving before this request's own `response.created`
                    // belongs to a previous response still draining on the
                    // socket. Consuming it would answer this request with the
                    // tail of another; fail instead, the caller retires the
                    // connection and retries on a fresh one.
                    if !progress.created && is_response_output_event(&event.event_type) {
                        return Err(Reconnect::StaleResponse(event.event_type).into());
                    }

                    match event.event_type.as_str() {
                        "response.created" => {
                            progress.created = true;
                        }
                        "response.output_item.added" => {
                            if let Some(item) = event.item {
                                let now = SystemTime::now();
                                if let Some(item_type) = item.get("type").and_then(|v| v.as_str()) {
                                    let item_id = item
                                        .get("id")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();

                                    block_start_times.insert(item_id.clone(), now);

                                    if item_type == "function_call" {
                                        let call_id = item
                                            .get("call_id")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        let name = item
                                            .get("name")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        active_function_calls
                                            .insert(item_id, FunctionCallInfo { name, call_id });
                                    } else if item_type == "reasoning" {
                                        reasoning_state.reasoning_block_id = Some(item_id);
                                        if let Some(cb) = streaming_callback {
                                            cb(&StreamingChunk::ReasoningStarted)?;
                                        }
                                    }
                                }
                            }
                        }
                        "response.output_text.delta" => {
                            if let Some(delta) = event.delta
                                && let Some(cb) = streaming_callback
                            {
                                cb(&StreamingChunk::Text(delta))?;
                            }
                        }
                        "response.reasoning_text.delta" => {
                            if let Some(delta) = event.delta
                                && let Some(cb) = streaming_callback
                            {
                                cb(&StreamingChunk::Thinking(delta))?;
                            }
                        }
                        "response.reasoning_summary_text.delta" => {
                            if let Some(delta) = event.delta {
                                let item_id =
                                    event.item_id.unwrap_or_else(|| "default".to_string());
                                let part = (item_id, event.summary_index);
                                if let Some(cb) = streaming_callback {
                                    if reasoning_state.current_part.as_ref() != Some(&part) {
                                        if reasoning_state.current_part.is_some() {
                                            reasoning_state.completed_items.push(
                                                ReasoningSummaryItem::SummaryText {
                                                    text: reasoning_state
                                                        .current_item_content
                                                        .clone(),
                                                },
                                            );
                                        }
                                        reasoning_state.current_part = Some(part);
                                        reasoning_state.current_item_content.clear();
                                        cb(&StreamingChunk::ReasoningSummaryStart)?;
                                    }
                                    reasoning_state.current_item_content.push_str(&delta);
                                    cb(&StreamingChunk::ReasoningSummaryDelta(delta))?;
                                }
                            }
                        }
                        "response.reasoning_summary_part.added" => {
                            // Tracked via reasoning_summary_text.delta state changes
                        }
                        "response.function_call_arguments.delta" => {
                            if let Some(delta) = event.delta
                                && let Some(cb) = streaming_callback
                            {
                                let (tool_name, tool_id) = if let Some(id) =
                                    event.item_id.as_deref()
                                {
                                    active_function_calls
                                        .get(id)
                                        .map(|info| {
                                            (Some(info.name.clone()), Some(info.call_id.clone()))
                                        })
                                        .unwrap_or((None, None))
                                } else {
                                    (None, None)
                                };
                                cb(&StreamingChunk::InputJson {
                                    content: delta,
                                    tool_name,
                                    tool_id,
                                })?;
                            }
                        }
                        "response.output_item.done" => {
                            if let Some(item_data) = event.item {
                                let now = SystemTime::now();
                                let output_item: WsResponseOutputItem =
                                    serde_json::from_value(item_data.clone())?;
                                if let Some(text) = output_item.refusal() {
                                    refusal = Some(text);
                                }

                                let item_id = item_data
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();

                                let start_time = block_start_times.get(&item_id).copied();

                                let mut converted = convert_output_items(vec![output_item]);

                                for block in &mut converted {
                                    if let Some(start) = start_time {
                                        block.set_timestamps(start, now);
                                    }
                                }

                                for block in &converted {
                                    if matches!(block, ContentBlock::RedactedThinking { .. }) {
                                        reasoning_state.received_completed_reasoning = true;
                                    }
                                }

                                content_blocks.extend(converted);
                            }
                        }
                        "response.completed" => {
                            // Finalize reasoning state
                            if reasoning_state.current_part.is_some() {
                                reasoning_state.completed_items.push(
                                    ReasoningSummaryItem::SummaryText {
                                        text: reasoning_state.current_item_content.clone(),
                                    },
                                );
                                reasoning_state.current_part = None;
                                reasoning_state.current_item_content.clear();
                            }

                            if !reasoning_state.completed_items.is_empty()
                                && let Some(cb) = streaming_callback
                            {
                                cb(&StreamingChunk::ReasoningComplete)?;
                            }

                            // Extract usage and response_id
                            if let Some(resp) = &event.response {
                                response_id = resp
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string());

                                if let Some(usage_val) = resp.get("usage")
                                    && let Ok(u) = serde_json::from_value::<WsResponsesUsage>(
                                        usage_val.clone(),
                                    )
                                {
                                    usage = u.to_usage();
                                }
                            }

                            // Create RedactedThinking from streaming reasoning if needed
                            if !reasoning_state.completed_items.is_empty()
                                && !reasoning_state.received_completed_reasoning
                            {
                                content_blocks.push(ContentBlock::RedactedThinking {
                                    id: reasoning_state
                                        .reasoning_block_id
                                        .clone()
                                        .unwrap_or_else(|| "reasoning_stream".to_string()),
                                    summary: reasoning_state.completed_items.clone(),
                                    data: String::new(),
                                    start_time: None,
                                    end_time: None,
                                });
                            }

                            // Terminal: the socket is clean for the next
                            // request, whatever the callback does with the
                            // completion notice.
                            progress.finished = true;

                            // A refused response can complete without
                            // content; report why instead of an empty answer.
                            if let Some(refusal) =
                                refusal_error(&content_blocks, refusal.take(), None)
                            {
                                return Err(refusal.into());
                            }

                            if let Some(cb) = streaming_callback {
                                cb(&StreamingChunk::StreamingComplete)?;
                            }

                            break; // Done with this response
                        }
                        "response.failed" => {
                            progress.finished = true;
                            warn!("Response failed: {}", text);
                            return Err(failed_event_error(event.response.as_ref()));
                        }
                        "response.incomplete" => {
                            progress.finished = true;
                            let reason = event
                                .response
                                .as_ref()
                                .and_then(|r| r.get("incomplete_details"))
                                .and_then(|d| d.get("reason"))
                                .and_then(|r| r.as_str())
                                .unwrap_or("unknown");
                            if let Some(refusal) =
                                refusal_error(&content_blocks, refusal.take(), Some(reason))
                            {
                                return Err(refusal.into());
                            }
                            bail!("Response incomplete: {}", reason);
                        }
                        _ => {
                            // Unknown event type — ignore (forward compatibility)
                            debug!("Ignoring unknown WS event type: {}", event.event_type);
                        }
                    }
                }

                ReaderFrame::Close(frame) => {
                    let (code, reason) = frame
                        .as_ref()
                        .map(|f| (f.code.into(), f.reason.as_ref()))
                        .unwrap_or((0u16, "no reason"));
                    warn!(
                        "WebSocket closed by server: code={}, reason='{}'",
                        code, reason
                    );
                    return Err(connection_error(format!(
                        "WebSocket connection closed by server (code={code}, reason='{reason}')"
                    )));
                }

                ReaderFrame::Error(msg) => {
                    return Err(connection_error(format!(
                        "WebSocket connection closed: {msg}"
                    )));
                }
            }
        }

        Ok((
            LLMResponse {
                content: content_blocks,
                usage,
                rate_limit_info: None,
            },
            response_id,
        ))
    }
}

// ============================================================================
// Free functions: message conversion
// ============================================================================

/// Message content collected for one `message` input item. Assistant text
/// carries its phase label at item level, so a run of text is cut into a new
/// item wherever the label changes.
struct PendingMessage {
    role: &'static str,
    content: Vec<WsContentItem>,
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
        item: WsContentItem,
        phase: Option<MessagePhase>,
        items: &mut Vec<WsInputItem>,
    ) {
        if !self.content.is_empty() && self.phase != phase {
            self.flush(items);
        }
        self.phase = phase;
        self.content.push(item);
    }

    fn flush(&mut self, items: &mut Vec<WsInputItem>) {
        if self.content.is_empty() {
            return;
        }
        items.push(WsInputItem::Message {
            role: self.role.to_string(),
            content: std::mem::take(&mut self.content),
            phase: self.phase.take(),
        });
    }
}

/// Convert one structured message into input items: text (and user images)
/// gather into `message` items, reasoning, tool calls and tool results become
/// items of their own. Shared by history conversion and by the bookkeeping of
/// what the server already holds, so both render a response identically.
fn convert_structured_message(
    role: &MessageRole,
    blocks: &[ContentBlock],
    items: &mut Vec<WsInputItem>,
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
                        WsContentItem::OutputText { text: text.clone() },
                        phase.or(fallback_phase),
                        items,
                    );
                } else {
                    pending.push(WsContentItem::input_text(text.clone()), None, items);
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
                    pending.push(
                        WsContentItem::input_image(format!("data:{media_type};base64,{data}")),
                        None,
                        items,
                    );
                }
            }
            ContentBlock::Thinking { .. } => {
                // Visible thinking has no input representation; the
                // important part is RedactedThinking with encrypted_content.
                pending.flush(items);
            }
            ContentBlock::RedactedThinking {
                id, summary, data, ..
            } => {
                pending.flush(items);
                if !data.is_empty() {
                    let summary_json: Vec<serde_json::Value> = summary
                        .iter()
                        .map(|s| match s {
                            ReasoningSummaryItem::SummaryText { text } => {
                                serde_json::json!({"type": "summary_text", "text": text})
                            }
                        })
                        .collect();
                    items.push(WsInputItem::Reasoning {
                        id: id.clone(),
                        summary: summary_json,
                        encrypted_content: data.clone(),
                    });
                }
            }
            ContentBlock::ToolUse {
                id: tool_id,
                name,
                input,
                ..
            } => {
                pending.flush(items);
                items.push(WsInputItem::FunctionCall {
                    call_id: tool_id.clone(),
                    name: name.clone(),
                    arguments: input.to_string(),
                });
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } => {
                pending.flush(items);
                items.push(WsInputItem::FunctionCallOutput {
                    call_id: tool_use_id.clone(),
                    output: content.into(),
                });
            }
        }
    }

    pending.flush(items);
}

// ============================================================================
// Free function: output conversion (avoids borrow conflicts in process_ws_stream)
// ============================================================================

/// Convert API response output items to internal ContentBlocks.
fn convert_output_items(output: Vec<WsResponseOutputItem>) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    for item in output {
        match item {
            WsResponseOutputItem::Message { content, phase, .. } => {
                for c in content {
                    match c {
                        WsResponseOutputContent::OutputText { text } => {
                            blocks.push(ContentBlock::Text {
                                text,
                                phase,
                                start_time: None,
                                end_time: None,
                            });
                        }
                        // Reported as an error by `process_ws_stream` when
                        // nothing else was answered.
                        WsResponseOutputContent::Refusal { .. } => {}
                    }
                }
            }
            WsResponseOutputItem::Reasoning {
                id,
                summary,
                content,
                encrypted_content,
            } => {
                if let Some(enc) = encrypted_content
                    && !enc.is_empty()
                {
                    let summary_items: Vec<ReasoningSummaryItem> = summary
                        .into_iter()
                        .map(|s| match s {
                            WsReasoningSummary::SummaryText { text } => {
                                ReasoningSummaryItem::SummaryText { text }
                            }
                        })
                        .collect();
                    blocks.push(ContentBlock::RedactedThinking {
                        id,
                        summary: summary_items,
                        data: enc,
                        start_time: None,
                        end_time: None,
                    });
                    continue;
                }
                let visible_text: String = content
                    .into_iter()
                    .map(|c| match c {
                        WsReasoningContent::ReasoningText { text } => text,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                if !visible_text.is_empty() {
                    blocks.push(ContentBlock::Thinking {
                        thinking: visible_text,
                        signature: String::new(),
                        start_time: None,
                        end_time: None,
                    });
                }
            }
            WsResponseOutputItem::FunctionCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                let input: serde_json::Value =
                    serde_json::from_str(&arguments).unwrap_or(serde_json::Value::Null);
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

// ============================================================================
// LLMProvider implementation
// ============================================================================

#[async_trait]
impl LLMProvider for OpenAIResponsesWsClient {
    async fn send_message(
        &mut self,
        request: LLMRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        let policy = self.retry_policy;
        // Retries made under the policy.
        let mut attempts = 0u32;
        // Whether the one reconnect outside the policy was used.
        let mut reconnected = false;

        // Whether the current attempt already forwarded model output to the
        // callback; decides with `retry_after_partial_output` whether a
        // failure may be retried.
        let streamed_output = Arc::new(AtomicBool::new(false));
        let tracking_callback = streaming_callback.map(|cb| {
            let streamed_output = Arc::clone(&streamed_output);
            move |chunk: &StreamingChunk| {
                if is_model_output(chunk) {
                    streamed_output.store(true, Ordering::Relaxed);
                }
                cb(chunk)
            }
        });
        let callback_ref: Option<CallbackRef<'_>> =
            tracking_callback.as_ref().map(|cb| cb as CallbackRef<'_>);

        loop {
            streamed_output.store(false, Ordering::Relaxed);
            // A request that failed on the socket or in the response has
            // dropped its connection, so the next attempt connects anew and
            // sends the full input.
            let mut error = match self.send_ws_request(request.clone(), callback_ref).await {
                Ok(response) => return Ok(response),
                Err(e) => e,
            };

            if let Some(reconnect) = error.downcast_ref::<Reconnect>() {
                // A fresh connection resolves these, so the first one in a
                // request reconnects at once and does not count against the
                // policy. Should it come back on the fresh connection, it
                // is treated like a broken connection.
                if !reconnected && !streamed_output.load(Ordering::Relaxed) {
                    reconnected = true;
                    info!("Reconnecting the WebSocket: {reconnect}");
                    continue;
                }
                error = connection_error(format!("WebSocket connection closed: {reconnect}"));
            }

            if streamed_output.load(Ordering::Relaxed) && !self.retry_after_partial_output {
                warn!("WebSocket request failed after streaming output: {error:#}");
                return Err(error);
            }

            utils::handle_retryable_error::<ResponsesRateLimitInfo>(
                error,
                attempts,
                &policy,
                streaming_callback,
            )
            .await?;
            attempts += 1;
        }
    }

    fn set_retry_policy(&mut self, policy: RetryPolicy) {
        self.retry_policy = policy;
    }
}

// ============================================================================
// Default WebSocket request customizer
// ============================================================================

/// Default request customizer for WebSocket Responses API.
///
/// Uses `OpenAI-Beta: responses_websockets=2026-02-06` to request
/// WebSocket support from the API.
struct WsDefaultRequestCustomizer;

impl RequestCustomizer for WsDefaultRequestCustomizer {
    fn customize_request(&self, _request: &mut serde_json::Value) -> Result<()> {
        Ok(())
    }

    fn get_additional_headers(&self) -> Vec<(String, String)> {
        vec![(
            "OpenAI-Beta".to_string(),
            "responses_websockets=2026-02-06".to_string(),
        )]
    }

    fn customize_url(&self, base_url: &str, _streaming: bool) -> String {
        format!("{base_url}/responses")
    }
}

// ============================================================================
// Codex auth WebSocket request customizer
// ============================================================================

/// Request customizer for WebSocket Responses API with Codex (ChatGPT) auth.
pub struct CodexWsRequestCustomizer;

impl RequestCustomizer for CodexWsRequestCustomizer {
    fn customize_request(&self, _request: &mut serde_json::Value) -> Result<()> {
        Ok(())
    }

    fn get_additional_headers(&self) -> Vec<(String, String)> {
        // ChatGPT backend doesn't need the beta header — the WebSocket
        // endpoint is the native transport.
        vec![]
    }

    fn customize_url(&self, base_url: &str, _streaming: bool) -> String {
        format!("{base_url}/responses")
    }
}

// ============================================================================
// Helper types (duplicated from openai_responses.rs to stay self-contained)
// ============================================================================

#[derive(Debug, Clone)]
struct FunctionCallInfo {
    name: String,
    call_id: String,
}

#[derive(Debug, Default)]
struct ReasoningState {
    /// The summary part being streamed: reasoning item id plus summary index
    /// (one reasoning item can carry several summary parts)
    current_part: Option<(String, Option<u32>)>,
    current_item_content: String,
    completed_items: Vec<ReasoningSummaryItem>,
    reasoning_block_id: Option<String>,
    received_completed_reasoning: bool,
}

// ============================================================================
// Tests
// ============================================================================

/// The start of `text`, at most `max_bytes` long, cut at a character
/// boundary: a byte cut panics when it lands inside a multi-byte character
/// (a prompt with an em dash at byte 1000 took the whole turn down).
fn log_excerpt(text: &str, max_bytes: usize) -> &str {
    &text[..text.floor_char_boundary(max_bytes)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_log_excerpt_never_splits_a_character() {
        // The 1000th byte falls inside the three bytes of '—'.
        let text = format!("{}— and more", "a".repeat(999));
        let excerpt = log_excerpt(&text, 1000);
        assert_eq!(excerpt, "a".repeat(999));
        assert_eq!(log_excerpt("short", 1000), "short");
    }

    #[test]
    fn test_ws_url_conversion() {
        let client = OpenAIResponsesWsClient::new(
            "sk-test".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );
        let url = client.ws_url().unwrap();
        assert!(url.starts_with("wss://"));
        assert!(url.contains("api.openai.com/v1/responses"));
    }

    #[test]
    fn test_ws_url_conversion_http() {
        let client = OpenAIResponsesWsClient::new(
            "sk-test".to_string(),
            "gpt-5".to_string(),
            "http://localhost:8080".to_string(),
        );
        let url = client.ws_url().unwrap();
        assert!(url.starts_with("ws://"));
        assert!(url.contains("localhost:8080/responses"));
    }

    #[test]
    fn test_ws_request_serialization() {
        let req = WsRequest::ResponseCreate(WsResponseCreateRequest {
            model: "gpt-5".to_string(),
            previous_response_id: None,
            input: vec![WsInputItem::Message {
                phase: None,
                role: "user".to_string(),
                content: vec![WsContentItem::input_text("Hello".to_string())],
            }],
            tools: None,
            tool_choice: Some("auto".to_string()),
            parallel_tool_calls: false,
            store: false,
            stream: true,
            prompt_cache_key: None,
        });

        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["type"], "response.create");
        assert_eq!(json["model"], "gpt-5");
        assert!(json.get("instructions").is_none());
        assert_eq!(json["input"][0]["type"], "message");
        assert_eq!(json["input"][0]["role"], "user");
    }

    #[test]
    fn test_ws_request_incremental() {
        let req = WsRequest::ResponseCreate(WsResponseCreateRequest {
            model: "gpt-5".to_string(),
            previous_response_id: Some("resp_abc123".to_string()),
            input: vec![WsInputItem::Message {
                phase: None,
                role: "user".to_string(),
                content: vec![WsContentItem::input_text("Follow-up".to_string())],
            }],
            tools: None,
            tool_choice: None,
            parallel_tool_calls: false,
            store: false,
            stream: true,
            prompt_cache_key: None,
        });

        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["type"], "response.create");
        assert_eq!(json["previous_response_id"], "resp_abc123");
    }

    #[test]
    fn test_delta_computation() {
        let mut client = OpenAIResponsesWsClient::new(
            "sk-test".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        // No previous state => no delta
        let input = vec![WsInputItem::Message {
            phase: None,
            role: "user".to_string(),
            content: vec![WsContentItem::input_text("Hello".to_string())],
        }];
        assert!(client.compute_delta(&input).is_none());

        // Set up previous state
        client.last_response_id = Some("resp_1".to_string());
        client.last_input_items = input.clone();

        // Extend with a new message
        let mut extended = input.clone();
        extended.push(WsInputItem::Message {
            role: "assistant".to_string(),
            content: vec![WsContentItem::OutputText {
                text: "Hi!".to_string(),
            }],
            phase: Some(MessagePhase::FinalAnswer),
        });
        extended.push(WsInputItem::Message {
            role: "user".to_string(),
            content: vec![WsContentItem::input_text("How are you?".to_string())],
            phase: None,
        });

        let result = client.compute_delta(&extended);
        assert!(result.is_some());
        let (prev_id, delta) = result.unwrap();
        assert_eq!(prev_id, "resp_1");
        assert_eq!(delta.len(), 2); // assistant + user messages
    }

    #[test]
    fn test_ws_event_parsing() {
        // response.completed event
        let json = r#"{
            "type": "response.completed",
            "response": {
                "id": "resp_test123",
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 50,
                    "total_tokens": 150,
                    "input_tokens_details": {
                        "cached_tokens": 80
                    }
                }
            }
        }"#;

        let event: WsStreamEvent = serde_json::from_str(json).unwrap();
        assert_eq!(event.event_type, "response.completed");
        assert!(event.response.is_some());
    }

    #[test]
    fn test_ws_wrapped_error_parsing() {
        let json = r#"{
            "type": "error",
            "status": 429,
            "error": {
                "type": "rate_limit_exceeded",
                "message": "Rate limit reached, try again in 5s"
            },
            "headers": {
                "x-codex-primary-used-percent": "100.0"
            }
        }"#;

        let event: WsStreamEvent = serde_json::from_str(json).unwrap();
        assert_eq!(event.event_type, "error");
        assert_eq!(event.status, Some(429));
        assert!(event.error.is_some());
    }

    #[test]
    fn test_output_conversion() {
        let output = vec![
            WsResponseOutputItem::Message {
                phase: None,
                id: Some("msg_1".to_string()),
                role: "assistant".to_string(),
                content: vec![WsResponseOutputContent::OutputText {
                    text: "Hello, world!".to_string(),
                }],
            },
            WsResponseOutputItem::FunctionCall {
                id: Some("fc_1".to_string()),
                call_id: "call_abc".to_string(),
                name: "get_weather".to_string(),
                arguments: r#"{"city": "Berlin"}"#.to_string(),
            },
        ];

        let blocks = convert_output_items(output);
        assert_eq!(blocks.len(), 2);

        match &blocks[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "Hello, world!"),
            _ => panic!("Expected Text block"),
        }

        match &blocks[1] {
            ContentBlock::ToolUse { name, .. } => assert_eq!(name, "get_weather"),
            _ => panic!("Expected ToolUse block"),
        }
    }

    // -------------------------------------------------------------------------
    // phase field tests (WebSocket)
    // -------------------------------------------------------------------------

    fn ws_client() -> OpenAIResponsesWsClient {
        OpenAIResponsesWsClient::new(
            "test_key".to_string(),
            "gpt-5".to_string(),
            "https://api.openai.com/v1".to_string(),
        )
    }

    fn ws_message_phase(item: &WsInputItem) -> Option<MessagePhase> {
        match item {
            WsInputItem::Message { phase, .. } => *phase,
            other => panic!("expected a message item, got {other:?}"),
        }
    }

    /// A pure-text assistant message (no tool use) is a final answer.
    #[test]
    fn test_ws_unlabeled_text_only_message_is_final_answer() {
        let messages = vec![Message::new_assistant("Hello from assistant")];
        let converted = ws_client().convert_messages_with_cache(messages, false);
        assert_eq!(converted.len(), 1);
        assert_eq!(
            ws_message_phase(&converted[0]),
            Some(MessagePhase::FinalAnswer)
        );
    }

    /// Unlabeled assistant text next to a tool call is a preamble.
    #[test]
    fn test_ws_unlabeled_text_next_to_tool_use_is_commentary() {
        let messages = vec![Message::new_assistant_content(vec![
            ContentBlock::new_text("Let me look that up."),
            ContentBlock::new_tool_use("call_1", "search", serde_json::json!({"query": "weather"})),
        ])];
        let converted = ws_client().convert_messages_with_cache(messages, false);
        assert_eq!(converted.len(), 2);
        assert_eq!(
            ws_message_phase(&converted[0]),
            Some(MessagePhase::Commentary)
        );
        assert!(matches!(&converted[1], WsInputItem::FunctionCall { .. }));
    }

    /// User messages never carry a phase.
    #[test]
    fn test_ws_phase_not_set_on_user_messages() {
        let messages = vec![
            Message::new_user("Hello"),
            Message::new_user_content(vec![ContentBlock::new_text("Again")]),
        ];
        let converted = ws_client().convert_messages_with_cache(messages, false);
        assert_eq!(converted.len(), 2);
        assert_eq!(ws_message_phase(&converted[0]), None);
        assert_eq!(ws_message_phase(&converted[1]), None);
    }

    /// The label the model attached to a message wins over the structural
    /// fallback: a commentary message without a tool call stays commentary
    /// when resent.
    #[test]
    fn test_ws_server_phase_round_trips_through_content_blocks() {
        let output = vec![WsResponseOutputItem::Message {
            id: Some("msg_1".to_string()),
            role: "assistant".to_string(),
            content: vec![WsResponseOutputContent::OutputText {
                text: "Ich schaue kurz nach.".to_string(),
            }],
            phase: Some(MessagePhase::Commentary),
        }];
        let blocks = convert_output_items(output);
        assert_eq!(blocks[0].phase(), Some(MessagePhase::Commentary));

        let items = OpenAIResponsesWsClient::response_blocks_to_input_items(&blocks);
        assert_eq!(items.len(), 1);
        assert_eq!(ws_message_phase(&items[0]), Some(MessagePhase::Commentary));

        let history = vec![Message::new_assistant_content(blocks)];
        let converted = ws_client().convert_messages_with_cache(history, false);
        assert_eq!(
            ws_message_phase(&converted[0]),
            Some(MessagePhase::Commentary)
        );
    }

    /// A response holding commentary followed by the final answer stays two
    /// message items, each with its own label.
    #[test]
    fn test_ws_mixed_phases_split_into_separate_message_items() {
        let blocks = vec![
            ContentBlock::new_text("Kurz nachdenken.").with_phase(Some(MessagePhase::Commentary)),
            ContentBlock::new_text("Die Antwort ist vier.")
                .with_phase(Some(MessagePhase::FinalAnswer)),
        ];
        let items = OpenAIResponsesWsClient::response_blocks_to_input_items(&blocks);
        assert_eq!(items.len(), 2);
        assert_eq!(ws_message_phase(&items[0]), Some(MessagePhase::Commentary));
        assert_eq!(ws_message_phase(&items[1]), Some(MessagePhase::FinalAnswer));
    }

    /// The bookkeeping of what the server holds and the rendering of the same
    /// response from history must agree, or the next request loses its
    /// incremental delta.
    #[test]
    fn test_ws_response_bookkeeping_matches_history_rendering() {
        let blocks = vec![
            ContentBlock::RedactedThinking {
                id: "rs_1".to_string(),
                summary: vec![],
                data: "enc".to_string(),
                start_time: None,
                end_time: None,
            },
            ContentBlock::new_text("Let me look that up.")
                .with_phase(Some(MessagePhase::Commentary)),
            ContentBlock::new_tool_use("call_1", "search", serde_json::json!({"query": "x"})),
        ];
        let recorded = OpenAIResponsesWsClient::response_blocks_to_input_items(&blocks);
        let rendered = ws_client()
            .convert_messages_with_cache(vec![Message::new_assistant_content(blocks)], false);
        assert_eq!(
            serde_json::to_value(&recorded).unwrap(),
            serde_json::to_value(&rendered).unwrap()
        );
    }

    /// On the wire the label sits on the message item, never on the
    /// `output_text` content part.
    #[test]
    fn test_ws_phase_serializes_on_the_message_item() {
        let item = WsInputItem::Message {
            role: "assistant".to_string(),
            content: vec![WsContentItem::OutputText {
                text: "done".to_string(),
            }],
            phase: Some(MessagePhase::FinalAnswer),
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["type"], "message");
        assert_eq!(json["phase"], "final_answer");
        assert_eq!(json["content"][0]["type"], "output_text");
        assert!(json["content"][0].get("phase").is_none());

        let user = WsInputItem::Message {
            role: "user".to_string(),
            content: vec![WsContentItem::input_text("hello".to_string())],
            phase: None,
        };
        let json = serde_json::to_value(&user).unwrap();
        assert!(json.get("phase").is_none());
    }

    #[test]
    fn test_ws_tool_result_images_travel_in_function_call_output() {
        let blocks = vec![
            ContentBlock::new_tool_result("call_0", "Clicked"),
            ContentBlock::new_tool_result_with_images(
                "call_1",
                "Screenshot taken",
                vec![crate::types::ToolResultImage {
                    media_type: "image/jpeg".to_string(),
                    base64_data: "QUJD".to_string(),
                }],
            ),
        ];
        let mut items = Vec::new();
        convert_structured_message(&MessageRole::User, &blocks, &mut items);

        assert_eq!(
            serde_json::to_value(&items).unwrap(),
            serde_json::json!([
                {"type": "function_call_output", "call_id": "call_0", "output": "Clicked"},
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": [
                        {"type": "input_text", "text": "Screenshot taken"},
                        {"type": "input_image", "image_url": "data:image/jpeg;base64,QUJD"},
                    ],
                },
            ])
        );
    }

    #[test]
    fn test_ws_user_image_keeps_its_media_type() {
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

    fn ws_items_with_breakpoint(items: &[WsInputItem]) -> Vec<usize> {
        items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| match item {
                WsInputItem::Message { content, .. } => content
                    .iter()
                    .any(|c| {
                        matches!(
                            c,
                            WsContentItem::InputText {
                                prompt_cache_breakpoint: Some(_),
                                ..
                            } | WsContentItem::InputImage {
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
        let client = OpenAIResponsesWsClient::new(
            "test_key".to_string(),
            "gpt-5.6".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        // 10 user messages → markers at message indices 4 and 9 (1:1 items)
        let messages: Vec<Message> = (0..10)
            .map(|i| Message::new_user(format!("Message {i}")))
            .collect();
        let items = client.convert_messages_with_cache(messages, true);
        assert_eq!(ws_items_with_breakpoint(&items), vec![4, 9]);

        // Without explicit caching no markers are placed
        let messages: Vec<Message> = (0..10)
            .map(|i| Message::new_user(format!("Message {i}")))
            .collect();
        let items = client.convert_messages_with_cache(messages, false);
        assert!(ws_items_with_breakpoint(&items).is_empty());
    }

    #[test]
    fn test_system_prompt_leads_input_as_developer_message() {
        let client = OpenAIResponsesWsClient::new(
            "sk-test".to_string(),
            "gpt-6.2-sol".to_string(),
            "https://api.openai.com/v1".to_string(),
        );
        let messages = vec![Message::new_user("Hello".to_string())];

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

    /// Moving cache markers must invalidate the incremental-input delta so
    /// the full input (with markers at their new positions) is resent.
    #[test]
    fn test_moved_cache_marker_invalidates_delta() {
        let mut client = OpenAIResponsesWsClient::new(
            "test_key".to_string(),
            "gpt-5.6".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        let messages: Vec<Message> = (0..10)
            .map(|i| Message::new_user(format!("Message {i}")))
            .collect();
        let prev_items = client.convert_messages_with_cache(messages.clone(), true);
        client.last_response_id = Some("resp_1".to_string());
        client.last_input_items = prev_items;

        // Growing to 12 messages keeps markers at 4 and 9 → strict extension
        let mut extended = messages.clone();
        extended.push(Message::new_user("Message 10"));
        extended.push(Message::new_user("Message 11"));
        let items = client.convert_messages_with_cache(extended, true);
        let delta = client.compute_delta(&items);
        assert!(delta.is_some());
        assert_eq!(delta.unwrap().1.len(), 2);

        // Growing to 15 messages moves markers to 9 and 14 → full resend
        let mut extended = messages;
        for i in 10..15 {
            extended.push(Message::new_user(format!("Message {i}")));
        }
        let items = client.convert_messages_with_cache(extended, true);
        assert_eq!(ws_items_with_breakpoint(&items), vec![9, 14]);
        assert!(client.compute_delta(&items).is_none());
    }

    #[test]
    fn test_model_output_chunks_are_the_ones_a_consumer_acts_on() {
        assert!(is_model_output(&StreamingChunk::Text("a".into())));
        assert!(is_model_output(&StreamingChunk::InputJson {
            content: "{".into(),
            tool_name: None,
            tool_id: None,
        }));
        assert!(!is_model_output(&StreamingChunk::RateLimitClear));
        assert!(!is_model_output(&StreamingChunk::StreamingComplete));
    }

    // -----------------------------------------------------------------------
    // Abandoned responses: what the stream reader establishes about the
    // response it read, with the event flow fed through the reader channel.
    // -----------------------------------------------------------------------

    fn created() -> serde_json::Value {
        serde_json::json!({"type": "response.created", "response": {"id": "resp_1"}})
    }

    fn text_delta(text: &str) -> serde_json::Value {
        serde_json::json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": text})
    }

    fn completed() -> serde_json::Value {
        serde_json::json!({"type": "response.completed", "response": {"id": "resp_1", "output": []}})
    }

    /// Run the stream reader over `events`, keeping the sender alive so the
    /// reader only ever sees frames, never a closed channel.
    async fn read_stream(
        events: Vec<serde_json::Value>,
        callback: Option<CallbackRef<'_>>,
    ) -> (Result<(LLMResponse, Option<String>)>, ResponseProgress) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for event in events {
            tx.send(ReaderFrame::Text(event.to_string())).unwrap();
        }
        let mut progress = ResponseProgress::default();
        let result = OpenAIResponsesWsClient::process_ws_stream(
            &mut rx,
            StreamBounds {
                start: Duration::from_secs(1),
                idle: Duration::from_secs(1),
            },
            callback,
            &mut progress,
        )
        .await;
        (result, progress)
    }

    #[tokio::test]
    async fn test_completed_response_leaves_the_connection_clean() {
        let (result, progress) =
            read_stream(vec![created(), text_delta("Hi"), completed()], None).await;
        let (_, response_id) = result.unwrap();
        assert_eq!(response_id.as_deref(), Some("resp_1"));
        assert!(progress.created);
        assert!(progress.finished, "completed is the terminal event");
    }

    #[tokio::test]
    async fn test_callback_abort_leaves_the_response_unfinished() {
        let interrupt: CallbackRef<'_> = &|_| bail!("Interrupted by user");
        let (result, progress) = read_stream(
            vec![created(), text_delta("Hi"), completed()],
            Some(interrupt),
        )
        .await;
        assert!(result.is_err());
        assert!(progress.created);
        assert!(
            !progress.finished,
            "the server is still streaming this response: the socket must not be reused"
        );
    }

    #[tokio::test]
    async fn test_failed_response_is_terminal() {
        let failed = serde_json::json!({
            "type": "response.failed",
            "response": {"id": "resp_1", "error": {"code": "server_error", "message": "boom"}}
        });
        let (result, progress) = read_stream(vec![created(), failed], None).await;
        assert!(result.is_err());
        assert!(progress.finished, "a failed response sends nothing more");
    }

    #[tokio::test]
    async fn test_refused_response_is_reported_as_a_refusal() {
        let refused_message = serde_json::json!({
            "type": "response.output_item.done",
            "item": {"type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "refusal", "refusal": "I can't help with that."}]}
        });
        let (result, progress) =
            read_stream(vec![created(), refused_message, completed()], None).await;
        let err = result.unwrap_err();
        assert!(err.is::<ProviderRefusal>(), "{err:#}");
        assert_eq!(
            err.to_string(),
            "The provider refused this request: I can't help with that."
        );
        assert!(progress.finished, "the refusal ends the response cleanly");
    }

    #[tokio::test]
    async fn test_content_filtered_response_is_reported_as_a_refusal() {
        let incomplete = serde_json::json!({
            "type": "response.incomplete",
            "response": {"id": "resp_1", "incomplete_details": {"reason": "content_filter"}}
        });
        let (result, _) = read_stream(vec![created(), incomplete], None).await;
        let err = result.unwrap_err();
        assert!(err.is::<ProviderRefusal>(), "{err:#}");
    }

    #[tokio::test]
    async fn test_output_before_created_is_rejected_as_stale() {
        // The tail of a previous, abandoned response arrives before this
        // request's own response.created.
        let (result, progress) = read_stream(
            vec![text_delta("…der alten Antwort."), created(), completed()],
            None,
        )
        .await;
        let err = result.unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<Reconnect>(),
                Some(Reconnect::StaleResponse(_))
            ),
            "a stale stream is retried on a fresh connection: {err:#}"
        );
        assert!(!progress.created);
        assert!(!progress.finished);
    }

    #[test]
    fn test_lifecycle_events_before_created_are_not_stale() {
        assert!(!is_response_output_event("response.in_progress"));
        assert!(!is_response_output_event("response.queued"));
        assert!(is_response_output_event("response.output_item.added"));
        assert!(is_response_output_event(
            "response.function_call_arguments.delta"
        ));
        assert!(is_response_output_event("response.completed"));
    }

    #[test]
    fn test_an_error_frame_naming_no_cause_is_retried() {
        let frame: WsStreamEvent =
            serde_json::from_value(serde_json::json!({"type": "error"})).unwrap();
        let error = error_frame_error(&frame);
        assert!(
            matches!(api_error(&error), ApiError::ServiceError(_)),
            "{error:#}"
        );
    }

    #[test]
    fn test_rejected_incremental_chain_calls_for_a_reconnect() {
        // The wrapped 400 exactly as the server words it.
        let frame: WsStreamEvent = serde_json::from_value(error_frame(
            400,
            "previous_response_not_found",
            "Previous response with id 'resp_00ad' not found.",
        ))
        .unwrap();
        assert!(matches!(
            error_frame_error(&frame).downcast_ref::<Reconnect>(),
            Some(Reconnect::PreviousResponseNotFound(_))
        ));
        // Other client errors stay final.
        let frame: WsStreamEvent =
            serde_json::from_value(error_frame(400, "invalid_request", "bad tool schema")).unwrap();
        let error = error_frame_error(&frame);
        assert!(
            matches!(api_error(&error), ApiError::InvalidRequest(_)),
            "{error:#}"
        );
    }

    // -----------------------------------------------------------------------
    // Retries, against a local WebSocket server
    // -----------------------------------------------------------------------

    /// A frame the test server closes the connection with instead of sending.
    fn close_connection() -> serde_json::Value {
        serde_json::json!({"__test": "close"})
    }

    fn error_frame(status: u16, code: &str, message: &str) -> serde_json::Value {
        serde_json::json!({"type": "error", "status": status,
            "error": {"type": "invalid_request_error", "code": code, "message": message}})
    }

    fn answer(id: &str, text: &str) -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"type": "response.created", "response": {"id": id}}),
            text_delta(text),
            serde_json::json!({"type": "response.output_item.done",
                "item": {"type": "message", "id": "msg_1", "role": "assistant",
                    "content": [{"type": "output_text", "text": text}]}}),
            serde_json::json!({"type": "response.completed", "response": {"id": id, "output": []}}),
        ]
    }

    struct TestServer {
        url: String,
        /// Every `response.create` the server received, in order.
        requests: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        connections: Arc<std::sync::atomic::AtomicUsize>,
    }

    /// A WebSocket server that answers the n-th request (over all
    /// connections) with `replies[n]`; requests beyond the script get a short
    /// answer.
    async fn ws_server(replies: Vec<Vec<serde_json::Value>>) -> TestServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let replies = Arc::new(replies);
        tokio::spawn({
            let requests = requests.clone();
            let connections = connections.clone();
            async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    connections.fetch_add(1, Ordering::SeqCst);
                    let requests = requests.clone();
                    let replies = replies.clone();
                    tokio::spawn(async move {
                        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                        while let Some(Ok(message)) = ws.next().await {
                            let WsMessage::Text(text) = message else {
                                continue;
                            };
                            let index = {
                                let mut requests = requests.lock().unwrap();
                                requests.push(serde_json::from_str(&text).unwrap());
                                requests.len() - 1
                            };
                            let frames = replies
                                .get(index)
                                .cloned()
                                .unwrap_or_else(|| answer("resp_extra", "extra"));
                            for frame in frames {
                                if frame == close_connection() {
                                    let _ = ws.close(None).await;
                                    return;
                                }
                                if ws
                                    .send(WsMessage::Text(frame.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    });
                }
            }
        });
        TestServer {
            url,
            requests,
            connections,
        }
    }

    /// Retries after a second (the shortest wait the policy allows).
    fn quick_retries(max_retries: u32) -> crate::RetryPolicy {
        crate::RetryPolicy {
            max_retries,
            max_delay_secs: 0,
        }
    }

    fn client_for(server: &TestServer, max_retries: u32) -> OpenAIResponsesWsClient {
        let mut client = OpenAIResponsesWsClient::new(
            "sk-test".to_string(),
            "gpt-5".to_string(),
            server.url.clone(),
        );
        client.set_retry_policy(quick_retries(max_retries));
        client
    }

    fn user_request(messages: Vec<Message>) -> LLMRequest {
        LLMRequest {
            messages,
            ..LLMRequest::default()
        }
    }

    /// A callback recording every chunk it sees.
    fn recording_callback() -> (
        StreamingCallback,
        Arc<std::sync::Mutex<Vec<StreamingChunk>>>,
    ) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let callback: StreamingCallback = Box::new({
            let seen = seen.clone();
            move |chunk: &StreamingChunk| {
                seen.lock().unwrap().push(chunk.clone());
                Ok(())
            }
        });
        (callback, seen)
    }

    fn answer_text(response: &LLMResponse) -> String {
        response
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn api_error(error: &anyhow::Error) -> &ApiError {
        error
            .downcast_ref::<ApiErrorContext<crate::openai_responses::ResponsesRateLimitInfo>>()
            .map(|ctx| &ctx.error)
            .or_else(|| error.downcast_ref::<ApiError>())
            .unwrap_or_else(|| panic!("expected a typed API error, got {error:#}"))
    }

    #[tokio::test]
    async fn test_rate_limit_frame_is_retried_after_the_wait_it_names() {
        let rate_limited = serde_json::json!({"type": "error", "status": 429,
            "error": {"type": "rate_limit_exceeded",
                "message": "Rate limit reached. Please try again in 1s."}});
        let server = ws_server(vec![vec![rate_limited], answer("resp_1", "Hello")]).await;
        let mut client = client_for(&server, 2);
        let (callback, seen) = recording_callback();

        let response = client
            .send_message(user_request(vec![Message::new_user("Hi")]), Some(&callback))
            .await
            .unwrap();

        assert_eq!(answer_text(&response), "Hello");
        assert_eq!(server.requests.lock().unwrap().len(), 2);
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().any(|chunk| matches!(
                chunk,
                StreamingChunk::RateLimit {
                    seconds_remaining: 1
                }
            )),
            "the wait is shown as a rate limit: {seen:?}"
        );
    }

    #[test]
    fn test_rate_limit_frame_names_its_wait() {
        let event =
            |frame: serde_json::Value| -> WsStreamEvent { serde_json::from_value(frame).unwrap() };
        let delay = |frame| {
            let error = error_frame_error(&event(frame));
            error
                .downcast_ref::<ApiErrorContext<crate::openai_responses::ResponsesRateLimitInfo>>()
                .and_then(|ctx| ctx.rate_limits.as_ref())
                .map(|limits| limits.get_retry_delay())
        };
        assert_eq!(
            delay(serde_json::json!({"type": "error", "status": 429,
                "error": {"type": "rate_limit_exceeded", "message": "Slow down."},
                "headers": {"retry-after": "7"}})),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            delay(serde_json::json!({"type": "error", "status": 429,
                "error": {"code": "rate_limit_exceeded",
                    "message": "Rate limit reached. Please try again in 1.5s. Visit …"}})),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            delay(serde_json::json!({"type": "error", "status": 429,
                "error": {"code": "rate_limit_exceeded", "message": "try again in 250ms"}})),
            Some(Duration::from_millis(250))
        );
        // Nothing named: the default wait for rate limits.
        assert_eq!(
            delay(serde_json::json!({"type": "error", "status": 429,
                "error": {"message": "Too many requests"}})),
            Some(Duration::from_secs(60))
        );
    }

    #[tokio::test]
    async fn test_server_error_frame_is_retried() {
        let server = ws_server(vec![
            vec![error_frame(500, "server_error", "The server had an error")],
            answer("resp_1", "Hello"),
        ])
        .await;
        let mut client = client_for(&server, 2);
        let (callback, seen) = recording_callback();

        let response = client
            .send_message(user_request(vec![Message::new_user("Hi")]), Some(&callback))
            .await
            .unwrap();

        assert_eq!(answer_text(&response), "Hello");
        assert!(
            seen.lock().unwrap().iter().any(|chunk| matches!(
                chunk,
                StreamingChunk::Retrying {
                    attempt: 1,
                    max_attempts: 2,
                    ..
                }
            )),
            "the retry is announced"
        );
    }

    #[tokio::test]
    async fn test_context_length_exceeded_is_not_retried() {
        let server = ws_server(vec![vec![error_frame(
            400,
            "context_length_exceeded",
            "Your input exceeds the context window of this model.",
        )]])
        .await;
        let mut client = client_for(&server, 2);

        let error = client
            .send_message(user_request(vec![Message::new_user("Hi")]), None)
            .await
            .unwrap_err();

        assert_eq!(server.requests.lock().unwrap().len(), 1, "sent once");
        assert!(
            matches!(api_error(&error), ApiError::InvalidRequest(_)),
            "{error:#}"
        );
        assert!(!error.is::<crate::retry::RetriesExhausted>());
        // The agent loop compacts when the message names the code.
        assert!(
            error.to_string().contains("context_length_exceeded"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn test_context_length_exceeded_in_a_failed_response_is_not_retried() {
        let failed = serde_json::json!({"type": "response.failed",
            "response": {"id": "resp_1", "error": {"code": "context_length_exceeded",
                "message": "Your input exceeds the context window of this model."}}});
        let server = ws_server(vec![vec![created(), failed]]).await;
        let mut client = client_for(&server, 2);

        let error = client
            .send_message(user_request(vec![Message::new_user("Hi")]), None)
            .await
            .unwrap_err();

        assert_eq!(server.requests.lock().unwrap().len(), 1, "sent once");
        assert!(
            matches!(api_error(&error), ApiError::InvalidRequest(_)),
            "{error:#}"
        );
        assert!(
            error.to_string().contains("context_length_exceeded"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn test_the_last_failure_is_marked_exhausted() {
        let server = ws_server(vec![
            vec![close_connection()],
            vec![close_connection()],
            vec![close_connection()],
        ])
        .await;
        let mut client = client_for(&server, 2);

        let error = client
            .send_message(user_request(vec![Message::new_user("Hi")]), None)
            .await
            .unwrap_err();

        assert_eq!(server.requests.lock().unwrap().len(), 3, "1 + max_retries");
        assert!(error.is::<crate::retry::RetriesExhausted>(), "{error:#}");
        assert!(
            matches!(api_error(&error), ApiError::NetworkError(_)),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn test_rejected_incremental_chain_reconnects_with_the_full_input() {
        let server = ws_server(vec![
            answer("resp_1", "Hello"),
            vec![error_frame(
                400,
                "previous_response_not_found",
                "Previous response with id 'resp_1' not found.",
            )],
            answer("resp_2", "Again"),
        ])
        .await;
        let mut client = client_for(&server, 0);
        let (callback, seen) = recording_callback();

        let first = vec![Message::new_user("Hi")];
        let response = client
            .send_message(user_request(first.clone()), Some(&callback))
            .await
            .unwrap();
        let mut second = first;
        second.push(Message::new_assistant_content(response.content));
        second.push(Message::new_user("Once more"));
        let response = client
            .send_message(user_request(second), Some(&callback))
            .await
            .unwrap();

        assert_eq!(answer_text(&response), "Again");
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1]["previous_response_id"], "resp_1");
        assert!(requests[2].get("previous_response_id").is_none());
        assert_eq!(
            requests[2]["input"].as_array().unwrap().len(),
            3,
            "full input"
        );
        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            2,
            "on a fresh connection"
        );
        // Not a provider failure: no retry notice, and the policy's zero
        // retries did not stop it.
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|chunk| matches!(chunk, StreamingChunk::Retrying { .. }))
        );
    }

    #[tokio::test]
    async fn test_reconnects_outside_the_policy_happen_once_per_request() {
        let stale = vec![text_delta("…der alten Antwort.")];
        let server = ws_server(vec![stale.clone(), stale.clone(), stale]).await;
        let mut client = client_for(&server, 0);

        let error = client
            .send_message(user_request(vec![Message::new_user("Hi")]), None)
            .await
            .unwrap_err();

        assert_eq!(
            server.requests.lock().unwrap().len(),
            2,
            "one free reconnect, then the policy (no retries) decides"
        );
        assert!(error.is::<crate::retry::RetriesExhausted>(), "{error:#}");
    }

    #[tokio::test]
    async fn test_a_break_after_output_is_left_to_the_caller() {
        let mut broken = answer("resp_1", "Hel");
        broken.truncate(2); // created, first delta
        broken.push(close_connection());
        let server = ws_server(vec![broken, answer("resp_2", "Hello")]).await;
        let mut client = client_for(&server, 2);
        let (callback, _) = recording_callback();

        let error = client
            .send_message(user_request(vec![Message::new_user("Hi")]), Some(&callback))
            .await
            .unwrap_err();

        // Not streamed a second time into the same callback; the agent loop
        // discards the partial output and sends the request again itself.
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        assert!(!error.is::<crate::retry::RetriesExhausted>(), "{error:#}");
        assert!(
            error.to_string().contains("connection closed"),
            "recognised by the agent loop as a broken stream: {error}"
        );

        // A client that may stream again retries it under the policy.
        let server = ws_server(vec![
            {
                let mut broken = answer("resp_1", "Hel");
                broken.truncate(2);
                broken.push(close_connection());
                broken
            },
            answer("resp_2", "Hello"),
        ])
        .await;
        let mut client = client_for(&server, 2).with_retry_after_partial_output(true);
        let response = client
            .send_message(user_request(vec![Message::new_user("Hi")]), Some(&callback))
            .await
            .unwrap();
        assert_eq!(answer_text(&response), "Hello");
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_an_unanswered_handshake_times_out() {
        // Accepts the TCP connection, then never answers the upgrade.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((tcp, _)) = listener.accept().await {
                held.push(tcp);
            }
        });
        let mut client = OpenAIResponsesWsClient::new("sk-test".into(), "gpt-5".into(), url);
        client.set_retry_policy(quick_retries(0));
        client.connect_timeout = Duration::from_millis(200);

        let started = std::time::Instant::now();
        let error = client
            .send_message(user_request(vec![Message::new_user("Hi")]), None)
            .await
            .unwrap_err();

        assert!(started.elapsed() < Duration::from_secs(5), "bounded");
        assert!(
            matches!(api_error(&error), ApiError::NetworkError(_)),
            "{error:#}"
        );
        assert!(error.is::<crate::retry::RetriesExhausted>(), "{error:#}");
        server.abort();
    }
}
