//! Recovery policy: classifies failed LLM requests by the markers the LLM
//! clients attach and by provider error text.

use agent_core::hooks::{RecoveryAction, RecoveryPolicy};
use agent_core::types::EmptyResponse;
use llm::retry::{FailedAfterOutput, RetriesExhausted};
use llm::{ProviderRefusal, RetryPolicy};
use std::time::Duration;

/// Wait before the first retry of a broken stream or an empty answer
/// (doubles on each further one, up to the policy's maximum).
const RETRY_BASE_DELAY: Duration = Duration::from_secs(2);

/// Recovers from oversized prompts by compacting, and sends a request again
/// after a broken stream or an empty answer, as often as `policy` allows.
pub struct DefaultRecovery {
    policy: RetryPolicy,
}

impl DefaultRecovery {
    pub fn new(policy: RetryPolicy) -> Self {
        Self { policy }
    }
}

impl RecoveryPolicy for DefaultRecovery {
    fn classify(&self, error: &anyhow::Error, completed_retries: u32) -> RecoveryAction {
        // The provider refused the request under its usage policy. The same
        // request is refused again, so it is never retried as is; the loop
        // may withhold the newest tool results and continue, or fail and
        // show the reason. Checked first: the explanation is free text that
        // could match the patterns below.
        if error.is::<ProviderRefusal>() {
            return RecoveryAction::Refused;
        }
        match image_limit_error(error) {
            Some(ImageRejection::NoImageInput) => return RecoveryAction::NoImageInput,
            Some(ImageRejection::TooMany { limit }) => {
                return RecoveryAction::TooManyImages { limit };
            }
            None => {}
        }
        if is_prompt_too_long_error(error) {
            return RecoveryAction::ReduceContext;
        }
        // The client already sent it again as often as the policy allows.
        if error.is::<RetriesExhausted>() {
            return RecoveryAction::Fail;
        }
        // The client left a transient failure to us because part of the
        // answer was already shown; the loop discards it and sends again.
        let retryable = error.is::<EmptyResponse>()
            || error.is::<FailedAfterOutput>()
            || is_retryable_streaming_error(error);
        if retryable && self.policy.allows_retry(completed_retries) {
            return RecoveryAction::RetryStream {
                delay: self.policy.backoff(RETRY_BASE_DELAY, completed_retries),
                attempt: completed_retries + 1,
                max_attempts: self.policy.max_retries,
            };
        }
        RecoveryAction::Fail
    }
}

/// Rejections of models that take no image input at all, matched as they
/// are worded.
const NO_IMAGE_INPUT: [&str; 5] = [
    // OpenAI
    "image_url is only supported by certain models",
    // OpenRouter
    "no endpoints found that support image input",
    // vLLM, a text-only model (else "at most 0 image(s) ...", below)
    "is not a multimodal model",
    // Ollama
    "does not support image input",
    "missing data required for image input",
];

/// Why the provider rejected a request for its images.
enum ImageRejection {
    /// The model takes no images, see [`NO_IMAGE_INPUT`]; vLLM: "At most 0
    /// image(s) may be provided in one prompt."
    NoImageInput,
    /// More images than the provider accepts, and the limit when the error
    /// names it:
    /// - OpenAI: "Exceeded maximum number of images (50) allowed in the
    ///   request."
    /// - Azure OpenAI: "Too many images in request: 20, maximum allowed: 10"
    /// - vLLM: "At most 2 image(s) may be provided in one prompt."
    TooMany { limit: Option<usize> },
}

fn image_limit_error(error: &anyhow::Error) -> Option<ImageRejection> {
    let msg = error.to_string().to_lowercase();
    if NO_IMAGE_INPUT.iter().any(|marker| msg.contains(marker)) {
        return Some(ImageRejection::NoImageInput);
    }
    let number_after = |marker: &str| {
        let rest = &msg[msg.find(marker)? + marker.len()..];
        let rest = rest.trim_start_matches(|c: char| !c.is_ascii_digit());
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<usize>().ok()
    };
    if msg.contains("image(s) may be provided in one prompt") {
        return Some(match number_after("at most") {
            Some(0) => ImageRejection::NoImageInput,
            limit => ImageRejection::TooMany { limit },
        });
    }
    if !(msg.contains("number of images") || msg.contains("too many images")) {
        return None;
    }
    let limit = number_after("maximum allowed")
        .or_else(|| number_after("maximum number of images"))
        .filter(|limit| *limit > 0);
    Some(ImageRejection::TooMany { limit })
}

/// Check if an error from the LLM provider indicates the prompt exceeded the
/// model's context limit.
fn is_prompt_too_long_error(error: &anyhow::Error) -> bool {
    let msg = error.to_string().to_lowercase();
    // Anthropic patterns
    msg.contains("prompt is too long")
        || msg.contains("request size exceeds")
        || msg.contains("exceed context limit")
        || msg.contains("exceeds model context")
        // OpenAI patterns
        || msg.contains("context_length_exceeded")
        || msg.contains("maximum context length")
        // Generic patterns
        || msg.contains("too many tokens")
        || msg.contains("request too large")
}

/// Check if an error from the LLM provider is a transient streaming/connection
/// error that is safe to retry (the request itself was valid, only the
/// transport failed mid-stream).
fn is_retryable_streaming_error(error: &anyhow::Error) -> bool {
    let msg = error.to_string().to_lowercase();
    // HTTP chunked transfer errors
    msg.contains("http chunk error")
        || msg.contains("chunk size line")
        || msg.contains("unexpected eof")
        // hyper / reqwest body errors
        || msg.contains("error reading a body from connection")
        || msg.contains("request or response body error")
        // Connection-level errors
        || msg.contains("connection reset")
        || msg.contains("connection closed")
        || msg.contains("broken pipe")
        || msg.contains("connection abort")
        // Timeout errors (read timeouts, not connect timeouts)
        || msg.contains("operation timed out")
        || msg.contains("timed out reading")
        // No data for a while (`llm::streaming`)
        || msg.contains("stream stalled")
        // Server errors that are transient
        || msg.contains("502 bad gateway")
        || msg.contains("503 service")
        || msg.contains("529")
        || msg.contains("overloaded")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_retries() -> DefaultRecovery {
        DefaultRecovery::new(RetryPolicy {
            max_retries: 2,
            max_delay_secs: 300,
        })
    }

    #[test]
    fn oversized_prompt_reduces_context() {
        let err = anyhow::anyhow!("Invalid request: prompt is too long: 500000 tokens");
        assert!(matches!(
            two_retries().classify(&err, 0),
            RecoveryAction::ReduceContext
        ));
    }

    #[test]
    fn failed_openai_responses_are_compacted_or_failed() {
        // What the Responses clients produce for a `response.failed` event.
        let too_long = anyhow::Error::from(llm::ApiError::InvalidRequest(
            "context_length_exceeded: Your input exceeds the context window.".to_string(),
        ));
        assert!(matches!(
            two_retries().classify(&too_long, 0),
            RecoveryAction::ReduceContext
        ));
        // An in-stream `error` event (and a WebSocket error frame) names
        // its type as well.
        let too_long = anyhow::Error::from(llm::ApiError::InvalidRequest(
            "invalid_request_error (context_length_exceeded): Your input exceeds the context \
             window."
                .to_string(),
        ));
        assert!(matches!(
            two_retries().classify(&too_long, 0),
            RecoveryAction::ReduceContext
        ));
        let quota = anyhow::Error::from(llm::ApiError::InvalidRequest(
            "insufficient_quota: You exceeded your quota.".to_string(),
        ));
        assert!(matches!(
            two_retries().classify(&quota, 0),
            RecoveryAction::Fail
        ));
    }

    #[test]
    fn transient_stream_error_retries_with_backoff() {
        let err = anyhow::anyhow!("error reading a body from connection: connection reset");
        match two_retries().classify(&err, 0) {
            RecoveryAction::RetryStream {
                delay,
                attempt,
                max_attempts,
            } => {
                assert_eq!(delay, Duration::from_secs(2));
                assert_eq!(attempt, 1);
                assert_eq!(max_attempts, 2);
            }
            _ => panic!("expected RetryStream"),
        }
        match two_retries().classify(&err, 1) {
            RecoveryAction::RetryStream { delay, attempt, .. } => {
                assert_eq!(delay, Duration::from_secs(4));
                assert_eq!(attempt, 2);
            }
            _ => panic!("expected RetryStream"),
        }
    }

    #[test]
    fn retries_are_bounded() {
        let err = anyhow::anyhow!("connection reset");
        assert!(matches!(
            two_retries().classify(&err, 2),
            RecoveryAction::Fail
        ));
    }

    #[test]
    fn image_limit_errors_compact_with_the_named_limit() {
        let classify = |message: &str| two_retries().classify(&anyhow::anyhow!("{message}"), 0);
        let openai = r#"Invalid request: {"error":{"message":"Exceeded maximum number of images (50) allowed in the request.","param":"input","type":"invalid_request_error"}}"#;
        assert!(matches!(
            classify(openai),
            RecoveryAction::TooManyImages { limit: Some(50) }
        ));
        assert!(matches!(
            classify("Too many images in request: 20, maximum allowed: 10"),
            RecoveryAction::TooManyImages { limit: Some(10) }
        ));
        assert!(matches!(
            classify("request too large: too many images"),
            RecoveryAction::TooManyImages { limit: None }
        ));
    }

    /// A model that takes no images: the request goes again without them.
    #[test]
    fn errors_of_models_without_image_input_are_told_apart() {
        let classify = |message: &str| two_retries().classify(&anyhow::anyhow!("{message}"), 0);
        for message in [
            // OpenAI
            r#"Invalid request: {"error":{"message":"Invalid content type. image_url is only supported by certain models.","type":"invalid_request_error","param":"messages.[2].content.[1].type","code":null}}"#,
            // OpenRouter
            r#"Invalid request: {"error":{"message":"No endpoints found that support image input","code":404}}"#,
            // vLLM, a text-only model
            r#"Invalid request: {"object":"error","message":"At most 0 image(s) may be provided in one prompt.","type":"BadRequestError","code":400}"#,
            r#"Invalid request: {"object":"error","message":"qwen3-coder is not a multimodal model","type":"BadRequestError","code":400}"#,
            // Ollama
            r#"Ollama API error: {"error":"this model does not support image input"}"#,
            r#"Ollama API error: {"error":"this model is missing data required for image input"}"#,
        ] {
            assert!(
                matches!(classify(message), RecoveryAction::NoImageInput),
                "{message}"
            );
        }
        // vLLM names a limit above zero like the other limits
        assert!(matches!(
            classify("At most 2 image(s) may be provided in one prompt."),
            RecoveryAction::TooManyImages { limit: Some(2) }
        ));
    }

    /// Other rejections that mention images are not about image input.
    #[test]
    fn other_image_errors_are_not_image_limits() {
        let classify = |message: &str| two_retries().classify(&anyhow::anyhow!("{message}"), 0);
        for message in [
            "Invalid request: image exceeds 5 MB maximum",
            "Invalid request: Could not process image",
            r#"Invalid request: {"error":{"message":"Invalid 'messages[1].content[1].image_url.url'. Expected a base64-encoded data URL with an image MIME type"}}"#,
            "Invalid request: You uploaded an unsupported image. Please make sure your image is valid.",
            "Invalid request: messages: text content blocks must be non-empty",
        ] {
            assert!(
                !matches!(
                    classify(message),
                    RecoveryAction::TooManyImages { .. } | RecoveryAction::NoImageInput
                ),
                "{message}"
            );
        }
    }

    #[test]
    fn empty_answers_and_stalled_streams_are_retried() {
        for err in [
            anyhow::Error::from(EmptyResponse),
            anyhow::anyhow!("LLM stream stalled: no data received for 300s"),
        ] {
            assert!(
                matches!(
                    two_retries().classify(&err, 0),
                    RecoveryAction::RetryStream { attempt: 1, .. }
                ),
                "{err}"
            );
        }
    }

    #[test]
    fn the_retry_delay_is_capped() {
        let recovery = DefaultRecovery::new(RetryPolicy {
            max_retries: 200,
            max_delay_secs: 30,
        });
        assert!(matches!(
            recovery.classify(&EmptyResponse.into(), 100),
            RecoveryAction::RetryStream { delay, attempt: 101, .. } if delay == Duration::from_secs(30)
        ));
    }

    #[test]
    fn errors_the_client_gave_up_on_are_not_retried_again() {
        let err = anyhow::anyhow!("Service overloaded: overloaded_error")
            .context(RetriesExhausted { retries: 2 });
        assert!(matches!(
            two_retries().classify(&err, 0),
            RecoveryAction::Fail
        ));
    }

    #[test]
    fn websocket_breaks_are_retried_unless_the_client_gave_up() {
        // What the WebSocket Responses client returns when the connection
        // breaks or goes silent.
        let broken = || {
            [
                "WebSocket connection closed by server (code=1006, reason='')",
                "WebSocket connection closed: WebSocket read error: IO error",
                "LLM stream stalled: no data received over the WebSocket for 300s",
            ]
            .map(|message| anyhow::Error::from(llm::ApiError::NetworkError(message.to_string())))
        };
        // After streamed output the client leaves the retry to the loop,
        // which discards what was shown.
        for err in broken() {
            assert!(
                matches!(
                    two_retries().classify(&err, 0),
                    RecoveryAction::RetryStream { attempt: 1, .. }
                ),
                "{err}"
            );
        }
        // Otherwise the client retried it itself and gave up.
        for err in broken() {
            let err = err.context(RetriesExhausted { retries: 2 });
            assert!(
                matches!(two_retries().classify(&err, 0), RecoveryAction::Fail),
                "{err:#}"
            );
        }
    }

    #[test]
    fn failures_handed_over_after_streamed_output_are_retried_within_the_policy() {
        // A client hands over a transient failure (rate limit, server error)
        // that arrived after part of the answer was shown, instead of
        // streaming the answer a second time.
        let handed_over = || {
            [
                llm::ApiError::RateLimit("rate_limit_exceeded: Slow down.".to_string()),
                llm::ApiError::ServiceError("server_error: boom".to_string()),
                llm::ApiError::NetworkError("WebSocket read error: IO error".to_string()),
            ]
            .map(|error| anyhow::Error::from(error).context(FailedAfterOutput))
        };
        for err in handed_over() {
            assert!(
                matches!(
                    two_retries().classify(&err, 0),
                    RecoveryAction::RetryStream { attempt: 1, .. }
                ),
                "{err:#}"
            );
            assert!(
                matches!(two_retries().classify(&err, 2), RecoveryAction::Fail),
                "bounded by the policy: {err:#}"
            );
        }
        // What the client gave up on stays given up.
        for err in handed_over() {
            let err = err.context(RetriesExhausted { retries: 2 });
            assert!(
                matches!(two_retries().classify(&err, 0), RecoveryAction::Fail),
                "{err:#}"
            );
        }
    }

    #[test]
    fn provider_refusals_are_never_retried_as_is() {
        let refusal = ProviderRefusal {
            category: Some("cyber".to_string()),
            // Free text that would otherwise look like a transient error.
            explanation: Some("Blocked; the service is not overloaded.".to_string()),
        };
        for err in [
            anyhow::Error::from(refusal.clone()),
            anyhow::Error::from(refusal).context("request failed"),
        ] {
            assert!(
                matches!(two_retries().classify(&err, 0), RecoveryAction::Refused),
                "{err:#}"
            );
        }
    }

    #[test]
    fn unknown_errors_fail() {
        let err = anyhow::anyhow!("invalid api key");
        assert!(matches!(
            two_retries().classify(&err, 0),
            RecoveryAction::Fail
        ));
    }
}
