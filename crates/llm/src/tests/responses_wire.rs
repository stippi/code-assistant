//! The request bodies both Responses clients put on the wire.
//!
//! The request is the provider's prompt-cache key: a byte that differs from
//! the previous request invalidates the cached prefix behind it. These tests
//! pin the exact bodies for a history with every block kind an ordinary
//! session holds.
//!
//! The bytes depend on serde_json's `preserve_order` feature, which the
//! workspace turns on (`code_assistant_core`) but a build of this crate alone
//! does not: with it, keys keep the order the clients write them in, which is
//! what the app sends; without it, maps sort their keys. The expected bodies
//! are written in the app's order and compared byte for byte when the
//! feature is on, as JSON values otherwise.

use crate::types::*;
use crate::{LLMProvider, OpenAIResponsesClient, OpenAIResponsesWsClient, StreamingCallback};
use axum::{Router, routing::post};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::Message as WsMessage;

/// Whether serde_json keeps the insertion order of object keys.
fn preserves_key_order() -> bool {
    let object = json!({"b": 0, "a": 0});
    object.as_object().unwrap().keys().next().map(String::as_str) == Some("b")
}

/// Compare a request body with the expected one: byte for byte when key order
/// is preserved (as in the app), else as JSON values.
#[track_caller]
fn assert_body(actual: &str, expected: &str) {
    if preserves_key_order() {
        assert_eq!(actual, expected);
    } else {
        let actual: serde_json::Value = serde_json::from_str(actual).unwrap();
        let expected: serde_json::Value = serde_json::from_str(expected).unwrap();
        assert_eq!(actual, expected);
    }
}

/// The events of a short answer, for both transports.
fn answer_events() -> Vec<serde_json::Value> {
    vec![
        json!({"type": "response.created", "response": {"id": "resp_9"}}),
        json!({"type": "response.output_text.delta", "item_id": "msg_9", "delta": "Ok"}),
        json!({"type": "response.output_item.done",
            "item": {"type": "message", "id": "msg_9", "role": "assistant",
                "content": [{"type": "output_text", "text": "Ok"}]}}),
        json!({"type": "response.completed",
            "response": {"id": "resp_9", "status": "completed", "output": []}}),
    ]
}

/// An SSE endpoint that answers every request with [`answer_events`] and keeps
/// the raw request bodies.
async fn sse_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let recorded = bodies.clone();
    let app = Router::new().route(
        "/*path",
        post(move |body: String| {
            let recorded = recorded.clone();
            async move {
                recorded.lock().unwrap().push(body);
                let sse: String = answer_events()
                    .iter()
                    .map(|event| format!("data: {event}\n\n"))
                    .collect();
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, bodies)
}

/// A WebSocket endpoint that answers every `response.create` with
/// [`answer_events`] and keeps the raw request frames.
async fn ws_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let frames = Arc::new(Mutex::new(Vec::new()));
    let recorded = frames.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let recorded = recorded.clone();
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                while let Some(Ok(message)) = ws.next().await {
                    let WsMessage::Text(text) = message else {
                        continue;
                    };
                    recorded.lock().unwrap().push(text.to_string());
                    for event in answer_events() {
                        let frame = WsMessage::Text(event.to_string().into());
                        if ws.send(frame).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (url, frames)
}

fn ignore_chunks() -> StreamingCallback {
    Box::new(|_| Ok(()))
}

/// The model's request overlay as the factory passes it on: reasoning makes
/// the clients ask for the encrypted reasoning items.
fn reasoning_config() -> serde_json::Value {
    json!({"reasoning": {"effort": "medium", "summary": "auto"}})
}

/// A model that takes explicit cache breakpoints, so they are pinned too.
const MODEL: &str = "gpt-5.6";

/// The body the HTTP client sends for `request`.
pub(super) async fn http_body(request: LLMRequest) -> String {
    let (url, bodies) = sse_server().await;
    let mut client = OpenAIResponsesClient::new("sk-test".into(), MODEL.into(), url)
        .with_custom_config(reasoning_config());
    client
        .send_message(request, Some(&ignore_chunks()))
        .await
        .unwrap();
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    bodies[0].clone()
}

/// The frame the WebSocket client sends for `request` on a fresh connection.
pub(super) async fn ws_body(request: LLMRequest) -> String {
    let (url, frames) = ws_server().await;
    let mut client = OpenAIResponsesWsClient::new("sk-test".into(), MODEL.into(), url)
        .with_custom_config(reasoning_config());
    client
        .send_message(request, Some(&ignore_chunks()))
        .await
        .unwrap();
    let frames = frames.lock().unwrap();
    assert_eq!(frames.len(), 1);
    frames[0].clone()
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

fn assistant(blocks: Vec<ContentBlock>) -> Message {
    Message::new_assistant_content(blocks)
}

fn user(blocks: Vec<ContentBlock>) -> Message {
    Message::new_user_content(blocks)
}

/// A history with every block kind an ordinary Responses session holds:
/// plain and structured text with and without phase labels, encrypted
/// reasoning with and without summary, tool calls, tool results with and
/// without images, user images, and text that needs escaping.
pub(super) fn ordinary_request() -> LLMRequest {
    let screenshot = ToolResultImage {
        media_type: "image/png".into(),
        base64_data: "iVBORw0KGgo=".into(),
    };
    LLMRequest {
        system_prompt: "You are a coding agent.\nBe brief.".into(),
        session_id: "session-1".into(),
        tools: Some(tools()),
        messages: vec![
            Message::new_user("Look at \"main.rs\" — please ✓"),
            assistant(vec![
                ContentBlock::new_redacted_thinking("rs_1", vec!["Plan the read"], "enc_1"),
                ContentBlock::new_text("Reading it."),
                ContentBlock::new_tool_use("call_1", "read_files", json!({"paths": ["main.rs"]})),
            ]),
            user(vec![ContentBlock::new_tool_result(
                "call_1",
                "fn main() {\n    println!(\"hi\");\n}",
            )]),
            assistant(vec![
                ContentBlock::new_redacted_thinking("rs_2", Vec::<String>::new(), "enc_2"),
                ContentBlock::new_text("Looking at the screen.")
                    .with_phase(Some(MessagePhase::Commentary)),
                ContentBlock::new_tool_use("call_2", "screenshot", json!({})),
            ]),
            user(vec![ContentBlock::new_tool_result_with_images(
                "call_2",
                "Screenshot taken",
                vec![screenshot],
            )]),
            assistant(vec![
                ContentBlock::new_text("It prints hi.").with_phase(Some(MessagePhase::FinalAnswer)),
            ]),
            user(vec![
                ContentBlock::new_text("And this picture?"),
                ContentBlock::new_image_base64("image/jpeg", "/9j/4AAQ"),
            ]),
            Message::new_assistant("A cat."),
            Message::new_user("Thanks"),
        ],
        ..LLMRequest::default()
    }
}

/// The ordinary history as the app sends it, after the envelope's opening.
const ORDINARY_INPUT: &str = concat!(
    r#""input":["#,
    r#"{"type":"message","role":"developer","content":[{"type":"input_text","text":"You are a coding agent.\nBe brief.","prompt_cache_breakpoint":{"mode":"explicit"}}]},"#,
    r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Look at \"main.rs\" — please ✓","prompt_cache_breakpoint":{"mode":"explicit"}}]},"#,
    r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"Plan the read"}],"encrypted_content":"enc_1"},"#,
    r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Reading it."}],"phase":"commentary"},"#,
    r#"{"type":"function_call","call_id":"call_1","name":"read_files","arguments":"{\"paths\":[\"main.rs\"]}"},"#,
    r#"{"type":"function_call_output","call_id":"call_1","output":"fn main() {\n    println!(\"hi\");\n}"},"#,
    r#"{"type":"reasoning","id":"rs_2","summary":[],"encrypted_content":"enc_2"},"#,
    r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Looking at the screen."}],"phase":"commentary"},"#,
    r#"{"type":"function_call","call_id":"call_2","name":"screenshot","arguments":"{}"},"#,
    r#"{"type":"function_call_output","call_id":"call_2","output":[{"type":"input_text","text":"Screenshot taken"},{"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="}]},"#,
    r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"It prints hi."}],"phase":"final_answer"},"#,
    r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"And this picture?"},{"type":"input_image","image_url":"data:image/jpeg;base64,/9j/4AAQ"}]},"#,
    r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"A cat."}],"phase":"final_answer"},"#,
    r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Thanks"}]}"#,
    r#"],"#,
);

/// What follows the input: the tools and request options.
const ORDINARY_TAIL: &str = concat!(
    r#""tools":[{"type":"function","name":"read_files","description":"Read files","parameters":{"type":"object","properties":{"paths":{"type":"array","items":{"type":"string"}}},"required":["paths"]},"strict":false}],"#,
    r#""tool_choice":"auto","parallel_tool_calls":false,"store":false,"stream":true,"#,
    r#""prompt_cache_key":"PROMPT_CACHE_KEY","#,
    r#""reasoning":{"effort":"medium","summary":"auto"},"include":["reasoning.encrypted_content"]}"#,
);

fn expected_body(opening: &str, input: &str) -> String {
    let key = crate::prompt_caching::prompt_cache_key("session-1");
    format!(
        "{opening}{input}{}",
        ORDINARY_TAIL.replace("PROMPT_CACHE_KEY", &key)
    )
}

#[tokio::test]
async fn http_client_sends_the_ordinary_history_unchanged() {
    let expected = expected_body(r#"{"model":"gpt-5.6","#, ORDINARY_INPUT);
    assert_body(&http_body(ordinary_request()).await, &expected);
}

#[tokio::test]
async fn ws_client_sends_the_ordinary_history_unchanged() {
    let expected = expected_body(
        r#"{"type":"response.create","model":"gpt-5.6","#,
        ORDINARY_INPUT,
    );
    assert_body(&ws_body(ordinary_request()).await, &expected);
}

/// Blocks a Responses session rarely holds, whose rendering differs between
/// the clients: visible reasoning (from a reasoning item without encrypted
/// content, or from another provider after a model switch), reasoning
/// without encrypted content, and an image in an assistant message.
pub(super) fn unusual_request() -> LLMRequest {
    LLMRequest {
        session_id: "session-1".into(),
        messages: vec![
            Message::new_user("Hi"),
            assistant(vec![
                ContentBlock::new_thinking("Raw reasoning", "Its summary"),
                ContentBlock::new_text("Before"),
                ContentBlock::new_redacted_thinking("rs_1", vec!["Summary only"], ""),
                ContentBlock::new_image_base64("image/png", "iVBORw0KGgo="),
                ContentBlock::new_text("After"),
            ]),
            Message::new_user("Go on"),
        ],
        ..LLMRequest::default()
    }
}

const UNUSUAL_TAIL: &str = concat!(
    r#""parallel_tool_calls":false,"store":false,"stream":true,"#,
    r#""prompt_cache_key":"PROMPT_CACHE_KEY","#,
    r#""reasoning":{"effort":"medium","summary":"auto"},"include":["reasoning.encrypted_content"]}"#,
);

fn expected_unusual_body(opening: &str, input: &str) -> String {
    let key = crate::prompt_caching::prompt_cache_key("session-1");
    format!(
        "{opening}{input}{}",
        UNUSUAL_TAIL.replace("PROMPT_CACHE_KEY", &key)
    )
}

#[tokio::test]
async fn http_client_renders_unusual_blocks() {
    let input = concat!(
        r#""input":["#,
        r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Hi"}]},"#,
        r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Raw reasoning"},{"type":"output_text","text":"Before"}],"phase":"final_answer"},"#,
        r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"Summary only"}],"encrypted_content":""},"#,
        r#"{"type":"message","role":"assistant","content":[{"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="}]},"#,
        r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"After"}],"phase":"final_answer"},"#,
        r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Go on"}]}"#,
        r#"],"#,
    );
    let expected = expected_unusual_body(r#"{"model":"gpt-5.6","#, input);
    assert_body(&http_body(unusual_request()).await, &expected);
}

#[tokio::test]
async fn ws_client_renders_unusual_blocks() {
    let input = concat!(
        r#""input":["#,
        r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Hi"}]},"#,
        r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Before"}],"phase":"final_answer"},"#,
        r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"After"}],"phase":"final_answer"},"#,
        r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Go on"}]}"#,
        r#"],"#,
    );
    let expected = expected_unusual_body(r#"{"type":"response.create","model":"gpt-5.6","#, input);
    assert_body(&ws_body(unusual_request()).await, &expected);
}

/// The second request on one WebSocket connection chains to the first
/// response and sends only what the server does not hold yet.
#[tokio::test]
async fn ws_client_sends_only_the_new_input_on_a_chained_request() {
    let (url, frames) = ws_server().await;
    let mut client = OpenAIResponsesWsClient::new("sk-test".into(), MODEL.into(), url)
        .with_custom_config(reasoning_config());
    // Long enough that the second request keeps the cache markers in place
    // (they move in steps of five messages), which would force a full resend.
    let mut first = ordinary_request();
    first.messages.push(Message::new_assistant("Welcome."));
    first.messages.push(Message::new_user("Next"));
    let response = client
        .send_message(first.clone(), Some(&ignore_chunks()))
        .await
        .unwrap();
    let mut second = first;
    second
        .messages
        .push(Message::new_assistant_content(response.content));
    second.messages.push(Message::new_user("More"));
    client
        .send_message(second, Some(&ignore_chunks()))
        .await
        .unwrap();

    let expected = format!(
        "{}{}{}",
        r#"{"type":"response.create","model":"gpt-5.6","previous_response_id":"resp_9","#,
        r#""input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"More"}]}],"#,
        ORDINARY_TAIL.replace(
            "PROMPT_CACHE_KEY",
            &crate::prompt_caching::prompt_cache_key("session-1")
        ),
    );
    let frames = frames.lock().unwrap();
    assert_eq!(frames.len(), 2);
    assert_body(&frames[1], &expected);
}
