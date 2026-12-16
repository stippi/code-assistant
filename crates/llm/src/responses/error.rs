//! Errors the Responses API reports in a stream or a WebSocket frame,
//! classified the same way for both transports.

use crate::RateLimitHandler;
use crate::types::*;
use reqwest::Response;
use std::time::Duration;
use tracing::debug;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_http_rate_limit_info_default_unchanged() {
        // Sanity check: the HTTP 429 path still uses the 60s default when no
        // retry-after header is present. Stream-level errors must not affect
        // this behaviour.
        let info = ResponsesRateLimitInfo::default();
        assert_eq!(info.get_retry_delay(), Duration::from_secs(60));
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
}
