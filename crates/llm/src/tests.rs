mod responses_wire;

use super::*;
use crate::types::ToolDefinition;
use crate::{AnthropicClient, LLMProvider, OpenAIClient};
use anyhow::Result;
use axum::extract::Path;
use axum::{Router, response::IntoResponse, routing::post};
use bytes::Bytes;
use chrono::Utc;
use futures::stream;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::net::TcpListener;

// Test scenario definition
#[derive(Clone)]
struct TestCase {
    name: String,
    request: LLMRequest,
    expected_text_chunks: Vec<String>,
    expected_tool_json: Option<String>,
    expected_response: LLMResponse,
}

impl TestCase {
    fn text_only() -> Self {
        Self {
            name: "Simple text response".to_string(),
            request: LLMRequest {
                messages: vec![Message::new_user("Hello")],
                system_prompt: "You are a helpful assistant.".to_string(),
                ..Default::default()
            },
            expected_text_chunks: vec!["Hi!".to_string(), " How can I help you today?".to_string()],
            expected_tool_json: None,
            expected_response: LLMResponse {
                content: vec![ContentBlock::Text {
                    text: "Hi! How can I help you today?".to_string(),
                    phase: None,
                    start_time: None,
                    end_time: None,
                }],
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 8,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                },
                rate_limit_info: None,
                stop_reason: None,
            },
        }
    }

    fn with_tool_for_provider(provider: &str) -> Self {
        let tool_id = match provider {
            "ollama" | "vertex" => "tool-1-1".to_string(),
            _ => "tool-get_weather-0".to_string(), // OpenAI/Anthropic use their own IDs
        };

        Self {
            name: "Function calling response".to_string(),
            request: LLMRequest {
                messages: vec![Message::new_user("What's the weather?")],
                system_prompt: "Use the weather tool.".to_string(),
                tools: Some(vec![ToolDefinition {
                    name: "get_weather".to_string(),
                    description: "Get current weather".to_string(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "location": {
                                "type": "string",
                                "description": "Location"
                            }
                        },
                        "required": ["location"]
                    }),
                    defer_loading: false,
                }]),
                ..Default::default()
            },
            expected_text_chunks: vec![],
            expected_tool_json: Some(r#"{"location":"current"}"#.to_string()),
            expected_response: LLMResponse {
                content: vec![ContentBlock::ToolUse {
                    id: tool_id,
                    name: "get_weather".to_string(),
                    input: json!({"location": "current"}),
                    thought_signature: None,
                    start_time: None,
                    end_time: None,
                }],
                usage: Usage {
                    input_tokens: 15,
                    output_tokens: 12,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                },
                rate_limit_info: None,
                stop_reason: None,
            },
        }
    }
}

// Define a structure for tool chunks
#[derive(Clone, Debug)]
struct ToolChunk {
    content: String,
    #[allow(dead_code)]
    tool_name: Option<String>,
    #[allow(dead_code)]
    tool_id: Option<String>,
}

// Chunk collector for streaming tests
#[derive(Clone)]
struct ChunkCollector {
    chunks: Arc<Mutex<Vec<String>>>,
    tool_chunks: Arc<Mutex<Vec<ToolChunk>>>,
}

impl ChunkCollector {
    fn new() -> Self {
        Self {
            chunks: Arc::new(Mutex::new(Vec::new())),
            tool_chunks: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn callback(&self) -> StreamingCallback {
        let chunks = self.chunks.clone();
        let tool_chunks = self.tool_chunks.clone();

        Box::new(move |chunk: &StreamingChunk| {
            match chunk {
                StreamingChunk::Text(text) => {
                    chunks.lock().unwrap().push(text.clone());
                }
                StreamingChunk::Thinking(text) => {
                    chunks
                        .lock()
                        .unwrap()
                        .push(format!("<thinking>{text}</thinking>"));
                }
                StreamingChunk::InputJson {
                    content,
                    tool_name,
                    tool_id,
                } => {
                    // Store tool chunks separately with metadata
                    tool_chunks.lock().unwrap().push(ToolChunk {
                        content: content.clone(),
                        tool_name: tool_name.clone(),
                        tool_id: tool_id.clone(),
                    });
                }
                _ => {}
            };
            Ok(())
        })
    }

    fn get_chunks(&self) -> Vec<String> {
        self.chunks.lock().unwrap().clone()
    }

    // Get all tool JSON chunks with their metadata
    fn get_tool_chunks(&self) -> Vec<ToolChunk> {
        self.tool_chunks.lock().unwrap().clone()
    }

    // Calculate a normalized JSON string from possibly fragmented chunks
    fn get_normalized_json(&self) -> Option<String> {
        let tool_chunks = self.get_tool_chunks();
        if tool_chunks.is_empty() {
            return None;
        }

        // Concatenate all JSON fragments
        let combined_json = tool_chunks
            .iter()
            .map(|chunk| chunk.content.clone())
            .collect::<Vec<_>>()
            .join("");

        // Try to parse and re-serialize to normalize
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&combined_json) {
            serde_json::to_string(&parsed).ok()
        } else {
            // If it's not valid JSON yet (partial), return the raw concatenated string
            Some(combined_json)
        }
    }
}

// Response generator trait for provider-specific implementations
trait MockResponseGenerator: Send + Sync {
    // Generates complete response for non-streaming case
    fn generate_response(&self, case: &TestCase) -> String;
    // Generates chunks for streaming case
    fn generate_chunks(&self, case: &TestCase) -> Vec<Vec<u8>>;
}

// OpenAI implementation
#[derive(Clone)]
struct OpenAIMockGenerator;

impl MockResponseGenerator for OpenAIMockGenerator {
    fn generate_response(&self, case: &TestCase) -> String {
        match case.request.tools {
            None => json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "Hi! How can I help you today?"
                    }
                }],
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 8,
                    "total_tokens": 18
                }
            }),
            Some(_) => json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "tool-get_weather-0",
                            "type": "function",
                            "function": {
                                "name": "get_weather",
                                "arguments": "{\"location\":\"current\"}"
                            }
                        }]
                    }
                }],
                "usage": {
                    "prompt_tokens": 15,
                    "completion_tokens": 12,
                    "total_tokens": 27
                }
            }),
        }
        .to_string()
    }

    fn generate_chunks(&self, case: &TestCase) -> Vec<Vec<u8>> {
        match case.request.tools {
            None => vec![
                // Initial content
                b"data: {\"choices\":[{\"delta\":{\"content\":\"Hi!\"},\"finish_reason\":null}]}\n\n".to_vec(),
                // More content
                b"data: {\"choices\":[{\"delta\":{\"content\":\" How can I help you today?\"},\"finish_reason\":null}]}\n\n".to_vec(),
                // Final message with usage
                b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":8,\"total_tokens\":18}}\n\n".to_vec(),
                b"data: [DONE]\n\n".to_vec(),
            ],
            Some(_) => vec![
                // Initial delta with function declaration
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"index\":0,\"id\":\"tool-get_weather-0\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"\"}}]}}]}\n\n".to_vec(),
                // Arguments streaming in chunks
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"\"}}]}}]}\n\n".to_vec(),
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"location\\\"\"}}]}}]}\n\n".to_vec(),
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"\"}}]}}]}\n\n".to_vec(),
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"current\"}}]}}]}\n\n".to_vec(),
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"}\"}}]}}]}\n\n".to_vec(),
                // Empty delta with finish reason
                b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_vec(),
                b"data: [DONE]\n\n".to_vec(),
            ],
        }
    }
}

// Anthropic implementation
#[derive(Clone)]
struct AnthropicMockGenerator;

impl MockResponseGenerator for AnthropicMockGenerator {
    fn generate_response(&self, case: &TestCase) -> String {
        match case.request.tools {
            None => json!({
                "content": [{
                    "type": "text",
                    "text": "Hi! How can I help you today?"
                }],
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 8
                }
            }),
            Some(_) => json!({
                "content": [{
                    "type": "tool_use",
                    "id": "tool-get_weather-0",
                    "name": "get_weather",
                    "input": {"location": "current"}
                }],
                "usage": {
                    "input_tokens": 15,
                    "output_tokens": 12
                }
            }),
        }
        .to_string()
    }

    fn generate_chunks(&self, case: &TestCase) -> Vec<Vec<u8>> {
        match case.request.tools {
            None => vec![
                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-3\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":8}}}\n\n".to_vec(),
                b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n".to_vec(),
                b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi!\"}}\n\n".to_vec(),
                b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\" How can I help you today?\"}}\n\n".to_vec(),
                b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_vec(),
                b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":8}}\n\n".to_vec(),
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_vec(),
            ],
            Some(_) => vec![
                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-3\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":15,\"output_tokens\":2}}}\n\n".to_vec(),
                b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tool-get_weather-0\",\"name\":\"get_weather\"}}\n\n".to_vec(),
                b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"location\\\":\"}}\n\n".to_vec(),
                b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"current\\\"}\"}}\n\n".to_vec(),
                b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_vec(),
                b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":12}}\n\n".to_vec(),
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_vec(),
            ],
        }
    }
}

// Vertex implementation
#[derive(Clone)]
struct VertexMockGenerator;

impl MockResponseGenerator for VertexMockGenerator {
    fn generate_response(&self, case: &TestCase) -> String {
        match case.request.tools {
            None => json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "text": "Hi! How can I help you today?"
                        }],
                        "role": "model"
                    }
                }],
                "usageMetadata": {
                    "promptTokenCount": 10,
                    "candidatesTokenCount": 8,
                    "totalTokenCount": 18
                }
            }),
            Some(_) => json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "functionCall": {
                                "name": "get_weather",
                                "args": {"location": "current"}
                            }
                        }],
                        "role": "model"
                    }
                }],
                "usageMetadata": {
                    "promptTokenCount": 15,
                    "candidatesTokenCount": 12,
                    "totalTokenCount": 27
                }
            }),
        }
        .to_string()
    }

    fn generate_chunks(&self, case: &TestCase) -> Vec<Vec<u8>> {
        match case.request.tools {
            None => vec![
                format!(
                    "data: {}\n\n",
                    json!({
                        "candidates": [{
                            "content": {
                                "parts": [{"text": "Hi!"}],
                                "role": "model"
                            }
                        }]
                    })
                )
                .into_bytes(),
                format!(
                    "data: {}\n\n",
                    json!({
                        "candidates": [{
                            "content": {
                                "parts": [{"text": " How can I help you today?"}],
                                "role": "model"
                            }
                        }],
                        "usageMetadata": {
                            "promptTokenCount": 10,
                            "candidatesTokenCount": 8,
                            "totalTokenCount": 18
                        }
                    })
                )
                .into_bytes(),
            ],
            Some(_) => vec![
                format!(
                    "data: {}\n\n",
                    json!({
                        "candidates": [{
                            "content": {
                                "parts": [{
                                    "functionCall": {
                                        "name": "get_weather",
                                        "args": {"location": "current"}
                                    }
                                }],
                                "role": "model"
                            }
                        }],
                        "usageMetadata": {
                            "promptTokenCount": 15,
                            "candidatesTokenCount": 12,
                            "totalTokenCount": 27
                        }
                    })
                )
                .into_bytes(),
            ],
        }
    }
}

// Ollama implementation
#[derive(Clone)]
struct OllamaMockGenerator;

impl MockResponseGenerator for OllamaMockGenerator {
    fn generate_response(&self, case: &TestCase) -> String {
        match case.request.tools {
            None => json!({
                "message": {
                    "content": "Hi! How can I help you today?"
                },
                "done": true,
                "prompt_eval_count": 10,
                "eval_count": 8
            }),
            Some(_) => json!({
                "message": {
                    "content": "",
                    "tool_calls": [{
                        "function": {
                            "name": "get_weather",
                            "arguments": { "location": "current" }
                        }
                    }]
                },
                "done": true,
                "prompt_eval_count": 15,
                "eval_count": 12
            }),
        }
        .to_string()
    }

    fn generate_chunks(&self, case: &TestCase) -> Vec<Vec<u8>> {
        match case.request.tools {
            None => vec![
                format!(
                    "{}\n",
                    json!({
                        "message": {
                            "content": "Hi!"
                        },
                        "done": false,
                        "prompt_eval_count": 10,
                        "eval_count": 4
                    })
                )
                .into_bytes(),
                format!(
                    "{}\n",
                    json!({
                        "message": {
                            "content": " How can I help you today?"
                        },
                        "done": true,
                        "prompt_eval_count": 10,
                        "eval_count": 8
                    })
                )
                .into_bytes(),
            ],
            Some(_) => vec![
                format!(
                    "{}\n",
                    json!({
                        "message": {
                            "content": "",
                            "tool_calls": [{
                                "function": {
                                    "name": "get_weather",
                                    "arguments": { "location": "current" }
                                }
                            }]
                        },
                        "done": true,
                        "prompt_eval_count": 15,
                        "eval_count": 12
                    })
                )
                .into_bytes(),
            ],
        }
    }
}

// Helper to create a mock server
async fn create_mock_server(
    test_case: TestCase,
    generator: impl MockResponseGenerator + Clone + 'static,
) -> String {
    let app = Router::new().route(
        "/*path",
        post(
            move |Path(path): Path<String>, req: axum::extract::Json<serde_json::Value>| {
                let generator = generator.clone();
                let test_case = test_case.clone();
                async move {
                    // Like the real APIs, reject a tool choice without tools.
                    let has_tools = req
                        .get("tools")
                        .and_then(|tools| tools.as_array())
                        .is_some_and(|tools| !tools.is_empty());
                    if req.get("tool_choice").is_some() && !has_tools {
                        return (
                            axum::http::StatusCode::BAD_REQUEST,
                            "tool_choice is only allowed when tools are specified",
                        )
                            .into_response();
                    }

                    let is_streaming = path.contains("stream")
                        || req.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);

                    if is_streaming {
                        let chunks = generator.generate_chunks(&test_case);
                        let stream = stream::iter(
                            chunks
                                .into_iter()
                                .map(|chunk| Ok::<_, std::io::Error>(Bytes::from(chunk))),
                        );

                        axum::response::Response::builder()
                            .status(axum::http::StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(axum::body::Body::from_stream(stream))
                            .unwrap()
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(
                                serde_json::from_str::<serde_json::Value>(
                                    &generator.generate_response(&test_case),
                                )
                                .unwrap(),
                            ),
                        )
                            .into_response()
                    }
                }
            },
        ),
    );

    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let listener = TcpListener::bind(addr).await.unwrap();
    let server_addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    format!("http://{server_addr}")
}

// Helper to create a rate-limited mock server
async fn create_rate_limited_mock_server(
    attempts_until_success: usize,
    error_response: serde_json::Value,
    rate_limit_headers: std::collections::HashMap<String, String>,
) -> String {
    let attempts = Arc::new(Mutex::new(0));

    let app = Router::new().route(
        "/*path",
        post(move |_req: axum::extract::Json<serde_json::Value>| {
            let attempts = attempts.clone();
            let error_response = error_response.clone();
            let rate_limit_headers = rate_limit_headers.clone();
            async move {
                let mut current_attempts = attempts.lock().unwrap();
                *current_attempts += 1;

                if *current_attempts > attempts_until_success {
                    // After specified attempts, return success
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({
                            "content": [{
                                "type": "text",
                                "text": "Success after retry!"
                            }],
                            "usage": {
                                "input_tokens": 10,
                                "output_tokens": 8
                            }
                        })),
                    )
                        .into_response()
                } else {
                    // Return rate limit error with headers
                    let mut response = axum::response::Response::builder()
                        .status(axum::http::StatusCode::TOO_MANY_REQUESTS);

                    // Add rate limit headers
                    for (key, value) in rate_limit_headers.iter() {
                        response = response.header(key, value);
                    }

                    response
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            serde_json::to_string(&error_response).unwrap(),
                        ))
                        .unwrap()
                }
            }
        }),
    );

    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let listener = TcpListener::bind(addr).await.unwrap();
    let server_addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    format!("http://{server_addr}")
}

// Run all test cases for a given provider configuration
async fn run_provider_tests<T: MockResponseGenerator + Clone + 'static>(
    provider_name: &str,
    create_client: impl Fn(&str) -> Box<dyn LLMProvider>,
    generator: T,
) -> Result<()> {
    let provider_key = provider_name.to_lowercase();
    let test_cases = vec![
        TestCase::text_only(),
        TestCase::with_tool_for_provider(&provider_key),
    ];

    for case in test_cases {
        println!("Running {} test case: {}", provider_name, case.name);

        let base_url = create_mock_server(case.clone(), generator.clone()).await;
        let mut client = create_client(&base_url);

        // Test non-streaming
        let response = client.send_message(case.request.clone(), None).await?;

        assert!(
            response.content_eq_ignore_timestamps(&case.expected_response.content),
            "Non-streaming content mismatch\n  left: {:?}\n right: {:?}",
            response.content,
            case.expected_response.content
        );
        assert_eq!(
            response.usage, case.expected_response.usage,
            "Non-streaming usage mismatch"
        );

        // Test streaming
        let collector = ChunkCollector::new();
        let callback = collector.callback();

        let response = client
            .send_message(case.request.clone(), Some(&callback))
            .await?;

        assert!(
            response.content_eq_ignore_timestamps(&case.expected_response.content),
            "Streaming content mismatch\n  left: {:?}\n right: {:?}",
            response.content,
            case.expected_response.content
        );
        assert_eq!(
            collector.get_chunks(),
            case.expected_text_chunks,
            "Streaming text chunks mismatch for provider: {provider_name}"
        );

        // If we expect tool JSON, validate it
        if let Some(expected_json) = &case.expected_tool_json {
            let normalized_json = collector.get_normalized_json();

            assert!(
                normalized_json.is_some(),
                "Expected tool JSON for provider {provider_name}, but none was received"
            );

            if let Some(actual_json) = normalized_json {
                // Parse both as JSON to compare structure, not exact format
                let expected = serde_json::from_str::<serde_json::Value>(expected_json)?;
                let actual =
                    serde_json::from_str::<serde_json::Value>(&actual_json).map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to parse JSON from provider {provider_name}: {e} - JSON was: {actual_json}",
                        )
                    })?;

                assert_eq!(
                    expected, actual,
                    "Tool JSON structure mismatch for provider: {provider_name}"
                );
            }
        } else {
            // If we don't expect tool JSON, make sure we didn't get any
            let tool_chunks = collector.get_tool_chunks();
            assert!(
                tool_chunks.is_empty(),
                "Provider {provider_name} sent unexpected tool chunks: {tool_chunks:?}"
            );
        }
    }

    Ok(())
}

#[tokio::test]
async fn test_openai_provider() -> Result<()> {
    run_provider_tests(
        "OpenAI",
        |url| {
            Box::new(OpenAIClient::new(
                "test-key".to_string(),
                "gpt-4".to_string(),
                url.to_string(),
            ))
        },
        OpenAIMockGenerator,
    )
    .await
}

#[tokio::test]
async fn test_anthropic_provider() -> Result<()> {
    run_provider_tests(
        "Anthropic",
        |url| {
            Box::new(AnthropicClient::new(
                "test-key".to_string(),
                "claude-3".to_string(),
                url.to_string(),
            ))
        },
        AnthropicMockGenerator,
    )
    .await
}

#[tokio::test]
async fn test_vertex_provider() -> Result<()> {
    run_provider_tests(
        "Vertex",
        |url| {
            Box::new(VertexClient::new(
                "test-key".to_string(),
                "gemini-pro".to_string(),
                url.to_string(),
            ))
        },
        VertexMockGenerator,
    )
    .await
}

#[tokio::test]
async fn test_ollama_provider() -> Result<()> {
    run_provider_tests(
        "Ollama",
        |url| Box::new(OllamaClient::new("llama2".to_string(), url.to_string())),
        OllamaMockGenerator,
    )
    .await
}

#[tokio::test]
async fn test_anthropic_rate_limit_retry() -> Result<()> {
    // Configure rate limit error response
    let error_response = json!({
        "type": "error",
        "error": {
            "type": "rate_limit_error",
            "message": "Rate limit exceeded. Please retry after 5 seconds."
        }
    });

    // Configure rate limit headers
    let mut headers = std::collections::HashMap::new();
    headers.insert(
        "anthropic-ratelimit-requests-reset".to_string(),
        (Utc::now() + chrono::Duration::seconds(1)).to_rfc3339(),
    );
    headers.insert("retry-after".to_string(), "1".to_string());

    // Create a mock server that will fail with rate limit errors 3 times before succeeding
    let base_url = create_rate_limited_mock_server(2, error_response, headers).await;

    // Create client with fast retry timings for test
    let mut client = AnthropicClient::new("test-key".to_string(), "claude-3".to_string(), base_url);

    // Send a test message that should trigger retries
    let request = LLMRequest {
        messages: vec![Message::new_user("Hello")],
        system_prompt: "You are a helpful assistant.".to_string(),
        ..Default::default()
    };

    // The request should eventually succeed after retries
    let response = client.send_message(request, None).await?;

    // Verify we got the success response
    assert!(
        response.content_eq_ignore_timestamps(&[ContentBlock::new_text("Success after retry!")]),
        "Retry response content mismatch\n  left: {:?}\n right: {:?}",
        response.content,
        vec![ContentBlock::new_text("Success after retry!")]
    );

    Ok(())
}

#[tokio::test]
async fn test_image_content_blocks() -> Result<()> {
    // Test creating image content blocks
    let raw_image_data = b"fake-png-data";
    let image_block = ContentBlock::new_image("image/png", raw_image_data);

    match image_block {
        ContentBlock::Image {
            media_type, data, ..
        } => {
            assert_eq!(media_type, "image/png");
            // Verify base64 encoding
            use base64::Engine as _;
            let decoded = base64::engine::general_purpose::STANDARD.decode(&data)?;
            assert_eq!(decoded, raw_image_data);
        }
        _ => panic!("Expected Image content block"),
    }

    // Test creating image block from base64
    let base64_data = "aGVsbG8gd29ybGQ="; // "hello world" in base64
    let image_block = ContentBlock::new_image_base64("image/jpeg", base64_data);

    match image_block {
        ContentBlock::Image {
            media_type, data, ..
        } => {
            assert_eq!(media_type, "image/jpeg");
            assert_eq!(data, base64_data);
        }
        _ => panic!("Expected Image content block"),
    }

    Ok(())
}

#[tokio::test]
async fn test_openai_message_conversion() -> Result<()> {
    // Test simple text message
    let text_message = Message::new_user("Hello world");

    let openai_messages = OpenAIClient::convert_message(&text_message);
    assert_eq!(openai_messages.len(), 1);
    assert_eq!(openai_messages[0].role, "user");
    assert_eq!(
        openai_messages[0].content,
        Some(serde_json::json!("Hello world"))
    );

    // Test message with mixed text and image content
    let image_data = "aGVsbG8gd29ybGQ="; // "hello world" in base64
    let mixed_message = Message::new_user_content(vec![
        ContentBlock::new_text("What do you see in this image?"),
        ContentBlock::new_image_base64("image/png", image_data),
    ]);

    let openai_messages = OpenAIClient::convert_message(&mixed_message);
    assert_eq!(openai_messages.len(), 1);
    assert_eq!(openai_messages[0].role, "user");

    // Should use structured content format for mixed content
    if let Some(content) = &openai_messages[0].content {
        if let Some(content_array) = content.as_array() {
            assert_eq!(content_array.len(), 2);

            // Check text part
            let text_part = &content_array[0];
            assert_eq!(text_part["type"], "text");
            assert_eq!(text_part["text"], "What do you see in this image?");

            // Check image part
            let image_part = &content_array[1];
            assert_eq!(image_part["type"], "image_url");
            let expected_url = format!("data:image/png;base64,{image_data}");
            assert_eq!(image_part["image_url"]["url"], expected_url);
        } else {
            panic!("Expected array content for mixed message");
        }
    } else {
        panic!("Expected content in OpenAI message");
    }

    // Test assistant message with tool calls
    let assistant_message = Message::new_assistant_content(vec![
        ContentBlock::new_text("I'll help you with that."),
        ContentBlock::new_tool_use(
            "tool_123",
            "get_weather",
            serde_json::json!({"location": "Berlin"}),
        ),
    ]);

    let openai_messages = OpenAIClient::convert_message(&assistant_message);
    assert_eq!(openai_messages.len(), 1);
    assert_eq!(openai_messages[0].role, "assistant");
    assert_eq!(
        openai_messages[0].content,
        Some(serde_json::json!("I'll help you with that."))
    );

    let tool_calls = openai_messages[0].tool_calls.as_ref().unwrap();
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].id, "tool_123");
    assert_eq!(tool_calls[0].function.name, "get_weather");

    // Test user message with tool results
    let user_with_tool_result = Message::new_user_content(vec![
        ContentBlock::new_text("Here's some context."),
        ContentBlock::new_tool_result("tool_123", "Weather is sunny, 25°C"),
        ContentBlock::new_text("What should I wear?"),
    ]);

    let openai_messages = OpenAIClient::convert_message(&user_with_tool_result);
    assert_eq!(openai_messages.len(), 3); // user + tool + user

    // First message: user content before tool result
    assert_eq!(openai_messages[0].role, "user");
    assert_eq!(
        openai_messages[0].content,
        Some(serde_json::json!("Here's some context."))
    );

    // Second message: tool result
    assert_eq!(openai_messages[1].role, "tool");
    assert_eq!(
        openai_messages[1].content,
        Some(serde_json::json!("Weather is sunny, 25°C"))
    );
    assert_eq!(
        openai_messages[1].tool_call_id,
        Some("tool_123".to_string())
    );

    // Third message: user content after tool result
    assert_eq!(openai_messages[2].role, "user");
    assert_eq!(
        openai_messages[2].content,
        Some(serde_json::json!("What should I wear?"))
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Tool search (deferred tools) with the Anthropic client
// ---------------------------------------------------------------------------

/// A mock Anthropic endpoint that records every request body. Requests that
/// use tool search get `rejection` (a 400 body) when given; everything else
/// is answered with the SSE `events`.
async fn create_recording_anthropic_server(
    events: Vec<serde_json::Value>,
    rejection: Option<serde_json::Value>,
) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let app = Router::new().route(
        "/*path",
        post(move |req: axum::extract::Json<serde_json::Value>| {
            let events = events.clone();
            let rejection = rejection.clone();
            let recorded = recorded.clone();
            async move {
                let body = req.0;
                let uses_tool_search = body.to_string().contains("defer_loading");
                recorded.lock().unwrap().push(body);
                if let (true, Some(rejection)) = (uses_tool_search, rejection) {
                    return (axum::http::StatusCode::BAD_REQUEST, axum::Json(rejection))
                        .into_response();
                }
                let sse: String = events
                    .iter()
                    .map(|event| {
                        format!(
                            "event: {}\ndata: {event}\n\n",
                            event["type"].as_str().unwrap()
                        )
                    })
                    .collect();
                axum::response::Response::builder()
                    .status(axum::http::StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let server_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{server_addr}"), requests)
}

fn tool_definition(name: &str, defer_loading: bool, description: String) -> ToolDefinition {
    ToolDefinition {
        name: name.to_string(),
        description,
        parameters: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
        defer_loading,
    }
}

/// One small eager tool and MCP tools large enough to be deferred.
fn tools_worth_deferring() -> Vec<ToolDefinition> {
    let mut tools = vec![tool_definition(
        "read_files",
        false,
        "Read files".to_string(),
    )];
    for name in [
        "mcp__jira__search",
        "mcp__jira__get_issue",
        "mcp__slack__send",
    ] {
        tools.push(tool_definition(name, true, format!("{name} ").repeat(1000)));
    }
    tools
}

fn message_start() -> serde_json::Value {
    json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant",
        "model": "claude-opus-4-5", "usage": {"input_tokens": 10, "output_tokens": 1}}})
}

fn message_end() -> Vec<serde_json::Value> {
    vec![
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ]
}

fn text_reply(text: &str) -> Vec<serde_json::Value> {
    let mut events = vec![
        message_start(),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
    ];
    events.extend(message_end());
    events
}

fn ignore_chunks() -> StreamingCallback {
    Box::new(|_: &StreamingChunk| Ok(()))
}

fn search_result_content() -> serde_json::Value {
    json!({
        "type": "tool_search_tool_search_result",
        "tool_references": [{"type": "tool_reference", "tool_name": "mcp__jira__search"}]
    })
}

#[tokio::test]
async fn test_anthropic_tool_search_round_trip() -> Result<()> {
    let mut events = vec![
        message_start(),
        json!({"type": "content_block_start", "index": 0, "content_block":
            {"type": "server_tool_use", "id": "srvtoolu_1", "name": "tool_search_tool_regex", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta":
            {"type": "input_json_delta", "partial_json": "{\"pattern\": \"jira\"}"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block":
            {"type": "tool_search_tool_result", "tool_use_id": "srvtoolu_1", "content": search_result_content()}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "content_block_start", "index": 2, "content_block":
            {"type": "tool_use", "id": "toolu_1", "name": "mcp__jira__search", "input": {}}}),
        json!({"type": "content_block_delta", "index": 2, "delta":
            {"type": "input_json_delta", "partial_json": "{\"query\": \"bug\"}"}}),
        json!({"type": "content_block_stop", "index": 2}),
    ];
    events.extend(message_end());
    let (base_url, requests) = create_recording_anthropic_server(events, None).await;
    let mut client = AnthropicClient::new(
        "test-key".to_string(),
        "claude-opus-4-5".to_string(),
        base_url,
    );

    let chunks = Arc::new(Mutex::new(Vec::new()));
    let collected = chunks.clone();
    let callback: StreamingCallback = Box::new(move |chunk: &StreamingChunk| {
        collected.lock().unwrap().push(chunk.clone());
        Ok(())
    });
    let request = LLMRequest {
        messages: vec![Message::new_user("Find the bug ticket")],
        system_prompt: "You are helpful.".to_string(),
        tools: Some(tools_worth_deferring()),
        ..Default::default()
    };
    let response = client.send_message(request, Some(&callback)).await?;

    // The request defers the MCP tools and offers the API's search tool.
    let body = requests.lock().unwrap()[0].clone();
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 5);
    assert!(tools[0].get("defer_loading").is_none());
    assert_eq!(tools[0]["cache_control"]["type"], "ephemeral");
    for tool in &tools[1..4] {
        assert_eq!(tool["defer_loading"], true, "{tool}");
        assert!(tool.get("cache_control").is_none(), "{tool}");
    }
    assert_eq!(tools[4]["type"], crate::tool_search::SEARCH_TOOL_TYPE);
    // The deferred tools are named after the system prompt, which hands its
    // cache breakpoint to that note.
    let system = body["system"].as_array().unwrap();
    assert_eq!(system.len(), 2);
    assert!(system[0].get("cache_control").is_none());
    let note = system[1]["text"].as_str().unwrap();
    assert!(note.contains("- mcp__jira__search\n") && !note.contains("read_files"));
    assert_eq!(system[1]["cache_control"]["type"], "ephemeral");

    // The search is kept as provider blocks, the discovered tool's call as a
    // regular tool use.
    assert_eq!(response.content.len(), 3);
    assert!(matches!(
        &response.content[0],
        ContentBlock::ServerToolUse { id, name, input, .. }
            if id == "srvtoolu_1" && name == "tool_search_tool_regex" && input == &json!({"pattern": "jira"})
    ));
    assert!(matches!(
        &response.content[1],
        ContentBlock::ServerToolResult { tool_use_id, result_type, content, .. }
            if tool_use_id == "srvtoolu_1" && result_type == "tool_search_tool_result"
                && content == &search_result_content()
    ));
    assert!(matches!(
        &response.content[2],
        ContentBlock::ToolUse { name, input, .. }
            if name == "mcp__jira__search" && input == &json!({"query": "bug"})
    ));

    // Only the discovered tool's call reaches the UI as tool input.
    let tool_chunks: Vec<_> = chunks
        .lock()
        .unwrap()
        .iter()
        .filter_map(|chunk| match chunk {
            StreamingChunk::InputJson { tool_name, .. } => Some(tool_name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_chunks, [Some("mcp__jira__search".to_string())]);

    // The next request replays the search blocks exactly as received.
    let assistant = Message {
        role: MessageRole::Assistant,
        content: MessageContent::Structured(response.content.clone()),
        ..Message::new_user("")
    };
    let request = LLMRequest {
        messages: vec![
            Message::new_user("Find the bug ticket"),
            assistant,
            Message {
                role: MessageRole::User,
                content: MessageContent::Structured(vec![ContentBlock::new_tool_result(
                    "toolu_1", "PROJ-1",
                )]),
                ..Message::new_user("")
            },
        ],
        system_prompt: "You are helpful.".to_string(),
        tools: Some(tools_worth_deferring()),
        ..Default::default()
    };
    client.send_message(request, Some(&callback)).await?;
    let body = requests.lock().unwrap()[1].clone();
    let replayed = body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(
        replayed[0],
        json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "tool_search_tool_regex",
            "input": {"pattern": "jira"}})
    );
    assert_eq!(
        replayed[1],
        json!({"type": "tool_search_tool_result", "tool_use_id": "srvtoolu_1",
            "content": search_result_content()})
    );
    assert_eq!(replayed[2]["type"], "tool_use");
    Ok(())
}

#[tokio::test]
async fn test_anthropic_tool_search_rejected_falls_back_to_all_tools() -> Result<()> {
    let rejection = json!({"type": "error", "error": {"type": "invalid_request_error",
        "message": "tools.1.defer_loading: Extra inputs are not permitted"}});
    let (base_url, requests) =
        create_recording_anthropic_server(text_reply("Hi"), Some(rejection)).await;
    let mut client = AnthropicClient::new(
        "test-key".to_string(),
        "claude-opus-4-5".to_string(),
        base_url,
    );
    let request = || LLMRequest {
        messages: vec![Message::new_user("Hello")],
        system_prompt: "You are helpful.".to_string(),
        tools: Some(tools_worth_deferring()),
        ..Default::default()
    };

    let response = client
        .send_message(request(), Some(&ignore_chunks()))
        .await?;
    assert!(response.content_eq_ignore_timestamps(&[ContentBlock::new_text("Hi")]));

    client
        .send_message(request(), Some(&ignore_chunks()))
        .await?;
    let requests = requests.lock().unwrap();
    // Rejected once, resent without tool search, and not tried again.
    assert_eq!(requests.len(), 3);
    assert!(requests[0].to_string().contains("defer_loading"));
    for body in &requests[1..] {
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4);
        assert!(!body.to_string().contains("defer_loading"));
        assert_eq!(tools[3]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["system"].as_array().unwrap().len(), 1);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    }
    Ok(())
}

#[tokio::test]
async fn test_anthropic_without_tool_search_support_sends_all_tools() -> Result<()> {
    let (base_url, requests) = create_recording_anthropic_server(text_reply("Hi"), None).await;
    let mut client = AnthropicClient::new("test-key".to_string(), "claude-3".to_string(), base_url);
    client
        .send_message(
            LLMRequest {
                messages: vec![Message::new_user("Hello")],
                tools: Some(tools_worth_deferring()),
                ..Default::default()
            },
            Some(&ignore_chunks()),
        )
        .await?;
    let body = requests.lock().unwrap()[0].clone();
    assert!(!body.to_string().contains("defer_loading"));
    assert_eq!(body["tools"].as_array().unwrap().len(), 4);
    Ok(())
}

/// A conversation that used tool search, replayed without it (the deferred
/// tools shrank below the threshold, or the model cannot search): the API
/// refuses search blocks without its search tool, so they are left out.
#[tokio::test]
async fn test_anthropic_without_tool_search_drops_search_blocks_from_history() -> Result<()> {
    let (base_url, requests) = create_recording_anthropic_server(text_reply("Done"), None).await;
    let mut client = AnthropicClient::new(
        "test-key".to_string(),
        "claude-opus-4-5".to_string(),
        base_url,
    );
    let assistant = Message {
        role: MessageRole::Assistant,
        content: MessageContent::Structured(vec![
            ContentBlock::ServerToolUse {
                id: "srvtoolu_1".to_string(),
                name: "tool_search_tool_regex".to_string(),
                input: json!({"pattern": "jira"}),
                start_time: None,
                end_time: None,
            },
            ContentBlock::ServerToolResult {
                tool_use_id: "srvtoolu_1".to_string(),
                result_type: "tool_search_tool_result".to_string(),
                content: search_result_content(),
                start_time: None,
                end_time: None,
            },
            ContentBlock::new_tool_use("toolu_1", "mcp__jira__search", json!({"query": "bug"})),
        ]),
        ..Message::new_user("")
    };
    let request = LLMRequest {
        messages: vec![
            Message::new_user("Find the bug ticket"),
            assistant,
            Message {
                role: MessageRole::User,
                content: MessageContent::Structured(vec![ContentBlock::new_tool_result(
                    "toolu_1", "PROJ-1",
                )]),
                ..Message::new_user("")
            },
        ],
        system_prompt: "You are helpful.".to_string(),
        // Small enough to be sent eagerly: no tool search in this request.
        tools: Some(vec![tool_definition(
            "mcp__jira__search",
            true,
            "Search Jira".to_string(),
        )]),
        ..Default::default()
    };
    client.send_message(request, Some(&ignore_chunks())).await?;
    let body = requests.lock().unwrap()[0].clone();
    assert!(!body.to_string().contains("defer_loading"));
    let replayed = body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(replayed.len(), 1, "{replayed:?}");
    assert_eq!(replayed[0]["type"], "tool_use");
    assert_eq!(replayed[0]["name"], "mcp__jira__search");
    Ok(())
}

/// Clients are created anew for every agent run: an endpoint that refused
/// tool search is not asked again by the next client.
#[tokio::test]
async fn test_anthropic_tool_search_rejection_outlives_the_client() -> Result<()> {
    let rejection = json!({"type": "error", "error": {"type": "invalid_request_error",
        "message": "tools.1.defer_loading: Extra inputs are not permitted"}});
    let (base_url, requests) =
        create_recording_anthropic_server(text_reply("Hi"), Some(rejection)).await;
    let request = || LLMRequest {
        messages: vec![Message::new_user("Hello")],
        system_prompt: "You are helpful.".to_string(),
        tools: Some(tools_worth_deferring()),
        ..Default::default()
    };
    let new_client = || {
        AnthropicClient::new(
            "test-key".to_string(),
            "claude-opus-4-5".to_string(),
            base_url.clone(),
        )
    };

    let mut first = new_client();
    assert!(first.supports_tool_search());
    first
        .send_message(request(), Some(&ignore_chunks()))
        .await?;

    let mut second = new_client();
    assert!(!second.supports_tool_search());
    second
        .send_message(request(), Some(&ignore_chunks()))
        .await?;
    let requests = requests.lock().unwrap();
    // Rejected and resent by the first client; the second never tries.
    assert_eq!(requests.len(), 3);
    assert!(!requests[2].to_string().contains("defer_loading"));
    Ok(())
}

/// Azure OpenAI rejects a prompt its content filter blocks with status 400.
/// The user sees the provider's explanation as a refusal, and the request is
/// sent only once.
#[tokio::test]
async fn test_openai_content_filter_rejection_is_a_refusal_without_retry() -> Result<()> {
    let attempts = Arc::new(Mutex::new(0));
    let counter = attempts.clone();
    let app = Router::new().route(
        "/*path",
        post(move || {
            let counter = counter.clone();
            async move {
                *counter.lock().unwrap() += 1;
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error": {
                        "message": "The prompt was filtered.",
                        "code": "content_filter", "status": 400,
                        "innererror": {
                            "code": "ResponsibleAIPolicyViolation",
                            "content_filter_result": {"jailbreak": {"filtered": true}}
                        }
                    }})),
                )
            }
        }),
    );
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut client = OpenAIClient::new("test-key".to_string(), "gpt-test".to_string(), base_url);
    let error = client
        .send_message(
            LLMRequest {
                messages: vec![Message::new_user("Hello")],
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("a filtered prompt fails");

    assert!(error.is::<ProviderRefusal>(), "{error:#}");
    assert_eq!(
        error.to_string(),
        "The provider refused this request (jailbreak content policy): The prompt was filtered."
    );
    assert_eq!(*attempts.lock().unwrap(), 1);
    Ok(())
}

// ---------------------------------------------------------------------------
// A transient failure after streamed output is left to the agent loop
// ---------------------------------------------------------------------------

/// An SSE endpoint that answers the n-th request with `replies[n]` and
/// records every request body.
async fn create_scripted_sse_server(
    replies: Vec<Vec<serde_json::Value>>,
) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    create_scripted_server(replies, |event| match event["type"].as_str() {
        Some(event_type) => format!("event: {event_type}\ndata: {event}\n\n"),
        None => format!("data: {event}\n\n"),
    })
    .await
}

/// An endpoint that answers the n-th request with `replies[n]`, each event
/// framed by `frame`, and records every request body.
async fn create_scripted_server(
    replies: Vec<Vec<serde_json::Value>>,
    frame: fn(&serde_json::Value) -> String,
) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let replies = Arc::new(replies);
    let app = Router::new().route(
        "/*path",
        post(move |req: axum::extract::Json<serde_json::Value>| {
            let recorded = recorded.clone();
            let replies = replies.clone();
            async move {
                let index = {
                    let mut recorded = recorded.lock().unwrap();
                    recorded.push(req.0);
                    recorded.len() - 1
                };
                let sse: String = replies
                    .get(index)
                    .into_iter()
                    .flatten()
                    .map(frame)
                    .collect();
                axum::response::Response::builder()
                    .status(axum::http::StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let server_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{server_addr}"), requests)
}

fn quick_retries() -> crate::RetryPolicy {
    crate::RetryPolicy {
        max_retries: 2,
        max_delay_secs: 0,
    }
}

fn hello_request() -> LLMRequest {
    LLMRequest {
        messages: vec![Message::new_user("Hi")],
        ..LLMRequest::default()
    }
}

fn responses_answer(text: &str) -> Vec<serde_json::Value> {
    vec![
        json!({"type": "response.created", "response": {"id": "resp_2"}}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": text}),
        json!({"type": "response.output_item.done",
            "item": {"type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "output_text", "text": text}]}}),
        json!({"type": "response.completed",
            "response": {"id": "resp_2", "status": "completed", "output": []}}),
    ]
}

#[tokio::test]
async fn test_responses_failure_after_output_is_handed_over() -> Result<()> {
    for failure in [
        json!({"type": "error",
            "error": {"type": "server_error", "code": "server_error", "message": "boom"}}),
        json!({"type": "response.failed", "response": {"id": "resp_1", "status": "failed",
            "output": [], "error": {"code": "rate_limit_exceeded", "message": "Slow down."}}}),
    ] {
        let (url, requests) = create_scripted_sse_server(vec![
            vec![
                json!({"type": "response.created", "response": {"id": "resp_1"}}),
                json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Hel"}),
                failure.clone(),
            ],
            responses_answer("Hello"),
        ])
        .await;
        let mut client =
            crate::OpenAIResponsesClient::new("sk-test".into(), "gpt-5".into(), url.clone());
        client.set_retry_policy(quick_retries());

        let error = client
            .send_message(hello_request(), Some(&ignore_chunks()))
            .await
            .expect_err("left to the caller");
        assert_eq!(requests.lock().unwrap().len(), 1, "{failure}");
        assert!(error.is::<crate::retry::FailedAfterOutput>(), "{error:#}");

        // Before any output the client retries it itself.
        let (url, requests) = create_scripted_sse_server(vec![
            vec![
                json!({"type": "response.created", "response": {"id": "resp_1"}}),
                failure,
            ],
            responses_answer("Hello"),
        ])
        .await;
        let mut client = crate::OpenAIResponsesClient::new("sk-test".into(), "gpt-5".into(), url);
        client.set_retry_policy(quick_retries());
        client
            .send_message(hello_request(), Some(&ignore_chunks()))
            .await?;
        assert_eq!(requests.lock().unwrap().len(), 2);
    }
    Ok(())
}

#[tokio::test]
async fn test_anthropic_failure_after_output_is_handed_over() -> Result<()> {
    let overloaded = json!({"type": "error",
        "error": {"type": "overloaded_error", "message": "Overloaded"}});
    let (url, requests) = create_scripted_sse_server(vec![
        vec![
            message_start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hel"}}),
            overloaded.clone(),
        ],
        text_reply("Hello"),
    ])
    .await;
    let mut client = AnthropicClient::new("sk-test".into(), "claude-test".into(), url);
    client.set_retry_policy(quick_retries());

    let error = client
        .send_message(hello_request(), Some(&ignore_chunks()))
        .await
        .expect_err("left to the caller");
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(error.is::<crate::retry::FailedAfterOutput>(), "{error:#}");

    // Before any output the client retries it itself.
    let (url, requests) =
        create_scripted_sse_server(vec![vec![message_start(), overloaded], text_reply("Hello")])
            .await;
    let mut client = AnthropicClient::new("sk-test".into(), "claude-test".into(), url);
    client.set_retry_policy(quick_retries());
    client
        .send_message(hello_request(), Some(&ignore_chunks()))
        .await?;
    assert_eq!(requests.lock().unwrap().len(), 2);
    Ok(())
}

fn chat_chunk(delta: serde_json::Value, finish_reason: Option<&str>) -> serde_json::Value {
    json!({"object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]})
}

fn chat_answer(text: &str) -> Vec<serde_json::Value> {
    vec![
        chat_chunk(json!({"role": "assistant", "content": text}), None),
        chat_chunk(json!({}), Some("stop")),
    ]
}

/// An error object in a Chat Completions stream is a provider error: retried
/// before output, handed to the agent loop after it.
#[tokio::test]
async fn test_chat_completions_stream_error_is_retried_like_an_http_error() -> Result<()> {
    let failure = json!({"error": {"message": "The server had an error",
        "type": "server_error", "param": null, "code": null}});
    let (url, requests) = create_scripted_sse_server(vec![
        vec![
            chat_chunk(json!({"role": "assistant", "content": "Hel"}), None),
            failure.clone(),
        ],
        chat_answer("Hello"),
    ])
    .await;
    let mut client = crate::OpenAIClient::new("sk-test".into(), "gpt-4o".into(), url);
    client.set_retry_policy(quick_retries());
    let error = client
        .send_message(hello_request(), Some(&ignore_chunks()))
        .await
        .expect_err("left to the caller");
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(error.is::<crate::retry::FailedAfterOutput>(), "{error:#}");
    assert!(
        matches!(
            error.downcast_ref::<ApiError>(),
            Some(ApiError::ServiceError(_))
        ),
        "{error:#}"
    );

    let (url, requests) =
        create_scripted_sse_server(vec![vec![failure], chat_answer("Hello")]).await;
    let mut client = crate::OpenAIClient::new("sk-test".into(), "gpt-4o".into(), url);
    client.set_retry_policy(quick_retries());
    let response = client
        .send_message(hello_request(), Some(&ignore_chunks()))
        .await?;
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert!(matches!(&response.content[..], [ContentBlock::Text { text, .. }] if text == "Hello"));
    Ok(())
}

fn vertex_chunk(text: &str) -> serde_json::Value {
    json!({"candidates": [{"content": {"role": "model", "parts": [{"text": text}]}}]})
}

#[tokio::test]
async fn test_vertex_stream_error_is_retried_like_an_http_error() -> Result<()> {
    let failure = json!({"error": {"code": 503, "message": "The model is overloaded.",
        "status": "UNAVAILABLE"}});
    let (url, requests) = create_scripted_sse_server(vec![
        vec![vertex_chunk("Hel"), failure.clone()],
        vec![vertex_chunk("Hello")],
    ])
    .await;
    let mut client = crate::VertexClient::new("key".into(), "gemini-test".into(), url);
    client.set_retry_policy(quick_retries());
    let error = client
        .send_message(hello_request(), Some(&ignore_chunks()))
        .await
        .expect_err("left to the caller");
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(error.is::<crate::retry::FailedAfterOutput>(), "{error:#}");

    let (url, requests) =
        create_scripted_sse_server(vec![vec![failure], vec![vertex_chunk("Hello")]]).await;
    let mut client = crate::VertexClient::new("key".into(), "gemini-test".into(), url);
    client.set_retry_policy(quick_retries());
    client
        .send_message(hello_request(), Some(&ignore_chunks()))
        .await?;
    assert_eq!(requests.lock().unwrap().len(), 2);
    Ok(())
}

/// Ollama never retries; the error it streams arrives typed.
#[tokio::test]
async fn test_ollama_stream_error_is_a_provider_error() {
    let (url, _) = create_scripted_server(
        vec![vec![
            json!({"message": {"role": "assistant", "content": "Hel"}, "done": false}),
            json!({"error": "model runner has unexpectedly stopped"}),
        ]],
        |event| format!("{event}\n"),
    )
    .await;
    let mut client = crate::OllamaClient::new("llama-test".into(), url);
    let error = client
        .send_message(hello_request(), Some(&ignore_chunks()))
        .await
        .expect_err("a stream error");
    assert!(
        matches!(error.downcast_ref::<ApiError>(), Some(ApiError::ServiceError(m)) if m.contains("unexpectedly stopped")),
        "{error:#}"
    );
}

// ---------------------------------------------------------------------------
// A callback that stops the stream keeps the answer so far
// ---------------------------------------------------------------------------

/// The text a stopping callback saw before it stopped the stream, and every
/// chunk it was handed after.
type Stopped = (Arc<Mutex<String>>, Arc<Mutex<Vec<StreamingChunk>>>);

/// A callback that ends the stream once the text has said "STOP", like a
/// text tool dialect after a complete tool block.
fn stopping_callback() -> (StreamingCallback, Stopped) {
    let seen = Arc::new(Mutex::new(String::new()));
    let after = Arc::new(Mutex::new(Vec::new()));
    let callback: StreamingCallback = Box::new({
        let (seen, after) = (seen.clone(), after.clone());
        move |chunk: &StreamingChunk| {
            let mut seen = seen.lock().unwrap();
            if seen.contains("STOP") {
                after.lock().unwrap().push(chunk.clone());
                if matches!(chunk, StreamingChunk::Text(_)) {
                    return Err(crate::StopStreaming::new("text after the tool block").into());
                }
            } else if let StreamingChunk::Text(text) = chunk {
                seen.push_str(text);
            }
            Ok(())
        }
    });
    (callback, (seen, after))
}

/// What a stopped client may still send: the refused chunk first, then
/// only the end of the stream.
fn assert_nothing_forwarded_after_the_stop(after: &[StreamingChunk], name: &str) {
    assert!(
        matches!(after.first(), Some(StreamingChunk::Text(text)) if text == " refused"),
        "{name}: {after:?}"
    );
    let forwarded: Vec<_> = after
        .iter()
        .skip(1)
        .filter(|chunk| !matches!(chunk, StreamingChunk::StreamingComplete))
        .collect();
    assert!(forwarded.is_empty(), "{name}: {after:?}");
}

/// The text blocks of `response`, joined.
fn response_text(response: &LLMResponse) -> String {
    response
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Every client stops reading when the callback says so and returns what
/// streamed until then (the refused chunk included, as the clients keep a
/// chunk before they hand it on), without sending the request again.
#[tokio::test]
async fn test_every_client_stops_where_the_callback_says() -> Result<()> {
    type Client = fn(String) -> Box<dyn LLMProvider>;
    let anthropic = {
        let mut events = vec![
            message_start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello STOP"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": " refused"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": " never"}}),
            json!({"type": "content_block_stop", "index": 0}),
        ];
        events.extend(message_end());
        events
    };
    let chat = vec![
        chat_chunk(json!({"role": "assistant", "content": "Hello STOP"}), None),
        chat_chunk(json!({"content": " refused"}), None),
        chat_chunk(json!({"content": " never"}), None),
        chat_chunk(json!({}), Some("stop")),
        json!({"object": "chat.completion.chunk", "choices": [],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}),
    ];
    let vertex = vec![
        vertex_chunk("Hello STOP"),
        vertex_chunk(" refused"),
        vertex_chunk(" never"),
        json!({"candidates": [{"content": {"role": "model", "parts": [{"text": ""}]},
                "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5,
                "totalTokenCount": 15}}),
    ];
    let responses = vec![
        json!({"type": "response.created", "response": {"id": "resp_1"}}),
        json!({"type": "response.output_item.added",
            "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Hello STOP"}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": " refused"}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": " never"}),
        json!({"type": "response.output_item.done",
            "item": {"type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "output_text", "text": "Hello STOP refused never"}]}}),
        json!({"type": "response.completed",
            "response": {"id": "resp_1", "status": "completed", "output": [],
                "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}}),
    ];
    let ollama = vec![
        json!({"message": {"role": "assistant", "content": "Hello STOP"}, "done": false}),
        json!({"message": {"role": "assistant", "content": " refused"}, "done": false}),
        json!({"message": {"role": "assistant", "content": " never"}, "done": false}),
        json!({"message": {"role": "assistant", "content": ""}, "done": true,
            "prompt_eval_count": 10, "eval_count": 5}),
    ];

    let cases: Vec<(&str, Vec<serde_json::Value>, Client)> = vec![
        ("anthropic", anthropic, |url| {
            Box::new(AnthropicClient::new("sk".into(), "claude-test".into(), url))
        }),
        ("chat completions", chat, |url| {
            Box::new(crate::OpenAIClient::new("sk".into(), "gpt-4o".into(), url))
        }),
        ("vertex", vertex, |url| {
            Box::new(crate::VertexClient::new(
                "key".into(),
                "gemini-test".into(),
                url,
            ))
        }),
        ("responses", responses, |url| {
            Box::new(crate::OpenAIResponsesClient::new(
                "sk".into(),
                "gpt-5".into(),
                url,
            ))
        }),
    ];
    for (name, events, client) in cases {
        let (url, requests) = create_scripted_sse_server(vec![events.clone(), events]).await;
        let (callback, (seen, after)) = stopping_callback();
        let response = client(url)
            .send_message(hello_request(), Some(&callback))
            .await?;
        assert_eq!(response_text(&response), "Hello STOP refused", "{name}");
        assert_eq!(*seen.lock().unwrap(), "Hello STOP", "{name}");
        assert_nothing_forwarded_after_the_stop(&after.lock().unwrap(), name);
        assert_eq!(requests.lock().unwrap().len(), 1, "{name}");
        assert_eq!(
            response.stop_reason,
            Some(StopReason::StoppedByCallback),
            "{name}"
        );
        // The usage comes at the end of the stream.
        assert_eq!(
            (response.usage.input_tokens, response.usage.output_tokens),
            (10, 5),
            "{name}"
        );
    }

    let (url, requests) = create_scripted_server(vec![ollama], |event| format!("{event}\n")).await;
    let (callback, (seen, after)) = stopping_callback();
    let response = crate::OllamaClient::new("llama-test".into(), url)
        .send_message(hello_request(), Some(&callback))
        .await?;
    assert_eq!(response_text(&response), "Hello STOP refused", "ollama");
    assert_eq!(*seen.lock().unwrap(), "Hello STOP", "ollama");
    assert_nothing_forwarded_after_the_stop(&after.lock().unwrap(), "ollama");
    assert_eq!(
        (response.usage.input_tokens, response.usage.output_tokens),
        (10, 5),
        "ollama"
    );
    assert_eq!(requests.lock().unwrap().len(), 1, "ollama");
    assert_eq!(response.stop_reason, Some(StopReason::StoppedByCallback));
    Ok(())
}

/// The answer "Hello", cut off at the output limit, as each provider sends
/// it: streamed events and the non-streamed body.
struct CutOffAnswer {
    name: &'static str,
    client: fn(String) -> Box<dyn LLMProvider>,
    events: Vec<serde_json::Value>,
    body: serde_json::Value,
    /// NDJSON instead of server-sent events.
    ndjson: bool,
}

fn cut_off_answers() -> Vec<CutOffAnswer> {
    vec![
        CutOffAnswer {
            name: "anthropic",
            client: |url| Box::new(AnthropicClient::new("sk".into(), "claude-test".into(), url)),
            events: vec![
                message_start(),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello"}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 5}}),
                json!({"type": "message_stop"}),
            ],
            body: json!({"id": "msg_1", "type": "message", "role": "assistant",
                "model": "claude-test", "content": [{"type": "text", "text": "Hello"}],
                "stop_reason": "max_tokens",
                "usage": {"input_tokens": 10, "output_tokens": 5}}),
            ndjson: false,
        },
        CutOffAnswer {
            name: "chat completions",
            client: |url| Box::new(crate::OpenAIClient::new("sk".into(), "gpt-4o".into(), url)),
            events: vec![
                chat_chunk(json!({"role": "assistant", "content": "Hello"}), None),
                chat_chunk(json!({}), Some("length")),
            ],
            body: json!({"choices": [{"index": 0,
                    "message": {"role": "assistant", "content": "Hello"},
                    "finish_reason": "length"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}),
            ndjson: false,
        },
        CutOffAnswer {
            name: "vertex",
            client: |url| {
                Box::new(crate::VertexClient::new(
                    "key".into(),
                    "gemini-test".into(),
                    url,
                ))
            },
            events: vec![
                vertex_chunk("Hello"),
                json!({"candidates": [{"content": {"role": "model", "parts": [{"text": ""}]},
                        "finishReason": "MAX_TOKENS"}],
                    "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5,
                        "totalTokenCount": 15}}),
            ],
            body: json!({"candidates": [{"content": {"role": "model",
                    "parts": [{"text": "Hello"}]}, "finishReason": "MAX_TOKENS"}],
                "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5,
                    "totalTokenCount": 15}}),
            ndjson: false,
        },
        CutOffAnswer {
            name: "responses",
            client: |url| {
                Box::new(crate::OpenAIResponsesClient::new(
                    "sk".into(),
                    "gpt-5".into(),
                    url,
                ))
            },
            events: vec![
                json!({"type": "response.created", "response": {"id": "resp_1"}}),
                json!({"type": "response.output_item.added",
                    "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
                json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Hello"}),
                json!({"type": "response.output_item.done",
                    "item": {"type": "message", "id": "msg_1", "role": "assistant",
                        "content": [{"type": "output_text", "text": "Hello"}]}}),
                json!({"type": "response.incomplete",
                    "response": {"id": "resp_1", "status": "incomplete",
                        "incomplete_details": {"reason": "max_output_tokens"}, "output": [],
                        "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}}),
            ],
            body: json!({"id": "resp_1", "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": [{"type": "message", "id": "msg_1", "role": "assistant",
                    "content": [{"type": "output_text", "text": "Hello"}]}],
                "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}),
            ndjson: false,
        },
        CutOffAnswer {
            name: "ollama",
            client: |url| Box::new(crate::OllamaClient::new("llama-test".into(), url)),
            events: vec![
                json!({"message": {"role": "assistant", "content": "Hello"}, "done": false}),
                json!({"message": {"role": "assistant", "content": ""}, "done": true,
                    "done_reason": "length", "prompt_eval_count": 10, "eval_count": 5}),
            ],
            body: json!({"message": {"role": "assistant", "content": "Hello"}, "done": true,
                "done_reason": "length", "prompt_eval_count": 10, "eval_count": 5}),
            ndjson: true,
        },
    ]
}

/// Every client tells its caller that an answer was cut off at the output
/// limit, streamed or not, and keeps the answer.
#[tokio::test]
async fn test_every_client_reports_the_output_limit() -> Result<()> {
    for case in cut_off_answers() {
        let frame: fn(&serde_json::Value) -> String = if case.ndjson {
            |event| format!("{event}\n")
        } else {
            |event| match event["type"].as_str() {
                Some(event_type) => format!("event: {event_type}\ndata: {event}\n\n"),
                None => format!("data: {event}\n\n"),
            }
        };
        let (url, _) = create_scripted_server(vec![case.events], frame).await;
        let response = (case.client)(url)
            .send_message(hello_request(), Some(&ignore_chunks()))
            .await?;
        assert_eq!(response_text(&response), "Hello", "{} streaming", case.name);
        assert_eq!(
            response.stop_reason,
            Some(StopReason::OutputLimit),
            "{} streaming",
            case.name
        );

        let (url, _) = create_scripted_server(vec![vec![case.body]], |body| body.to_string()).await;
        let response = (case.client)(url)
            .send_message(hello_request(), None)
            .await?;
        assert_eq!(
            response_text(&response),
            "Hello",
            "{} non-streaming",
            case.name
        );
        assert_eq!(
            response.stop_reason,
            Some(StopReason::OutputLimit),
            "{} non-streaming",
            case.name
        );
    }
    Ok(())
}

/// The first value of `key` in `value`, depth first.
fn first_value<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    match value {
        serde_json::Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|value| first_value(value, key))),
        serde_json::Value::Array(items) => items.iter().find_map(|item| first_value(item, key)),
        _ => None,
    }
}

/// A tool call whose arguments did not parse (it was cut off at the output
/// limit) goes back in a form each API takes: as the text the model wrote
/// where arguments are text, as an empty object where the input must be an
/// object, since a session can carry the call over to another provider.
#[tokio::test]
async fn test_every_client_resends_a_call_whose_arguments_did_not_parse() -> Result<()> {
    const CUT: &str = r#"{"path": "a.txt", "content": "hel"#;
    let request = LLMRequest {
        messages: vec![
            Message::new_user("Hi"),
            Message::new_assistant_content(vec![ContentBlock::new_tool_use(
                "call_1",
                "write_file",
                serde_json::Value::String(CUT.into()),
            )]),
            Message::new_user_content(vec![ContentBlock::new_tool_result("call_1", "Not run.")]),
        ],
        ..LLMRequest::default()
    };
    let expected = [
        ("anthropic", "input", json!({})),
        ("chat completions", "arguments", json!(CUT)),
        ("vertex", "args", json!({})),
        ("responses", "arguments", json!(CUT)),
        ("ollama", "arguments", json!({})),
    ];
    for (case, (name, key, input)) in cut_off_answers().into_iter().zip(expected) {
        assert_eq!(case.name, name);
        let (url, requests) =
            create_scripted_server(vec![vec![case.body]], |body| body.to_string()).await;
        (case.client)(url)
            .send_message(request.clone(), None)
            .await?;
        let body = requests.lock().unwrap()[0].clone();
        assert_eq!(first_value(&body, key), Some(&input), "{name}: {body}");
    }
    Ok(())
}
