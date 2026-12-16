use crate::{
    LLMProvider, StreamingCallback, StreamingChunk, streaming::LineReader, types::*, utils,
};
use anyhow::Result;
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

#[derive(Debug, Serialize)]
struct OllamaRequest {
    model: String,
    messages: Vec<OllamaMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct OllamaMessage {
    #[serde(default)]
    role: String,
    content: String,
    #[serde(default)]
    thinking: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    images: Option<Vec<String>>,
    tool_calls: Option<Vec<OllamaToolCall>>,
}

#[derive(Debug, Deserialize)]
struct OllamaResponse {
    #[serde(default)]
    message: OllamaMessage,
    /// Why the answer ended, in the final (`done`) line.
    #[serde(default)]
    done_reason: Option<String>,
    #[serde(default)]
    done: bool,
    /// Sent in place of a chunk when the answer fails after it started.
    #[serde(default)]
    error: Option<serde_json::Value>,
    #[serde(default)]
    prompt_eval_count: u32,
    #[serde(default)]
    eval_count: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct OllamaToolCall {
    function: OllamaFunction,
}

#[derive(Debug, Serialize, Deserialize)]
struct OllamaFunction {
    name: String,
    arguments: serde_json::Value,
}

/// The stop reason for the caller, from Ollama's `done_reason`: `stop` or
/// `length` (https://docs.ollama.com/api/chat; set in the server's
/// `llm.DoneReason`).
fn stop_reason(done_reason: Option<&str>) -> Option<StopReason> {
    Some(match done_reason? {
        "stop" => StopReason::Finished,
        "length" => StopReason::OutputLimit,
        other => StopReason::Other(other.to_string()),
    })
}

pub struct OllamaClient {
    client: Client,
    base_url: String,
    model: String,
    // Custom model configuration to merge into API requests
    custom_config: Option<serde_json::Value>,
}

impl OllamaClient {
    pub fn default_base_url() -> String {
        "http://localhost:11434".to_string()
    }

    pub fn new(model: String, base_url: String) -> Self {
        Self {
            client: utils::http_client(),
            base_url,
            model,
            custom_config: None,
        }
    }

    /// Set custom model configuration to be merged into API requests
    pub fn with_custom_config(mut self, custom_config: serde_json::Value) -> Self {
        self.custom_config = Some(custom_config);
        self
    }

    fn get_url(&self) -> String {
        format!("{}/api/chat", self.base_url)
    }

    fn convert_message(message: &Message) -> Vec<OllamaMessage> {
        match &message.content {
            MessageContent::Text(text) => {
                vec![OllamaMessage {
                    role: match message.role {
                        MessageRole::User => "user".to_string(),
                        MessageRole::Assistant => "assistant".to_string(),
                    },
                    content: text.clone(),
                    thinking: "".to_string(),
                    images: None,
                    tool_calls: None,
                }]
            }
            MessageContent::Structured(blocks) => Self::convert_structured_content(message, blocks),
        }
    }

    fn convert_structured_content(
        message: &Message,
        blocks: &[ContentBlock],
    ) -> Vec<OllamaMessage> {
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

    fn convert_assistant_message(blocks: &[ContentBlock]) -> Vec<OllamaMessage> {
        let mut content_parts = Vec::new();
        let mut thinking_parts = Vec::new();
        let mut tool_calls = Vec::new();
        let mut images = Vec::new();

        for block in blocks {
            match block {
                ContentBlock::Text { text, .. } => content_parts.push(text.clone()),
                ContentBlock::Image { data, .. } => images.push(data.clone()),
                ContentBlock::ToolUse { name, input, .. } => {
                    tool_calls.push(OllamaToolCall {
                        function: OllamaFunction {
                            name: name.clone(),
                            arguments: tool_input_object(input),
                        },
                    });
                }
                ContentBlock::Thinking { thinking, .. } => thinking_parts.push(thinking.clone()),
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

        vec![OllamaMessage {
            role: "assistant".to_string(),
            content: content_parts.join("\n\n"),
            thinking: thinking_parts.join("\n\n"),
            images: if images.is_empty() {
                None
            } else {
                Some(images)
            },
            tool_calls: if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
        }]
    }

    fn convert_user_message(blocks: &[ContentBlock]) -> Vec<OllamaMessage> {
        let mut messages = Vec::new();
        let mut current_content = Vec::new();
        let mut current_images = Vec::new();

        for block in blocks {
            match block {
                ContentBlock::ToolResult { content, .. } => {
                    // Add previous user content as separate message if any
                    if !current_content.is_empty() || !current_images.is_empty() {
                        messages.push(OllamaMessage {
                            role: "user".to_string(),
                            content: current_content.join("\n\n"),
                            thinking: "".to_string(),
                            images: if current_images.is_empty() {
                                None
                            } else {
                                Some(current_images.clone())
                            },
                            tool_calls: None,
                        });
                        current_content.clear();
                        current_images.clear();
                    }

                    // ToolResult as separate "tool" message; images (screenshots)
                    // ride along like on a user message
                    messages.push(OllamaMessage {
                        role: "tool".to_string(),
                        content: content.text_content().to_string(),
                        thinking: "".to_string(),
                        images: content.has_images().then(|| {
                            content
                                .images()
                                .iter()
                                .map(|image| image.base64_data.clone())
                                .collect()
                        }),
                        tool_calls: None,
                    });
                }
                ContentBlock::Text { text, .. } => current_content.push(text.clone()),
                ContentBlock::Image { data, .. } => current_images.push(data.clone()),
                ContentBlock::Thinking { thinking, .. } => current_content.push(thinking.clone()),
                ContentBlock::RedactedThinking { .. } => {
                    // Ignore redacted thinking blocks
                }
                _ => {
                    warn!("Unexpected content block type in user message: {:?}", block);
                }
            }
        }

        // Add remaining user content if any
        if !current_content.is_empty() || !current_images.is_empty() {
            messages.push(OllamaMessage {
                role: "user".to_string(),
                content: current_content.join("\n\n"),
                thinking: "".to_string(),
                images: if current_images.is_empty() {
                    None
                } else {
                    Some(current_images)
                },
                tool_calls: None,
            });
        }

        messages
    }

    async fn try_send_request(
        &self,
        request: &OllamaRequest,
        request_id: u64,
    ) -> Result<LLMResponse> {
        let mut request_json = serde_json::to_value(request)?;

        // Apply custom model configuration if present
        if let Some(ref custom_config) = self.custom_config {
            request_json = crate::config_merge::merge_patch(request_json, custom_config.clone());
        }

        debug!("Sending request to Ollama: '{}'", request_json);

        // Not bounded like hosted APIs: a local server may first load the
        // model, and then generate slowly on modest hardware.
        let response =
            utils::send_request_unbounded(self.client.post(self.get_url()).json(&request_json))
                .await?;

        // Store status code before consuming response
        let status = response.status();

        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(
                "Ollama request failed: Status {status}, Error: {error_text}",
            ));
        }

        let ollama_response: OllamaResponse = response
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to parse Ollama response: {e}"))?;

        let mut content = Vec::new();
        let stop_reason = stop_reason(ollama_response.done_reason.as_deref());

        if !ollama_response.message.content.is_empty() {
            content.push(ContentBlock::Text {
                text: ollama_response.message.content,
                phase: None,
                start_time: None,
                end_time: None,
            });
        }

        if let Some(tool_calls) = ollama_response.message.tool_calls {
            for (index, tool_call) in tool_calls.into_iter().enumerate() {
                content.push(ContentBlock::ToolUse {
                    id: format!("tool-{}-{}", request_id, index + 1),
                    name: tool_call.function.name,
                    input: tool_call.function.arguments,
                    thought_signature: None,
                    start_time: None,
                    end_time: None,
                });
            }
        }

        Ok(LLMResponse {
            content,
            usage: Usage {
                input_tokens: ollama_response.prompt_eval_count,
                output_tokens: ollama_response.eval_count,
                // Ollama doesn't support caching, so these fields are 0
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
            },
            rate_limit_info: None,
            stop_reason,
        })
    }

    async fn try_send_request_streaming(
        &self,
        request: &OllamaRequest,
        request_id: u64,
        streaming_callback: &StreamingCallback,
    ) -> Result<LLMResponse> {
        let mut request_json = serde_json::to_value(request)?;

        // Apply custom model configuration if present
        if let Some(ref custom_config) = self.custom_config {
            request_json = crate::config_merge::merge_patch(request_json, custom_config.clone());
        }

        debug!("Sending request to Ollama: '{}'", request_json);

        // Not bounded like hosted APIs: a local server may first load the model.
        let response =
            utils::send_request_unbounded(self.client.post(self.get_url()).json(&request_json))
                .await?;

        // Store status code before consuming response
        let status = response.status();
        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(
                "Ollama request failed: Status {status}, Error: {error_text}",
            ));
        }

        let mut content_blocks: Vec<ContentBlock> = Vec::new();
        let mut tool_counter = 0;
        let mut final_eval_counts = (0u32, 0u32); // (prompt_eval_count, eval_count)
        let mut done_reason = None;
        let mut stopped_by_callback = false;

        // A local server may load the model before it answers, so allow it
        // the idle timeout for the first chunk.
        let mut chunk_stream = crate::streaming::HttpChunkStream::new(response)
            .with_first_chunk_timeout(utils::STREAM_IDLE_TIMEOUT);
        let mut lines = LineReader::new(&mut chunk_stream);
        /// Take one line of the stream into the response.
        fn process_line(
            line: &str,
            content_blocks: &mut Vec<ContentBlock>,
            tool_counter: &mut u32,
            final_eval_counts: &mut (u32, u32),
            done_reason: &mut Option<String>,
            streaming_callback: &StreamingCallback,
            request_id: u64,
        ) -> Result<()> {
            if let Ok(chunk_response) = serde_json::from_str::<OllamaResponse>(line) {
                debug!("Received stream event '{line}'");
                if let Some(error) = &chunk_response.error {
                    warn!("Stream error: {line}");
                    return Err(utils::stream_error(error).into());
                }
                // Handle text content
                if !chunk_response.message.content.is_empty() {
                    // Add or extend text block
                    if let Some(ContentBlock::Text { text, .. }) = content_blocks.last_mut() {
                        text.push_str(&chunk_response.message.content);
                    } else {
                        content_blocks.push(ContentBlock::Text {
                            text: chunk_response.message.content.clone(),
                            phase: None,
                            start_time: Some(std::time::SystemTime::now()),
                            end_time: None,
                        });
                    }
                    streaming_callback(&StreamingChunk::Text(
                        chunk_response.message.content.clone(),
                    ))?;
                }
                // Handle thinking content
                if !chunk_response.message.thinking.is_empty() {
                    // Add or extend thinking block
                    if let Some(ContentBlock::Thinking { thinking, .. }) = content_blocks.last_mut()
                    {
                        thinking.push_str(&chunk_response.message.thinking);
                    } else {
                        content_blocks.push(ContentBlock::Thinking {
                            thinking: chunk_response.message.thinking.clone(),
                            signature: String::new(),
                            start_time: Some(std::time::SystemTime::now()),
                            end_time: None,
                        });
                    }
                    streaming_callback(&StreamingChunk::Thinking(
                        chunk_response.message.thinking.clone(),
                    ))?;
                }

                // Handle tool calls - only collect complete tool calls from the response
                if let Some(chunk_tool_calls) = chunk_response.message.tool_calls {
                    for tool_call in &chunk_tool_calls {
                        *tool_counter += 1;
                        let tool_id = format!("tool-{request_id}-{tool_counter}");

                        // Create tool block immediately
                        content_blocks.push(ContentBlock::ToolUse {
                            id: tool_id.clone(),
                            name: tool_call.function.name.clone(),
                            input: tool_call.function.arguments.clone(),
                            thought_signature: None,
                            start_time: Some(std::time::SystemTime::now()),
                            end_time: Some(std::time::SystemTime::now()), // Complete immediately for Ollama
                        });

                        // Stream the JSON input to the callback
                        if let Ok(arguments_str) =
                            serde_json::to_string(&tool_call.function.arguments)
                        {
                            streaming_callback(&StreamingChunk::InputJson {
                                content: arguments_str,
                                tool_name: Some(tool_call.function.name.clone()),
                                tool_id: Some(tool_id),
                            })?;
                        }
                    }
                }

                // Update eval counts from the final response
                if chunk_response.done {
                    *final_eval_counts =
                        (chunk_response.prompt_eval_count, chunk_response.eval_count);
                    done_reason.clone_from(&chunk_response.done_reason);

                    // Complete any active blocks
                    let now = std::time::SystemTime::now();
                    match content_blocks.last_mut() {
                        Some(ContentBlock::Text { end_time, .. })
                        | Some(ContentBlock::Thinking { end_time, .. }) => {
                            *end_time = Some(now);
                        }
                        _ => {}
                    }
                }
            } else {
                warn!("Failed to parse chunk line '{}'", line);
            }
            Ok(())
        }

        while let Some(line) = lines.next_line().await? {
            let processed = process_line(
                &line,
                &mut content_blocks,
                &mut tool_counter,
                &mut final_eval_counts,
                &mut done_reason,
                streaming_callback,
                request_id,
            );
            match processed {
                Ok(()) => {}
                Err(e) if crate::is_stop_streaming(&e) => {
                    debug!("Stopping the stream early ({e:#})");
                    // The counts come with the `done` line.
                    crate::streaming::drain_for_usage(
                        &mut lines,
                        |line| match serde_json::from_str::<OllamaResponse>(line) {
                            Ok(chunk) if chunk.done => {
                                final_eval_counts = (chunk.prompt_eval_count, chunk.eval_count);
                                true
                            }
                            _ => false,
                        },
                    )
                    .await;
                    stopped_by_callback = true;
                    break;
                }
                Err(e) => return Err(e),
            }
        }

        // Send StreamingComplete to indicate streaming has finished
        streaming_callback(&StreamingChunk::StreamingComplete)?;

        Ok(LLMResponse {
            content: content_blocks,
            usage: Usage {
                input_tokens: final_eval_counts.0,
                output_tokens: final_eval_counts.1,
                // Ollama doesn't support caching, so these fields are 0
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
            },
            rate_limit_info: None,
            stop_reason: if stopped_by_callback {
                Some(StopReason::StoppedByCallback)
            } else {
                stop_reason(done_reason.as_deref())
            },
        })
    }
}

#[async_trait]
impl LLMProvider for OllamaClient {
    async fn send_message(
        &mut self,
        request: LLMRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse> {
        let mut messages: Vec<OllamaMessage> = Vec::new();

        // Add system message
        messages.push(OllamaMessage {
            role: "system".to_string(),
            content: request.system_prompt,
            thinking: "".to_string(),
            images: None,
            tool_calls: None,
        });

        // Add conversation messages
        for message in &request.messages {
            messages.extend(Self::convert_message(message));
        }

        let mut ollama_request = OllamaRequest {
            model: self.model.clone(),
            messages,
            stream: false,
            tools: request.tools.map(|tools| {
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
            }),
        };

        let request_id = request.request_id;

        let request_start = std::time::SystemTime::now();
        let mut response = if let Some(callback) = streaming_callback {
            ollama_request.stream = true;
            self.try_send_request_streaming(&ollama_request, request_id, callback)
                .await?
        } else {
            self.try_send_request(&ollama_request, request_id).await?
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

    #[test]
    fn done_reasons_are_mapped() {
        assert_eq!(stop_reason(Some("stop")), Some(StopReason::Finished));
        assert_eq!(stop_reason(Some("length")), Some(StopReason::OutputLimit));
        assert_eq!(
            stop_reason(Some("unload")),
            Some(StopReason::Other("unload".into()))
        );
        assert_eq!(stop_reason(None), None);
    }

    #[test]
    fn tool_result_images_travel_on_the_tool_message() {
        let messages = OllamaClient::convert_user_message(&[
            ContentBlock::new_tool_result("call_0", "Clicked"),
            ContentBlock::new_tool_result_with_images(
                "call_1",
                "Screenshot taken",
                vec![crate::types::ToolResultImage {
                    media_type: "image/png".to_string(),
                    base64_data: "QUJD".to_string(),
                }],
            ),
        ]);

        assert_eq!(
            serde_json::to_value(&messages).unwrap(),
            serde_json::json!([
                {"role": "tool", "content": "Clicked", "thinking": "", "tool_calls": null},
                {
                    "role": "tool",
                    "content": "Screenshot taken",
                    "thinking": "",
                    "images": ["QUJD"],
                    "tool_calls": null,
                },
            ])
        );
    }
}
