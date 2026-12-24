//! The response side: output items converted into content blocks, usage,
//! and the refusal a response without usable content stands for.

use crate::types::*;
use anyhow::Result;
use serde::Deserialize;

/// A complete (non-streamed) response.
#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesResponse {
    #[allow(dead_code)]
    id: String,
    output: Vec<OutputItem>,
    #[serde(default)]
    usage: Option<ResponsesUsage>,
    /// `completed`, or `incomplete` when it stopped early.
    #[serde(default)]
    status: Option<String>,
    /// Why the response stopped early, when its status is `incomplete`.
    #[serde(default)]
    incomplete_details: Option<IncompleteDetails>,
}

/// Why a response is `incomplete`, for example `max_output_tokens` or
/// `content_filter`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct IncompleteDetails {
    #[serde(default)]
    reason: Option<String>,
}

impl IncompleteDetails {
    /// The reason from a streamed `response` object, if it has one.
    pub(crate) fn reason_in(response: Option<&serde_json::Value>) -> Option<String> {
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
pub(crate) enum OutputItem {
    Message {
        #[serde(default)]
        #[allow(dead_code)]
        id: Option<String>,
        #[allow(dead_code)]
        role: String,
        content: Vec<OutputContent>,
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
pub(crate) enum OutputContent {
    OutputText {
        text: String,
    },
    /// The model declined to answer; `refusal` is its explanation.
    Refusal {
        refusal: String,
    },
}

/// Reasoning summary item
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ReasoningSummary {
    SummaryText { text: String },
}

/// Reasoning content item
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ReasoningContent {
    ReasoningText { text: String },
}

/// Usage information from the response
#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesUsage {
    input_tokens: u32,
    output_tokens: u32,
    #[allow(dead_code)]
    total_tokens: u32,
    #[serde(default)]
    input_tokens_details: Option<InputTokensDetails>,
    #[serde(default)]
    #[allow(dead_code)]
    output_tokens_details: Option<OutputTokensDetails>,
    /// What the request cost, as OpenRouter reports it; OpenAI sends none.
    #[serde(default)]
    cost: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct InputTokensDetails {
    cached_tokens: u32,
    /// Tokens written to the prompt cache (explicit caching, GPT-5.6+).
    #[serde(default)]
    cache_write_tokens: u32,
}

#[derive(Debug, Deserialize)]
struct OutputTokensDetails {
    #[allow(dead_code)]
    reasoning_tokens: u32,
}

impl ResponsesUsage {
    /// The usage of a streamed `response` object, if it has a valid one.
    pub(crate) fn in_response(response: &serde_json::Value) -> Option<Usage> {
        let usage = response.get("usage")?;
        serde_json::from_value::<Self>(usage.clone())
            .ok()
            .map(|u| u.to_usage())
    }

    /// Convert to the provider-independent `Usage`; OpenAI reports
    /// `input_tokens` inclusive of cached (and cache-write) tokens.
    pub(crate) fn to_usage(&self) -> Usage {
        let (cache_read, cache_write) = self
            .input_tokens_details
            .as_ref()
            .map(|d| (d.cached_tokens, d.cache_write_tokens))
            .unwrap_or((0, 0));
        Usage {
            cost: self.cost,
            ..Usage::with_cache_in_input(
                self.input_tokens,
                self.output_tokens,
                cache_read,
                cache_write,
            )
        }
    }
}

/// The refusal texts in `output`, joined, when a message holds any.
pub(crate) fn output_refusal(output: &[OutputItem]) -> Option<String> {
    let refusals: Vec<&str> = output
        .iter()
        .filter_map(|item| match item {
            OutputItem::Message { content, .. } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|part| match part {
            OutputContent::Refusal { refusal } => Some(refusal.as_str()),
            OutputContent::OutputText { .. } => None,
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

/// The stop reason for the caller, from a response's `status` and
/// `incomplete_details.reason`
/// (https://developers.openai.com/api/reference/resources/responses).
pub(crate) fn stop_reason(
    status: Option<&str>,
    incomplete_reason: Option<&str>,
) -> Option<StopReason> {
    if let Some(reason) = incomplete_reason {
        return Some(match reason {
            "max_output_tokens" => StopReason::OutputLimit,
            "content_filter" => StopReason::Refused,
            other => StopReason::Other(other.to_string()),
        });
    }
    Some(match status? {
        "completed" => StopReason::Finished,
        other => StopReason::Other(other.to_string()),
    })
}

/// The content, usage and stop reason of a complete (non-streamed)
/// response, or the provider's refusal when it answered nothing usable.
pub(crate) fn convert_response(response: ResponsesResponse) -> Result<LLMResponse> {
    let refusal = output_refusal(&response.output);
    let incomplete_reason = response.incomplete_details.and_then(|d| d.reason);
    let content = convert_output(response.output);
    if let Some(refusal) = refusal_error(&content, refusal, incomplete_reason.as_deref()) {
        return Err(refusal.into());
    }
    let usage = response.usage.map_or_else(Usage::zero, |u| u.to_usage());
    Ok(LLMResponse {
        content,
        usage,
        rate_limit_info: None,
        stop_reason: stop_reason(response.status.as_deref(), incomplete_reason.as_deref()),
    })
}

/// Convert Responses API output to internal format
pub(crate) fn convert_output(output: Vec<OutputItem>) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();

    for item in output {
        match item {
            OutputItem::Message { content, phase, .. } => {
                for content_item in content {
                    match content_item {
                        OutputContent::OutputText { text } => {
                            blocks.push(ContentBlock::Text {
                                text,
                                phase,
                                start_time: None,
                                end_time: None,
                            });
                        }
                        // Reported by `output_refusal` when nothing else was
                        // answered.
                        OutputContent::Refusal { .. } => {}
                    }
                }
            }
            OutputItem::Reasoning {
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
                // The summary travels with the encrypted content; without it,
                // it is kept on its own (the next request leaves such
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
            OutputItem::FunctionCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                // Arguments that are not JSON stay what the model sent, so
                // the tool's error and the next request show it its text.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::responses::input::{InputItem, convert_messages};

    #[test]
    fn test_convert_output_with_reasoning() {
        let output = vec![
            OutputItem::Reasoning {
                id: "reasoning_1".to_string(),
                summary: vec![ReasoningSummary::SummaryText {
                    text: "Summary".to_string(),
                }],
                content: vec![ReasoningContent::ReasoningText {
                    text: "Thinking...".to_string(),
                }],
                encrypted_content: None,
            },
            OutputItem::Message {
                phase: None,
                id: Some("msg_1".to_string()),
                role: "assistant".to_string(),
                content: vec![OutputContent::OutputText {
                    text: "Hello!".to_string(),
                }],
            },
        ];

        let converted = convert_output(output);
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
        let output = vec![OutputItem::Reasoning {
            id: "rs_12345".to_string(),
            summary: vec![ReasoningSummary::SummaryText {
                text: "Test summary".to_string(),
            }],
            content: vec![],
            encrypted_content: Some("encrypted_data".to_string()),
        }];

        let converted = convert_output(output);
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

    /// The label the model attached to a message wins over the structural
    /// fallback: a commentary message without a tool call stays commentary
    /// when resent.
    #[test]
    fn test_server_phase_round_trips_through_content_blocks() {
        let output = vec![OutputItem::Message {
            id: Some("msg_1".to_string()),
            role: "assistant".to_string(),
            content: vec![OutputContent::OutputText {
                text: "Ich schaue kurz nach.".to_string(),
            }],
            phase: Some(MessagePhase::Commentary),
        }];
        let blocks = convert_output(output);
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

    #[test]
    fn test_non_streaming_refusals_are_reported() {
        let parse = |body: serde_json::Value| -> ResponsesResponse {
            serde_json::from_value(body).unwrap()
        };
        let refused = parse(serde_json::json!({"id": "resp_1", "output": [
            {"type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "refusal", "refusal": "No."}]}
        ]}));
        let error = convert_response(refused).expect_err("a refusal is an error");
        assert_eq!(error.to_string(), "The provider refused this request: No.");

        let filtered = parse(serde_json::json!({"id": "resp_2", "status": "incomplete",
            "incomplete_details": {"reason": "content_filter"}, "output": []}));
        let error = convert_response(filtered).expect_err("a filtered response is an error");
        assert!(error.is::<ProviderRefusal>());

        // Running out of output tokens is not a refusal.
        let truncated = parse(serde_json::json!({"id": "resp_3", "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"}, "output": []}));
        let truncated = convert_response(truncated).expect("an answer");
        assert_eq!(truncated.stop_reason, Some(StopReason::OutputLimit));
    }

    /// Responses statuses and incomplete reasons, from
    /// https://developers.openai.com/api/reference/resources/responses.
    #[test]
    fn test_stop_reasons_are_mapped() {
        assert_eq!(
            stop_reason(Some("completed"), None),
            Some(StopReason::Finished)
        );
        assert_eq!(
            stop_reason(Some("incomplete"), Some("max_output_tokens")),
            Some(StopReason::OutputLimit)
        );
        assert_eq!(
            stop_reason(Some("incomplete"), Some("content_filter")),
            Some(StopReason::Refused)
        );
        assert_eq!(
            stop_reason(Some("incomplete"), Some("max_messages")),
            Some(StopReason::Other("max_messages".into()))
        );
        assert_eq!(
            stop_reason(Some("incomplete"), None),
            Some(StopReason::Other("incomplete".into()))
        );
        assert_eq!(stop_reason(None, None), None);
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

    #[test]
    fn a_reported_cost_is_kept() {
        let usage: ResponsesUsage = serde_json::from_value(serde_json::json!({
            "input_tokens": 194, "output_tokens": 2, "total_tokens": 196,
            "cost": 0.95, "is_byok": false
        }))
        .unwrap();
        assert_eq!(usage.to_usage().cost, Some(0.95));
        let plain: ResponsesUsage = serde_json::from_value(serde_json::json!({
            "input_tokens": 1, "output_tokens": 2, "total_tokens": 3
        }))
        .unwrap();
        assert_eq!(plain.to_usage().cost, None);
    }

    #[test]
    fn test_convert_message_and_function_call() {
        let output = vec![
            OutputItem::Message {
                phase: None,
                id: Some("msg_1".to_string()),
                role: "assistant".to_string(),
                content: vec![OutputContent::OutputText {
                    text: "Hello, world!".to_string(),
                }],
            },
            OutputItem::FunctionCall {
                id: Some("fc_1".to_string()),
                call_id: "call_abc".to_string(),
                name: "get_weather".to_string(),
                arguments: r#"{"city": "Berlin"}"#.to_string(),
            },
        ];

        let blocks = convert_output(output);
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
}
