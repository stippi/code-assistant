//! What the Chat Completions, Anthropic and Vertex clients put on the wire
//! for a history. The request is the provider's prompt-cache key: these
//! tests pin the exact bodies of histories that work, so a change of the
//! conversion that would cost the cache shows up here. Byte for byte when
//! serde_json keeps key order (as in the app), as JSON values otherwise
//! (see `responses_wire`).

use super::responses_wire::{assert_body, sse_server};
use crate::types::*;
use crate::{AnthropicClient, LLMProvider, OpenAIClient, StreamingCallback, VertexClient};
use serde_json::json;

fn ignore_chunks() -> StreamingCallback {
    Box::new(|_| Ok(()))
}

/// The one body the client sent for `request`, answered with `events`.
async fn body_of(
    events: Vec<serde_json::Value>,
    send: impl AsyncFnOnce(String, LLMRequest) -> anyhow::Result<LLMResponse>,
    request: LLMRequest,
) -> String {
    let (url, bodies) = sse_server(events).await;
    send(url, request).await.unwrap();
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    bodies[0].clone()
}

pub(super) async fn chat_body(request: LLMRequest) -> String {
    let events = vec![
        json!({"choices": [{"delta": {"content": "Ok"}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}),
    ];
    body_of(
        events,
        async |url, request| {
            OpenAIClient::new("sk-test".into(), "gpt-test".into(), url)
                .send_message(request, Some(&ignore_chunks()))
                .await
        },
        request,
    )
    .await
}

pub(super) async fn anthropic_body(request: LLMRequest) -> String {
    let events = vec![
        json!({"type": "message_start", "message": {
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
            "content": [], "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "Ok"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ];
    body_of(
        events,
        async |url, request| {
            AnthropicClient::new("sk-test".into(), "claude-test".into(), url)
                .send_message(request, Some(&ignore_chunks()))
                .await
        },
        request,
    )
    .await
}

pub(super) async fn vertex_body(request: LLMRequest) -> String {
    let events = vec![json!({
        "candidates": [{"content": {"role": "model", "parts": [{"text": "Ok"}]},
            "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1}
    })];
    body_of(
        events,
        async |url, request| {
            VertexClient::new("key".into(), "gemini-test".into(), url)
                .send_message(request, Some(&ignore_chunks()))
                .await
        },
        request,
    )
    .await
}

fn tools() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "read_files".into(),
        description: "Read files".into(),
        parameters: json!({
            "type": "object",
            "properties": {"paths": {"type": "array", "items": {"type": "string"}}},
            "required": ["paths"]
        }),
        defer_loading: false,
    }]
}

/// A history with the block kinds an ordinary session holds: plain and
/// structured text, reasoning, parallel tool calls and their results, a
/// user image, and text that needs escaping.
fn ordinary_request() -> LLMRequest {
    LLMRequest {
        system_prompt: "You are a coding agent.\nBe brief.".into(),
        session_id: "session-1".into(),
        request_id: 7,
        tools: Some(tools()),
        messages: vec![
            Message::new_user("Look at \"main.rs\" — please ✓"),
            Message::new_assistant_content(vec![
                ContentBlock::new_thinking("Plan the read", "sig_1"),
                ContentBlock::new_text("Reading them."),
                ContentBlock::new_tool_use("tool-1-1", "read_files", json!({"paths": ["main.rs"]})),
                ContentBlock::new_tool_use("tool-1-2", "read_files", json!({"paths": ["lib.rs"]})),
            ]),
            Message::new_user_content(vec![
                ContentBlock::new_tool_result("tool-1-1", "fn main() {\n    println!(\"hi\");\n}"),
                ContentBlock::new_tool_result("tool-1-2", "pub fn lib() {}"),
            ]),
            Message::new_assistant_content(vec![ContentBlock::new_text("It prints hi.")]),
            Message::new_user_content(vec![
                ContentBlock::new_text("And this picture?"),
                ContentBlock::new_image_base64("image/jpeg", "/9j/4AAQ"),
            ]),
            Message::new_assistant("A cat."),
            Message::new_user("Thanks"),
        ],
        ..LLMRequest::default()
    }
}

/// The ordinary history as the Chat Completions client sends it.
const CHAT_ORDINARY: &str = r#"{"model":"gpt-test","messages":[{"role":"system","content":"You are a coding agent.\nBe brief."},{"role":"user","content":"Look at \"main.rs\" — please ✓"},{"role":"assistant","content":[{"type":"text","text":"Plan the read"},{"type":"text","text":"Reading them."}],"tool_calls":[{"id":"tool-1-1","type":"function","function":{"name":"read_files","arguments":"{\"paths\":[\"main.rs\"]}"}},{"id":"tool-1-2","type":"function","function":{"name":"read_files","arguments":"{\"paths\":[\"lib.rs\"]}"}}]},{"role":"tool","content":"fn main() {\n    println!(\"hi\");\n}","tool_call_id":"tool-1-1"},{"role":"tool","content":"pub fn lib() {}","tool_call_id":"tool-1-2"},{"role":"assistant","content":"It prints hi."},{"role":"user","content":[{"type":"text","text":"And this picture?"},{"type":"image_url","image_url":{"url":"data:image/jpeg;base64,/9j/4AAQ"}}]},{"role":"assistant","content":"A cat."},{"role":"user","content":"Thanks"}],"temperature":1.0,"stream":true,"tools":[{"type":"function","function":{"name":"read_files","description":"Read files","parameters":{"type":"object","properties":{"paths":{"type":"array","items":{"type":"string"}}},"required":["paths"]}}}],"tool_choice":"auto","stream_options":{"include_usage":true},"prompt_cache_key":"session-1"}"#;

/// The ordinary history as the Anthropic client sends it.
const ANTHROPIC_ORDINARY: &str = r#"{"model":"claude-test","max_tokens":8192,"system":[{"type":"text","text":"You are a coding agent.\nBe brief.","cache_control":{"type":"ephemeral"}}],"stream":true,"messages":[{"role":"user","content":[{"type":"text","text":"Look at \"main.rs\" — please ✓"}]},{"role":"assistant","content":[{"type":"thinking","thinking":"Plan the read","signature":"sig_1"},{"type":"text","text":"Reading them."},{"type":"tool_use","id":"tool-1-1","name":"read_files","input":{"paths":["main.rs"]}},{"type":"tool_use","id":"tool-1-2","name":"read_files","input":{"paths":["lib.rs"]}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool-1-1","content":"fn main() {\n    println!(\"hi\");\n}"},{"type":"tool_result","tool_use_id":"tool-1-2","content":"pub fn lib() {}"}]},{"role":"assistant","content":[{"type":"text","text":"It prints hi."}]},{"role":"user","content":[{"type":"text","text":"And this picture?","cache_control":{"type":"ephemeral"}},{"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"/9j/4AAQ"}}]},{"role":"assistant","content":[{"type":"text","text":"A cat."}]},{"role":"user","content":[{"type":"text","text":"Thanks","cache_control":{"type":"ephemeral"}}]}],"tool_choice":{"type":"auto"},"tools":[{"name":"read_files","description":"Read files","input_schema":{"type":"object","properties":{"paths":{"type":"array","items":{"type":"string"}}},"required":["paths"]},"cache_control":{"type":"ephemeral"}}]}"#;

/// The ordinary history as the Vertex client sends it.
const VERTEX_ORDINARY: &str = r#"{"system_instruction":{"parts":{"text":"You are a coding agent.\nBe brief."}},"contents":[{"role":"user","parts":[{"text":"Look at \"main.rs\" — please ✓"}]},{"role":"model","parts":[{"text":"Plan the read","thought":true,"thoughtSignature":"sig_1"},{"text":"Reading them."},{"functionCall":{"name":"read_files","args":{"paths":["main.rs"]}}},{"functionCall":{"name":"read_files","args":{"paths":["lib.rs"]}}}]},{"role":"user","parts":[{"functionResponse":{"name":"read_files","response":{"result":"fn main() {\n    println!(\"hi\");\n}"}}},{"functionResponse":{"name":"read_files","response":{"result":"pub fn lib() {}"}}}]},{"role":"model","parts":[{"text":"It prints hi."}]},{"role":"user","parts":[{"text":"And this picture?"},{"inlineData":{"mimeType":"image/jpeg","data":"/9j/4AAQ"}}]},{"role":"model","parts":[{"text":"A cat."}]},{"role":"user","parts":[{"text":"Thanks"}]}],"generation_config":{"temperature":1.0,"max_output_tokens":65536,"response_mime_type":"text/plain"},"tools":[{"functionDeclarations":[{"name":"read_files","description":"Read files","parameters":{"type":"object","properties":{"paths":{"type":"array","items":{"type":"string"}}},"required":["paths"]}}]}],"tool_config":{"function_calling_config":{"mode":"AUTO","stream_function_call_arguments":true}}}"#;

#[tokio::test]
async fn chat_client_sends_the_ordinary_history_unchanged() {
    assert_body(&chat_body(ordinary_request()).await, CHAT_ORDINARY);
}

#[tokio::test]
async fn anthropic_client_sends_the_ordinary_history_unchanged() {
    assert_body(
        &anthropic_body(ordinary_request()).await,
        ANTHROPIC_ORDINARY,
    );
}

#[tokio::test]
async fn vertex_client_sends_the_ordinary_history_unchanged() {
    assert_body(&vertex_body(ordinary_request()).await, VERTEX_ORDINARY);
}

/// Two tool calls, the second answered with a screenshot, and a note the
/// agent added after the results.
fn screenshot_request() -> LLMRequest {
    LLMRequest {
        session_id: "session-1".into(),
        messages: vec![
            Message::new_user("Check the page"),
            Message::new_assistant_content(vec![
                ContentBlock::new_tool_use("tool-1-1", "read_files", json!({"paths": ["a"]})),
                ContentBlock::new_tool_use("tool-1-2", "screenshot", json!({})),
            ]),
            Message::new_user_content(vec![
                ContentBlock::new_tool_result("tool-1-1", "a"),
                ContentBlock::new_tool_result_with_images(
                    "tool-1-2",
                    "Screenshot taken",
                    vec![
                        ToolResultImage {
                            media_type: "image/png".into(),
                            base64_data: "iVBORw0KGgo=".into(),
                        },
                        ToolResultImage {
                            media_type: "image/jpeg".into(),
                            base64_data: "/9j/4AAQ".into(),
                        },
                    ],
                ),
                ContentBlock::new_text("Keep it short."),
            ]),
        ],
        ..LLMRequest::default()
    }
}

/// A `tool` message takes text only, and every `tool` message must follow
/// the assistant message directly: the images come after the last of them,
/// in a user message that names the tool call.
#[tokio::test]
async fn chat_client_sends_tool_result_images_after_the_tool_messages() {
    let body: serde_json::Value =
        serde_json::from_str(&chat_body(screenshot_request()).await).unwrap();
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": ""},
            {"role": "user", "content": "Check the page"},
            {"role": "assistant", "content": "", "tool_calls": [
                {"id": "tool-1-1", "type": "function",
                    "function": {"name": "read_files", "arguments": "{\"paths\":[\"a\"]}"}},
                {"id": "tool-1-2", "type": "function",
                    "function": {"name": "screenshot", "arguments": "{}"}}
            ]},
            {"role": "tool", "content": "a", "tool_call_id": "tool-1-1"},
            {"role": "tool", "content": "Screenshot taken", "tool_call_id": "tool-1-2"},
            {"role": "user", "content": [
                {"type": "text", "text": "The images of the result of tool call tool-1-2:"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,/9j/4AAQ"}}
            ]},
            {"role": "user", "content": "Keep it short."}
        ])
    );
}

/// Edge cases several APIs reject: empty text and reasoning blocks, an
/// assistant message left with nothing to send, and an empty tool list.
fn empty_blocks_request() -> LLMRequest {
    LLMRequest {
        session_id: "session-1".into(),
        tools: Some(Vec::new()),
        messages: vec![
            Message::new_user("Hi"),
            Message::new_assistant_content(vec![
                ContentBlock::new_thinking("", ""),
                ContentBlock::new_text(""),
                ContentBlock::new_tool_use("tool-1-1", "read_files", json!({"paths": ["a"]})),
            ]),
            Message::new_user_content(vec![ContentBlock::new_tool_result("tool-1-1", "a")]),
            Message::new_assistant_content(vec![
                ContentBlock::new_thinking("", ""),
                ContentBlock::new_text(""),
            ]),
            Message::new_user("Go on"),
            Message::new_assistant(""),
            Message::new_user("Still there?"),
        ],
        ..LLMRequest::default()
    }
}

fn parse(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap()
}

#[tokio::test]
async fn chat_client_leaves_out_empty_reasoning_and_empty_tool_lists() {
    let body = parse(&chat_body(empty_blocks_request()).await);
    assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
    let assistant: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "assistant")
        .map(|message| &message["content"])
        .collect();
    // Empty content stays a string; the API takes it next to tool calls
    // and for an answer that said nothing
    assert_eq!(assistant, [&json!(""), &json!(""), &json!("")]);

    // Empty reasoning is left out like empty text, not sent as a text part
    let request = LLMRequest {
        messages: vec![
            Message::new_user("Hi"),
            Message::new_assistant_content(vec![
                ContentBlock::new_thinking("", ""),
                ContentBlock::new_text("Done."),
            ]),
        ],
        ..LLMRequest::default()
    };
    let body = parse(&chat_body(request).await);
    assert_eq!(
        body["messages"][2],
        json!({"role": "assistant", "content": "Done."})
    );
}

#[tokio::test]
async fn anthropic_client_leaves_out_empty_blocks_messages_and_tool_lists() {
    let body = parse(&anthropic_body(empty_blocks_request()).await);
    assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "Hi"}]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "tool-1-1", "name": "read_files",
                    "input": {"paths": ["a"]}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tool-1-1", "content": "a"}
            ]},
            {"role": "user", "content": [
                {"type": "text", "text": "Go on", "cache_control": {"type": "ephemeral"}}
            ]},
            {"role": "user", "content": [
                {"type": "text", "text": "Still there?", "cache_control": {"type": "ephemeral"}}
            ]}
        ])
    );
}

#[tokio::test]
async fn vertex_client_leaves_out_empty_parts_contents_and_tool_lists() {
    let body = parse(&vertex_body(empty_blocks_request()).await);
    assert!(body.get("tools").is_none() && body.get("tool_config").is_none());
    assert_eq!(
        body["contents"],
        json!([
            {"role": "user", "parts": [{"text": "Hi"}]},
            {"role": "model", "parts": [
                {"functionCall": {"name": "read_files", "args": {"paths": ["a"]}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "read_files", "response": {"result": "a"}}}
            ]},
            {"role": "user", "parts": [{"text": "Go on"}]},
            {"role": "user", "parts": [{"text": "Still there?"}]}
        ])
    );
}
