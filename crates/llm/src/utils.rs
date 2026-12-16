use crate::{
    ApiError, ApiErrorContext, CallbackRef, ProviderRefusal, RateLimitHandler, RetryPolicy,
    StreamingCallback, StreamingChunk,
    responses::error::response_error,
    retry::{FailedAfterOutput, RetriesExhausted},
};
use anyhow::Result;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::sleep;
use tracing::warn;

/// How long establishing a connection to an LLM endpoint may take; for a
/// WebSocket, including the TLS and upgrade handshakes.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a streaming request may wait for its response to start: the
/// response headers, and then the first chunk. Streaming servers answer right
/// away, so a longer wait means the request is stuck somewhere (VPN, proxy,
/// gateway). Nothing was shown yet at that point, so the request is retried.
pub(crate) const RESPONSE_START_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a streaming response may stay silent between two chunks once it
/// started. Generous, since a model may reason for minutes without emitting
/// anything, but bounded so a connection that silently died surfaces as an
/// error instead of leaving the agent waiting forever.
pub(crate) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Upper bound for short auxiliary requests (token fetches, lookups) whose
/// answer is small and should arrive within seconds.
pub(crate) const SHORT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// HTTP client for LLM providers.
///
/// `reqwest::Client::new()` has no timeouts at all. A connect timeout catches
/// unreachable endpoints; TCP keepalive lets the OS notice dead peers. Reads are
/// bounded per request by [`send_request`] and [`crate::streaming::HttpChunkStream`],
/// since a total timeout would cut off long but healthy streams.
///
/// TLS goes through rustls. By default certificates are checked by the
/// platform verifier (the OS trust store); with only the `tls-webpki-roots`
/// feature the embedded Mozilla roots are used instead.
pub(crate) fn http_client() -> Client {
    let builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .tcp_keepalive(Duration::from_secs(30));
    #[cfg(all(feature = "tls-webpki-roots", not(feature = "tls-native-roots")))]
    let builder = builder.tls_certs_only(
        webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter_map(|der| reqwest::Certificate::from_der(der).ok()),
    );
    builder.build().unwrap_or_else(|e| {
        warn!("Failed to build HTTP client with timeouts, using defaults: {e}");
        Client::new()
    })
}

/// A connected WebSocket, as tokio-tungstenite hands it out.
pub(crate) type WebSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Open a WebSocket connection (Responses API, realtime sessions).
///
/// Left to itself, tokio-tungstenite builds its rustls config from the
/// process-wide default crypto provider. rustls cannot pick one when both
/// aws-lc-rs and ring are compiled in, as in the app (reqwest brings
/// aws-lc-rs, GPUI's reqwest fork ring), and panics instead. For `wss://`
/// URLs the config is therefore built here, naming aws-lc-rs, the provider
/// reqwest uses for HTTPS requests.
///
/// The roots are the ones tokio-tungstenite would load: the OS-native ones
/// with `tls-native-roots`, the embedded Mozilla ones with `tls-webpki-roots`.
/// Without either feature there is no TLS, and `wss://` URLs fail to connect.
///
/// Connecting and both handshakes together may take [`CONNECT_TIMEOUT`];
/// a server that accepts the connection but never answers the upgrade would
/// otherwise keep the caller waiting forever.
pub(crate) async fn connect_websocket(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<(
    WebSocket,
    tokio_tungstenite::tungstenite::handshake::client::Response,
)> {
    connect_websocket_within(request, CONNECT_TIMEOUT).await
}

/// [`connect_websocket`] with another bound than [`CONNECT_TIMEOUT`]. Running
/// out of time is an `ApiError::NetworkError`.
pub(crate) async fn connect_websocket_within(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
    timeout: Duration,
) -> Result<(
    WebSocket,
    tokio_tungstenite::tungstenite::handshake::client::Response,
)> {
    let url = request.uri().to_string();
    tokio::time::timeout(timeout, connect_websocket_unbounded(request))
        .await
        .map_err(|_| {
            ApiError::NetworkError(format!(
                "WebSocket connection to {url} not established within {}s",
                timeout.as_secs_f32()
            ))
        })?
}

async fn connect_websocket_unbounded(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<(
    WebSocket,
    tokio_tungstenite::tungstenite::handshake::client::Response,
)> {
    #[cfg(any(feature = "tls-native-roots", feature = "tls-webpki-roots"))]
    {
        let tls = if request.uri().scheme_str() == Some("wss") {
            Some(websocket_tls()?)
        } else {
            None
        };
        Ok(tokio_tungstenite::connect_async_tls_with_config(request, None, false, tls).await?)
    }
    #[cfg(not(any(feature = "tls-native-roots", feature = "tls-webpki-roots")))]
    Ok(tokio_tungstenite::connect_async_with_config(request, None, false).await?)
}

#[cfg(any(feature = "tls-native-roots", feature = "tls-webpki-roots"))]
fn websocket_tls() -> Result<tokio_tungstenite::Connector> {
    use std::sync::Arc;

    let mut roots = rustls::RootCertStore::empty();
    #[cfg(feature = "tls-native-roots")]
    {
        let native = rustls_native_certs::load_native_certs();
        for error in &native.errors {
            warn!("Could not load a native root certificate: {error}");
        }
        roots.add_parsable_certificates(native.certs);
    }
    #[cfg(feature = "tls-webpki-roots")]
    roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    if roots.is_empty() {
        anyhow::bail!("No root CA certificates found for TLS connections");
    }

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tokio_tungstenite::Connector::Rustls(Arc::new(config)))
}

/// Upper bound for a whole non-streaming request, from connecting until the
/// last byte of the answer.
///
/// Such a request shows nothing until the model has generated the entire
/// answer, so silence says nothing about its health and only a total bound
/// is possible. It must not cut off legitimate work: a reasoning model at
/// high effort that writes a long answer (a compaction summary of a large
/// session) can take many minutes, and the providers' own SDKs allow ten
/// minutes by default. Three times that leaves room for slow models and
/// queueing, and still ends a request whose connection died without the OS
/// noticing (a proxy keeping the TCP connection alive), which would otherwise
/// hang the session forever. The timeout is a network error and is retried
/// under the retry policy.
pub(crate) const NON_STREAMING_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Send a request, mapping transport failures to `ApiError::NetworkError` so
/// the retry logic picks them up. For streaming requests the wait for the
/// response headers is bounded by [`RESPONSE_START_TIMEOUT`] (later chunks
/// by [`crate::streaming::HttpChunkStream`]); a non-streaming request only
/// gets its headers once the whole answer is generated, so it is bounded as a
/// whole by [`NON_STREAMING_TIMEOUT`].
pub(crate) async fn send_request(request: RequestBuilder, streaming: bool) -> Result<Response> {
    let request = bound_request(request, streaming);
    let response = if streaming {
        tokio::time::timeout(RESPONSE_START_TIMEOUT, request.send())
            .await
            .map_err(|_| {
                ApiError::NetworkError(format!(
                    "no response from the LLM within {}s",
                    RESPONSE_START_TIMEOUT.as_secs()
                ))
            })?
    } else {
        request.send().await
    };
    map_send_error(response)
}

/// Send a request without any bound on the answer, for a local server that
/// may first have to load the model and then generate slowly (Ollama).
pub(crate) async fn send_request_unbounded(request: RequestBuilder) -> Result<Response> {
    map_send_error(request.send().await)
}

/// The overall timeout of a non-streaming request; streams are bounded per
/// chunk instead, since a total timeout would cut off long but healthy ones.
fn bound_request(request: RequestBuilder, streaming: bool) -> RequestBuilder {
    if streaming {
        request
    } else {
        request.timeout(NON_STREAMING_TIMEOUT)
    }
}

fn map_send_error(response: reqwest::Result<Response>) -> Result<Response> {
    // reqwest's top-level message alone ("error sending request") hides the
    // cause, e.g. a connect timeout or DNS failure.
    response.map_err(|e| ApiError::NetworkError(error_chain(&e)).into())
}

/// Render an error with all its sources, separated by ": ".
pub(crate) fn error_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// Check if an authentication error is transient and worth retrying.
/// Examples: expired JWT tokens that will be refreshed on the next attempt.
fn is_transient_auth_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("jwt is expired")
        || lower.contains("token expired")
        || lower.contains("token has expired")
        || lower.contains("expired token")
}

/// Check response error and extract rate limit information.
/// Returns Ok(Response) if successful, or an error with rate limit context if not.
pub async fn check_response_error<T: RateLimitHandler + std::fmt::Debug + Send + Sync + 'static>(
    response: Response,
) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }

    let rate_limits = T::from_response(&response);
    let response_text = response
        .text()
        .await
        .map_err(|e| ApiError::NetworkError(e.to_string()))?;

    if status == StatusCode::BAD_REQUEST
        && let Some(refusal) = content_filter_refusal(&response_text)
    {
        return Err(refusal.into());
    }

    Err(ApiErrorContext {
        error: status_error(status, response_text),
        rate_limits: Some(rate_limits),
    }
    .into())
}

/// The provider error an HTTP status stands for; `message` says what failed.
fn status_error(status: StatusCode, message: String) -> ApiError {
    match status {
        StatusCode::TOO_MANY_REQUESTS => ApiError::RateLimit(message),
        StatusCode::UNAUTHORIZED => ApiError::Authentication(message),
        StatusCode::BAD_REQUEST => ApiError::InvalidRequest(message),
        status if status.is_server_error() => ApiError::ServiceError(message),
        _ => ApiError::Unknown(format!("Status {status}: {message}")),
    }
}

/// The provider error in the `error` of an object a provider streams in
/// place of an event, after the response started with status 200:
/// - a numeric `code` or `status` is an HTTP status (Vertex
///   `{"code": 429, "status": "RESOURCE_EXHAUSTED", ...}`, OpenRouter
///   `{"code": 502, ...}`) and is classified like one;
/// - else a `type` / `code` name (Chat Completions
///   `{"type": "server_error", ...}`) goes through the Responses table,
///   [`response_error`];
/// - a bare message (Ollama `{"error": "..."}`) names nothing that blames
///   the request, so it counts as a failure on the server's side.
///
/// The error is returned without rate limit context: a stream carries no
/// `retry-after`.
pub(crate) fn stream_error(error: &serde_json::Value) -> ApiError {
    let text = |name: &str| {
        error
            .get(name)
            .and_then(|value| value.as_str())
            .unwrap_or_default()
    };
    let message = match error {
        serde_json::Value::String(message) => return ApiError::ServiceError(message.clone()),
        _ if !text("message").is_empty() => text("message").to_string(),
        _ => error.to_string(),
    };
    let status = ["code", "status"]
        .into_iter()
        .filter_map(|name| error.get(name)?.as_u64())
        .find_map(|code| StatusCode::from_u16(u16::try_from(code).ok()?).ok());
    match status {
        Some(status) => status_error(status, message),
        None => response_error(text("type"), text("code"), &message),
    }
}

/// The refusal in the body of a rejected request, when the provider's content
/// filter blocked the prompt. Azure OpenAI (also behind AI Core) does not
/// answer such a prompt but rejects it with status 400 and the error code
/// `content_filter`; `innererror.content_filter_result` names the categories
/// that triggered.
fn content_filter_refusal(body: &str) -> Option<ProviderRefusal> {
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = body.get("error")?;
    let inner = error.get("innererror");
    let filtered = error.get("code").and_then(|c| c.as_str()) == Some("content_filter")
        || inner.and_then(|i| i.get("code")).and_then(|c| c.as_str())
            == Some("ResponsibleAIPolicyViolation");
    if !filtered {
        return None;
    }
    let categories: Vec<&str> = inner
        .and_then(|i| i.get("content_filter_result"))
        .and_then(|r| r.as_object())
        .into_iter()
        .flatten()
        .filter(|(_, result)| result.get("filtered").and_then(|f| f.as_bool()) == Some(true))
        .map(|(category, _)| category.as_str())
        .collect();
    Some(ProviderRefusal {
        category: (!categories.is_empty()).then(|| categories.join(", ")),
        explanation: error
            .get("message")
            .and_then(|m| m.as_str())
            .map(str::to_string),
    })
}

/// Handle retryable errors and rate limiting for LLM providers: waits and
/// returns `Ok` when the request should be sent again, else the error to
/// give up with — marked [`RetriesExhausted`] when it was retryable but the
/// policy allows no further retry, so the agent loop does not retry it on
/// top.
///
/// `attempts` counts the retries already made; `policy` bounds their number
/// and the wait before each. If a streaming_callback is provided, rate limit
/// notifications will be sent to the UI.
pub async fn handle_retryable_error<
    T: RateLimitHandler + std::fmt::Debug + Send + Sync + 'static,
>(
    error: anyhow::Error,
    attempts: u32,
    policy: &RetryPolicy,
    streaming_callback: Option<&StreamingCallback>,
) -> anyhow::Result<()> {
    if retry_after_wait::<T>(&error, attempts, policy, streaming_callback).await {
        return Ok(());
    }
    if is_retryable::<T>(&error) {
        return Err(error.context(RetriesExhausted { retries: attempts }));
    }
    Err(error)
}

/// What a client's retry loop does with a failed attempt: before any model
/// output reached the callback, the same as [`handle_retryable_error`];
/// after, it never sends the request again itself (the answer would stream
/// a second time into the same view) and hands the error to the caller,
/// marked [`FailedAfterOutput`] when it was worth retrying, so the agent loop
/// discards the partial output and retries.
pub(crate) async fn retry_unless_streamed<
    T: RateLimitHandler + std::fmt::Debug + Send + Sync + 'static,
>(
    error: anyhow::Error,
    streamed_output: bool,
    attempts: u32,
    policy: &RetryPolicy,
    streaming_callback: Option<&StreamingCallback>,
) -> anyhow::Result<()> {
    if !streamed_output {
        return handle_retryable_error::<T>(error, attempts, policy, streaming_callback).await;
    }
    warn!("Request failed after streaming output, not retrying it here: {error:#}");
    if is_retryable::<T>(&error) {
        return Err(error.context(FailedAfterOutput));
    }
    Err(error)
}

/// Notes whether model output (text, thinking, tool input) reached a
/// streaming callback during one attempt, for [`retry_unless_streamed`].
#[derive(Debug, Default, Clone)]
pub(crate) struct OutputTracker(Arc<AtomicBool>);

impl OutputTracker {
    /// `callback`, noting each chunk of model output that passes.
    pub(crate) fn track<'a>(
        &self,
        callback: CallbackRef<'a>,
    ) -> impl Fn(&StreamingChunk) -> anyhow::Result<()> + Send + Sync + 'a {
        let streamed = Arc::clone(&self.0);
        move |chunk: &StreamingChunk| {
            if is_model_output(chunk) {
                streamed.store(true, Ordering::Relaxed);
            }
            callback(chunk)
        }
    }

    /// Start a new attempt.
    pub(crate) fn reset(&self) {
        self.0.store(false, Ordering::Relaxed);
    }

    /// Whether the current attempt forwarded model output.
    pub(crate) fn streamed_output(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Chunks that carry model output the caller may already have shown or acted
/// on (as opposed to rate-limit notices and lifecycle markers).
fn is_model_output(chunk: &StreamingChunk) -> bool {
    matches!(
        chunk,
        StreamingChunk::Text(_)
            | StreamingChunk::Thinking(_)
            | StreamingChunk::InputJson { .. }
            | StreamingChunk::ReasoningSummaryDelta(_)
    )
}

/// The provider error behind `error`, with its rate limit context.
fn api_error<T: RateLimitHandler + std::fmt::Debug + Send + Sync + 'static>(
    error: &anyhow::Error,
) -> Option<(&ApiError, Option<&T>)> {
    if let Some(ctx) = error.downcast_ref::<ApiErrorContext<T>>() {
        Some((&ctx.error, ctx.rate_limits.as_ref()))
    } else {
        // Raised before a response arrived (connect failure, timeout while
        // waiting for headers), so there is no rate limit context.
        error.downcast_ref::<ApiError>().map(|e| (e, None))
    }
}

fn is_retryable<T: RateLimitHandler + std::fmt::Debug + Send + Sync + 'static>(
    error: &anyhow::Error,
) -> bool {
    match api_error::<T>(error) {
        Some((ApiError::Authentication(msg), _)) => is_transient_auth_error(msg),
        Some((
            ApiError::RateLimit(_)
            | ApiError::ServiceError(_)
            | ApiError::NetworkError(_)
            | ApiError::Overloaded(_),
            _,
        )) => true,
        _ => false,
    }
}

/// Wait before the next retry when `error` is retryable and the policy
/// allows one; false when not, or when the user cancelled while waiting.
async fn retry_after_wait<T: RateLimitHandler + std::fmt::Debug + Send + Sync + 'static>(
    error: &anyhow::Error,
    attempts: u32,
    policy: &RetryPolicy,
    streaming_callback: Option<&StreamingCallback>,
) -> bool {
    let Some((api_error, rate_limits)) = api_error::<T>(error) else {
        return false;
    };
    if !is_retryable::<T>(error) {
        warn!("Unhandled error (attempt {attempts}): {error:?}");
        return false;
    }
    if !policy.allows_retry(attempts) {
        warn!("Giving up after {attempts} retries: {error}");
        return false;
    }
    if let ApiError::RateLimit(_) = api_error {
        // The provider's own wait (headers), else a minute; doubled for
        // each further retry.
        let base = rate_limits
            .map(|rate_limits| rate_limits.get_retry_delay())
            .unwrap_or(Duration::from_secs(60));
        let delay = policy.backoff(base, attempts);
        warn!(
            "Rate limit hit (retry {}), waiting {} seconds",
            attempts + 1,
            delay.as_secs()
        );
        return wait_rate_limit(delay, streaming_callback).await;
    }
    let delay = policy.backoff(Duration::from_secs(1), attempts.saturating_sub(1));
    warn!(
        "Error: {} (retry {}), retrying in {} seconds",
        error,
        attempts + 1,
        delay.as_secs()
    );
    announce_retry(api_error, attempts, policy, delay, streaming_callback).await
}

/// Wait out a rate limit, showing a countdown when there is a callback.
/// Returns false if the user cancelled while waiting.
async fn wait_rate_limit(delay: Duration, streaming_callback: Option<&StreamingCallback>) -> bool {
    let Some(callback) = streaming_callback else {
        sleep(delay).await;
        return true;
    };
    let delay_secs = delay.as_secs();
    let _ = callback(&StreamingChunk::RateLimit {
        seconds_remaining: delay_secs,
    });

    // Count down with precise timing
    let start_time = std::time::Instant::now();
    let mut next_update = start_time + Duration::from_secs(1);
    while start_time.elapsed() < delay {
        // Sleep until the next update time, accounting for callback execution time
        let now = std::time::Instant::now();
        if now < next_update {
            sleep(next_update - now).await;
        }

        let remaining_secs = delay_secs.saturating_sub(start_time.elapsed().as_secs());
        if callback(&StreamingChunk::RateLimit {
            seconds_remaining: remaining_secs,
        })
        .is_err()
        {
            // User requested streaming to cancel, exit the wait loop
            let _ = callback(&StreamingChunk::RateLimitClear);
            return false;
        }
        next_update += Duration::from_secs(1);
    }

    let _ = callback(&StreamingChunk::RateLimitClear);
    true
}

/// Tell the UI that the request is sent again, then wait `delay`.
/// Returns false if the user cancelled.
async fn announce_retry(
    error: &ApiError,
    attempts: u32,
    policy: &RetryPolicy,
    delay: Duration,
    streaming_callback: Option<&StreamingCallback>,
) -> bool {
    if let Some(callback) = streaming_callback {
        let chunk = StreamingChunk::Retrying {
            reason: error.to_string(),
            attempt: attempts + 1,
            max_attempts: policy.max_retries,
        };
        if callback(&chunk).is_err() {
            return false;
        }
    }
    sleep(delay).await;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The body Azure OpenAI rejects a filtered prompt with.
    fn azure_prompt_filtered() -> serde_json::Value {
        serde_json::json!({"error": {
            "message": "The response was filtered due to the prompt triggering \
                        Azure OpenAI's content management policy.",
            "type": null, "param": "prompt", "code": "content_filter", "status": 400,
            "innererror": {
                "code": "ResponsibleAIPolicyViolation",
                "content_filter_result": {
                    "hate": {"filtered": false, "severity": "safe"},
                    "jailbreak": {"filtered": true, "detected": true},
                    "violence": {"filtered": false, "severity": "safe"}
                }
            }
        }})
    }

    #[test]
    fn azure_content_filter_rejection_is_a_refusal() {
        let refusal = content_filter_refusal(&azure_prompt_filtered().to_string())
            .expect("a filtered prompt is a refusal");
        assert_eq!(refusal.category.as_deref(), Some("jailbreak"));
        assert_eq!(
            refusal.to_string(),
            "The provider refused this request (jailbreak content policy): The response was \
             filtered due to the prompt triggering Azure OpenAI's content management policy."
        );
    }

    #[test]
    fn other_bad_requests_are_not_refusals() {
        for body in [
            r#"{"error": {"message": "Invalid tool schema", "code": "invalid_request_error"}}"#,
            r#"{"type": "error", "error": {"type": "invalid_request_error", "message": "x"}}"#,
            "tool_choice is only allowed when tools are specified",
        ] {
            assert!(content_filter_refusal(body).is_none(), "{body}");
        }
    }

    /// Error objects in a stream are classified like the HTTP error of the
    /// same kind.
    #[test]
    fn stream_errors_are_classified_like_http_errors() {
        use serde_json::json;
        let kind = |error: serde_json::Value| match stream_error(&error) {
            ApiError::RateLimit(m) => ("rate limit", m),
            ApiError::ServiceError(m) => ("service", m),
            ApiError::Overloaded(m) => ("overloaded", m),
            ApiError::InvalidRequest(m) => ("invalid", m),
            ApiError::Authentication(m) => ("auth", m),
            other => ("other", other.to_string()),
        };
        // Vertex
        assert_eq!(
            kind(json!({"code": 429, "message": "Quota exceeded", "status": "RESOURCE_EXHAUSTED"})),
            ("rate limit", "Quota exceeded".to_string())
        );
        assert_eq!(
            kind(json!({"code": 503, "message": "The model is overloaded."})).0,
            "service"
        );
        assert_eq!(
            kind(json!({"code": 400, "message": "Request contains an invalid argument."})).0,
            "invalid"
        );
        // OpenRouter
        assert_eq!(
            kind(json!({"code": 502, "message": "Provider down"})).0,
            "service"
        );
        // Chat Completions
        assert_eq!(
            kind(
                json!({"message": "The server had an error", "type": "server_error",
                "param": null, "code": null})
            ),
            (
                "service",
                "server_error: The server had an error".to_string()
            )
        );
        assert_eq!(
            kind(json!({"message": "Slow down", "type": "rate_limit_error", "code": "slow_down"}))
                .0,
            "rate limit"
        );
        assert_eq!(
            kind(
                json!({"message": "Too long", "type": "invalid_request_error",
                "code": "context_length_exceeded"})
            ),
            (
                "invalid",
                "invalid_request_error (context_length_exceeded): Too long".to_string()
            )
        );
        // Ollama
        assert_eq!(
            kind(json!("model runner has unexpectedly stopped")),
            (
                "service",
                "model runner has unexpectedly stopped".to_string()
            )
        );
        // Nothing to go by
        assert_eq!(kind(json!({})), ("service", "{}".to_string()));
    }

    #[derive(Debug)]
    struct NoRateLimits;

    impl RateLimitHandler for NoRateLimits {
        fn from_response(_response: &Response) -> Self {
            NoRateLimits
        }
        fn get_retry_delay(&self) -> Duration {
            Duration::ZERO
        }
        fn log_status(&self) {}
    }

    /// A copy of a test error, which carries one `ApiError` or plain text.
    fn clone(error: &anyhow::Error) -> anyhow::Error {
        match error.downcast_ref::<ApiError>() {
            Some(ApiError::NetworkError(m)) => ApiError::NetworkError(m.clone()).into(),
            Some(ApiError::RateLimit(m)) => ApiError::RateLimit(m.clone()).into(),
            Some(ApiError::InvalidRequest(m)) => ApiError::InvalidRequest(m.clone()).into(),
            _ => anyhow::anyhow!("{error:#}"),
        }
    }

    #[tokio::test]
    async fn giving_up_on_a_retryable_error_marks_it_exhausted() {
        let policy = three_retries();
        let error: anyhow::Error = ApiError::NetworkError("connection reset".into()).into();
        let given_up = handle_retryable_error::<NoRateLimits>(error, 3, &policy, None)
            .await
            .unwrap_err();
        assert!(given_up.is::<RetriesExhausted>(), "{given_up:#}");
        assert!(given_up.is::<ApiError>(), "the cause stays reachable");

        let error: anyhow::Error = ApiError::InvalidRequest("bad".into()).into();
        let given_up = handle_retryable_error::<NoRateLimits>(error, 0, &policy, None)
            .await
            .unwrap_err();
        assert!(!given_up.is::<RetriesExhausted>(), "never retryable");
    }

    /// Three retries without waiting.
    fn three_retries() -> RetryPolicy {
        RetryPolicy {
            max_retries: 3,
            max_delay_secs: 0,
        }
    }

    #[tokio::test]
    async fn bare_network_errors_are_retried() {
        let error: anyhow::Error = ApiError::NetworkError("connection reset".into()).into();
        let policy = three_retries();
        assert!(
            handle_retryable_error::<NoRateLimits>(clone(&error), 0, &policy, None)
                .await
                .is_ok()
        );
        assert!(
            handle_retryable_error::<NoRateLimits>(clone(&error), 3, &policy, None)
                .await
                .is_err()
        );

        // Context added on the way up must not hide the error.
        let error = error.context("LLM request failed");
        assert!(
            handle_retryable_error::<NoRateLimits>(clone(&error), 1, &policy, None)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn retries_are_announced_and_can_be_cancelled() {
        use std::sync::{Arc, Mutex};

        let seen = Arc::new(Mutex::new(Vec::new()));
        let callback: StreamingCallback = Box::new({
            let seen = seen.clone();
            move |chunk: &StreamingChunk| {
                if let StreamingChunk::Retrying {
                    reason,
                    attempt,
                    max_attempts,
                } = chunk
                {
                    seen.lock()
                        .unwrap()
                        .push((reason.clone(), *attempt, *max_attempts));
                }
                Ok(())
            }
        });
        let error: anyhow::Error = ApiError::NetworkError("connection reset".into()).into();
        let policy = three_retries();
        assert!(
            handle_retryable_error::<NoRateLimits>(clone(&error), 0, &policy, Some(&callback))
                .await
                .is_ok()
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("Network error: connection reset".to_string(), 1, 3)]
        );

        // A stop request (callback error) ends the retry loop.
        let cancelled: StreamingCallback =
            Box::new(|_: &StreamingChunk| Err(anyhow::anyhow!("stopped")));
        assert!(
            handle_retryable_error::<NoRateLimits>(clone(&error), 0, &policy, Some(&cancelled))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn other_errors_are_not_retried() {
        let error = anyhow::anyhow!("LLM stream stalled: no data received for 300s");
        let policy = three_retries();
        assert!(
            handle_retryable_error::<NoRateLimits>(clone(&error), 0, &policy, None)
                .await
                .is_err()
        );

        let error: anyhow::Error = ApiError::InvalidRequest("bad".into()).into();
        assert!(
            handle_retryable_error::<NoRateLimits>(clone(&error), 0, &policy, None)
                .await
                .is_err()
        );
    }

    #[test]
    fn only_non_streaming_requests_get_an_overall_bound() {
        let client = Client::new();
        let bounded = bound_request(client.post("http://localhost/"), false)
            .build()
            .unwrap();
        assert_eq!(bounded.timeout(), Some(&NON_STREAMING_TIMEOUT));
        // Streams are bounded per chunk instead; a total timeout would cut
        // off long but healthy ones.
        let streaming = bound_request(client.post("http://localhost/"), true)
            .build()
            .unwrap();
        assert_eq!(streaming.timeout(), None);
    }

    #[test]
    fn model_output_chunks_are_the_ones_a_consumer_acts_on() {
        assert!(is_model_output(&StreamingChunk::Text("a".into())));
        assert!(is_model_output(&StreamingChunk::InputJson {
            content: "{".into(),
            tool_name: None,
            tool_id: None,
        }));
        assert!(!is_model_output(&StreamingChunk::RateLimitClear));
        assert!(!is_model_output(&StreamingChunk::StreamingComplete));
    }

    #[test]
    fn error_chain_lists_all_causes() {
        let inner = std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
        let outer = anyhow::Error::new(inner).context("error sending request");
        let outer: &dyn std::error::Error = outer.as_ref();
        assert_eq!(error_chain(outer), "error sending request: timed out");
    }
}
