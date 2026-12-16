//! What both Responses clients put on the wire and make of what comes back.
//!
//! The request is the provider's prompt-cache key: a byte that differs from
//! the previous request invalidates the cached prefix behind it. These tests
//! pin the exact bodies for a history with every block kind an ordinary
//! session holds, and check that the HTTP and the WebSocket client send the
//! same body and build the same response from the same events.
//!
//! The bytes depend on serde_json's `preserve_order` feature, which the
//! workspace turns on (`code_assistant_core`) but a build of this crate alone
//! does not: with it, keys keep the order the clients write them in, which is
//! what the app sends; without it, maps sort their keys. The expected bodies
//! are written in the app's order and compared byte for byte when the
//! feature is on, as JSON values otherwise.

use crate::types::*;
use crate::{
    LLMProvider, OpenAIResponsesClient, OpenAIResponsesWsClient, StreamingCallback, StreamingChunk,
};
use axum::{Router, routing::post};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::Message as WsMessage;

/// Whether serde_json keeps the insertion order of object keys.
fn preserves_key_order() -> bool {
    let object = json!({"b": 0, "a": 0});
    object
        .as_object()
        .unwrap()
        .keys()
        .next()
        .map(String::as_str)
        == Some("b")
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

/// An SSE endpoint that answers every request with `events` and keeps the
/// raw request bodies.
async fn sse_server(events: Vec<serde_json::Value>) -> (String, Arc<Mutex<Vec<String>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let recorded = bodies.clone();
    let events = Arc::new(events);
    let app = Router::new().route(
        "/*path",
        post(move |body: String| {
            let recorded = recorded.clone();
            let events = events.clone();
            async move {
                recorded.lock().unwrap().push(body);
                let sse: String = events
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

/// A WebSocket endpoint that answers every `response.create` with `events`
/// and keeps the raw request frames.
async fn ws_server(events: Vec<serde_json::Value>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let frames = Arc::new(Mutex::new(Vec::new()));
    let recorded = frames.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let recorded = recorded.clone();
            let events = events.clone();
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                while let Some(Ok(message)) = ws.next().await {
                    let WsMessage::Text(text) = message else {
                        continue;
                    };
                    recorded.lock().unwrap().push(text.to_string());
                    for event in &events {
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
    let (url, bodies) = sse_server(answer_events()).await;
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
    let (url, frames) = ws_server(answer_events()).await;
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

/// Blocks a Responses session rarely holds: visible reasoning (from a
/// reasoning item without encrypted content, or from another provider after
/// the session's model vanished), reasoning without encrypted content, and
/// an image in an assistant message.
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

/// Visible reasoning is not replayed as text the model said, reasoning
/// without encrypted content cannot be resent (with `store: false` the API
/// cannot look it up by its id), and an assistant message takes no
/// `input_image`. Each still separates the text around it.
const UNUSUAL_INPUT: &str = concat!(
    r#""input":["#,
    r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Hi"}]},"#,
    r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Before"}],"phase":"final_answer"},"#,
    r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"After"}],"phase":"final_answer"},"#,
    r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Go on"}]}"#,
    r#"],"#,
);

const UNUSUAL_TAIL: &str = concat!(
    r#""parallel_tool_calls":false,"store":false,"stream":true,"#,
    r#""prompt_cache_key":"PROMPT_CACHE_KEY","#,
    r#""reasoning":{"effort":"medium","summary":"auto"},"include":["reasoning.encrypted_content"]}"#,
);

fn expected_unusual_body(opening: &str) -> String {
    let key = crate::prompt_caching::prompt_cache_key("session-1");
    format!(
        "{opening}{UNUSUAL_INPUT}{}",
        UNUSUAL_TAIL.replace("PROMPT_CACHE_KEY", &key)
    )
}

#[tokio::test]
async fn http_client_leaves_out_what_cannot_be_resent() {
    let expected = expected_unusual_body(r#"{"model":"gpt-5.6","#);
    assert_body(&http_body(unusual_request()).await, &expected);
}

#[tokio::test]
async fn ws_client_leaves_out_what_cannot_be_resent() {
    let expected = expected_unusual_body(r#"{"type":"response.create","model":"gpt-5.6","#);
    assert_body(&ws_body(unusual_request()).await, &expected);
}

/// The second request on one WebSocket connection chains to the first
/// response and sends only what the server does not hold yet.
#[tokio::test]
async fn ws_client_sends_only_the_new_input_on_a_chained_request() {
    let (url, frames) = ws_server(answer_events()).await;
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

// ---------------------------------------------------------------------------
// What both clients make of a streamed response
// ---------------------------------------------------------------------------

/// A callback keeping every chunk it sees.
fn collecting_callback() -> (StreamingCallback, Arc<Mutex<Vec<StreamingChunk>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let callback: StreamingCallback = Box::new({
        let seen = seen.clone();
        move |chunk: &StreamingChunk| {
            seen.lock().unwrap().push(chunk.clone());
            Ok(())
        }
    });
    (callback, seen)
}

/// The response and the chunks the HTTP client makes of `events`.
async fn http_response(
    events: Vec<serde_json::Value>,
) -> anyhow::Result<(LLMResponse, Vec<StreamingChunk>)> {
    let (url, _) = sse_server(events).await;
    let mut client = OpenAIResponsesClient::new("sk-test".into(), MODEL.into(), url);
    let (callback, seen) = collecting_callback();
    let response = client
        .send_message(Message::new_user("Hi").into_request(), Some(&callback))
        .await?;
    let chunks = seen.lock().unwrap().clone();
    Ok((response, chunks))
}

/// The response and the chunks the WebSocket client makes of `events`;
/// without `callback`, no chunks.
async fn ws_response(
    events: Vec<serde_json::Value>,
    callback: bool,
) -> anyhow::Result<(LLMResponse, Vec<StreamingChunk>)> {
    let (url, _) = ws_server(events).await;
    let mut client = OpenAIResponsesWsClient::new("sk-test".into(), MODEL.into(), url);
    let (chunk_callback, seen) = collecting_callback();
    let response = client
        .send_message(
            Message::new_user("Hi").into_request(),
            callback.then_some(&chunk_callback),
        )
        .await?;
    let chunks = seen.lock().unwrap().clone();
    Ok((response, chunks))
}

trait IntoRequest {
    fn into_request(self) -> LLMRequest;
}

impl IntoRequest for Message {
    fn into_request(self) -> LLMRequest {
        LLMRequest {
            messages: vec![self],
            ..LLMRequest::default()
        }
    }
}

fn without_timestamps(content: &[ContentBlock]) -> Vec<ContentBlock> {
    content
        .iter()
        .cloned()
        .map(|mut block| {
            match &mut block {
                ContentBlock::Thinking {
                    start_time,
                    end_time,
                    ..
                }
                | ContentBlock::RedactedThinking {
                    start_time,
                    end_time,
                    ..
                }
                | ContentBlock::Text {
                    start_time,
                    end_time,
                    ..
                }
                | ContentBlock::Image {
                    start_time,
                    end_time,
                    ..
                }
                | ContentBlock::ToolUse {
                    start_time,
                    end_time,
                    ..
                }
                | ContentBlock::ToolResult {
                    start_time,
                    end_time,
                    ..
                }
                | ContentBlock::ServerToolUse {
                    start_time,
                    end_time,
                    ..
                }
                | ContentBlock::ServerToolResult {
                    start_time,
                    end_time,
                    ..
                } => {
                    *start_time = None;
                    *end_time = None;
                }
            }
            block
        })
        .collect()
}

fn created() -> serde_json::Value {
    json!({"type": "response.created", "response": {"id": "resp_1"}})
}

fn completed() -> serde_json::Value {
    json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed",
        "output": [], "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}})
}

fn text_message(id: &str, text: &str) -> Vec<serde_json::Value> {
    vec![
        json!({"type": "response.output_item.added",
            "item": {"type": "message", "id": id, "role": "assistant", "content": []}}),
        json!({"type": "response.output_text.delta", "item_id": id, "delta": text}),
        json!({"type": "response.output_item.done",
            "item": {"type": "message", "id": id, "role": "assistant",
                "content": [{"type": "output_text", "text": text}]}}),
    ]
}

/// A reasoning item without encrypted content (the request did not ask for
/// it, or the backend does not send it): its summary and its visible text.
fn unencrypted_reasoning() -> Vec<serde_json::Value> {
    vec![
        json!({"type": "response.output_item.added",
            "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        json!({"type": "response.reasoning_summary_text.delta",
            "item_id": "rs_1", "summary_index": 0, "delta": "Sum"}),
        json!({"type": "response.reasoning_text.delta", "item_id": "rs_1", "delta": "Ra"}),
        json!({"type": "response.reasoning_text.delta", "item_id": "rs_1", "delta": "w"}),
        json!({"type": "response.output_item.done",
            "item": {"type": "reasoning", "id": "rs_1",
                "summary": [{"type": "summary_text", "text": "Sum"}],
                "content": [{"type": "reasoning_text", "text": "Ra"},
                    {"type": "reasoning_text", "text": "w"}]}}),
    ]
}

fn events(parts: Vec<Vec<serde_json::Value>>) -> Vec<serde_json::Value> {
    let mut events = vec![created()];
    events.extend(parts.into_iter().flatten());
    events.push(completed());
    events
}

/// Reasoning without encrypted content keeps both its summary (as reasoning
/// without encrypted content, which the next request leaves out) and its
/// visible text, once each.
#[tokio::test]
async fn reasoning_without_encrypted_content_keeps_summary_and_text() {
    let events = events(vec![unencrypted_reasoning(), text_message("msg_1", "Hi")]);
    let expected = vec![
        ContentBlock::new_redacted_thinking("rs_1", vec!["Sum"], ""),
        ContentBlock::new_thinking("Raw", ""),
        ContentBlock::new_text("Hi"),
    ];
    let (http, _) = http_response(events.clone()).await.unwrap();
    assert_eq!(without_timestamps(&http.content), expected);
    let (ws, _) = ws_response(events.clone(), true).await.unwrap();
    assert_eq!(without_timestamps(&ws.content), expected);
    let (ws, _) = ws_response(events, false).await.unwrap();
    assert_eq!(without_timestamps(&ws.content), expected);
}

/// Arguments that are not JSON stay what the model sent, so the tool's
/// error and the next request show it the text it wrote.
#[tokio::test]
async fn unparsable_function_arguments_stay_as_sent() {
    let call = vec![
        json!({"type": "response.output_item.added",
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                "name": "read_files", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta",
            "item_id": "fc_1", "delta": "{\"paths\": [\"a"}),
        json!({"type": "response.output_item.done",
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                "name": "read_files", "arguments": "{\"paths\": [\"a"}}),
    ];
    let expected = vec![ContentBlock::new_tool_use(
        "call_1",
        "read_files",
        serde_json::Value::String("{\"paths\": [\"a".into()),
    )];
    let (http, _) = http_response(events(vec![call.clone()])).await.unwrap();
    assert_eq!(without_timestamps(&http.content), expected);
    let (ws, _) = ws_response(events(vec![call]), true).await.unwrap();
    assert_eq!(without_timestamps(&ws.content), expected);
}

/// A summary streamed for a reasoning item whose final form never arrives
/// is kept once, also without a callback, and its end is announced once.
#[tokio::test]
async fn a_streamed_summary_is_kept_and_completed_once() {
    let events = events(vec![
        vec![
            json!({"type": "response.output_item.added",
                "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
            json!({"type": "response.reasoning_summary_text.delta",
                "item_id": "rs_1", "summary_index": 0, "delta": "Sum"}),
        ],
        text_message("msg_1", "Hi"),
    ]);
    let expected = vec![
        ContentBlock::new_text("Hi"),
        ContentBlock::new_redacted_thinking("rs_1", vec!["Sum"], ""),
    ];
    let completions = |chunks: &[StreamingChunk]| {
        chunks
            .iter()
            .filter(|c| matches!(c, StreamingChunk::ReasoningComplete))
            .count()
    };

    let (http, chunks) = http_response(events.clone()).await.unwrap();
    assert_eq!(without_timestamps(&http.content), expected);
    assert_eq!(completions(&chunks), 1);
    let (ws, chunks) = ws_response(events.clone(), true).await.unwrap();
    assert_eq!(without_timestamps(&ws.content), expected);
    assert_eq!(completions(&chunks), 1);
    let (ws, _) = ws_response(events, false).await.unwrap();
    assert_eq!(without_timestamps(&ws.content), expected);
}

// ---------------------------------------------------------------------------
// Both clients alike
// ---------------------------------------------------------------------------

/// A request body without the WebSocket envelope's `type`, rendered again so
/// key order still counts where it is kept.
fn without_envelope(body: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(body).unwrap();
    let serde_json::Value::Object(fields) = value else {
        panic!("a request body is an object");
    };
    let fields: serde_json::Map<String, serde_json::Value> = fields
        .into_iter()
        .filter(|(key, _)| key != "type")
        .collect();
    serde_json::Value::Object(fields).to_string()
}

#[tokio::test]
async fn both_clients_send_the_same_body() {
    for request in [ordinary_request(), unusual_request()] {
        let http = http_body(request.clone()).await;
        let ws = ws_body(request).await;
        assert_eq!(without_envelope(&http), without_envelope(&ws));
    }
}

/// A response with every kind of output: reasoning with a summary in two
/// parts, a preamble, a tool call streamed in pieces, and usage.
fn rich_answer() -> Vec<serde_json::Value> {
    events(vec![
        vec![
            json!({"type": "response.output_item.added",
                "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
            json!({"type": "response.reasoning_summary_text.delta",
                "item_id": "rs_1", "summary_index": 0, "delta": "**Plan**"}),
            json!({"type": "response.reasoning_summary_text.delta",
                "item_id": "rs_1", "summary_index": 1, "delta": "**Read**"}),
            json!({"type": "response.output_item.done",
                "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "enc_1",
                    "summary": [{"type": "summary_text", "text": "**Plan**"},
                        {"type": "summary_text", "text": "**Read**"}]}}),
            json!({"type": "response.output_item.added",
                "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": [],
                    "phase": "commentary"}}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Let me "}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "look."}),
            json!({"type": "response.output_item.done",
                "item": {"type": "message", "id": "msg_1", "role": "assistant",
                    "phase": "commentary",
                    "content": [{"type": "output_text", "text": "Let me look."}]}}),
            json!({"type": "response.output_item.added",
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                    "name": "read_files", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta",
                "item_id": "fc_1", "delta": "{\"paths\":"}),
            json!({"type": "response.function_call_arguments.delta",
                "item_id": "fc_1", "delta": "[\"a.rs\"]}"}),
            json!({"type": "response.output_item.done",
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                    "name": "read_files", "arguments": "{\"paths\":[\"a.rs\"]}"}}),
        ],
        unencrypted_reasoning(),
    ])
}

#[tokio::test]
async fn both_clients_make_the_same_response_of_the_same_events() {
    let (http, http_chunks) = http_response(rich_answer()).await.unwrap();
    let (ws, ws_chunks) = ws_response(rich_answer(), true).await.unwrap();

    let expected = vec![
        ContentBlock::new_redacted_thinking("rs_1", vec!["**Plan**", "**Read**"], "enc_1"),
        ContentBlock::new_text("Let me look.").with_phase(Some(MessagePhase::Commentary)),
        ContentBlock::new_tool_use("call_1", "read_files", json!({"paths": ["a.rs"]})),
        ContentBlock::new_redacted_thinking("rs_1", vec!["Sum"], ""),
        ContentBlock::new_thinking("Raw", ""),
    ];
    assert_eq!(without_timestamps(&http.content), expected);
    assert_eq!(without_timestamps(&ws.content), expected);
    assert_eq!(http.usage, ws.usage);
    assert_eq!(http.usage.output_tokens, 5);
    assert!(http_chunks.len() > 10, "{http_chunks:?}");
    assert_eq!(format!("{http_chunks:?}"), format!("{ws_chunks:?}"));
}

/// Stopped by the callback, the WebSocket client keeps the text so far,
/// reads on to the usage, and does not chain the next request to the
/// response, part of which the history does not have.
#[tokio::test]
async fn ws_client_stops_where_the_callback_says() {
    let events = vec![
        created(),
        json!({"type": "response.output_item.added",
            "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": [],
                "phase": "commentary"}}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Hello STOP"}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": " refused"}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": " never"}),
        json!({"type": "response.output_item.done",
            "item": {"type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "output_text", "text": "Hello STOP refused never"}]}}),
        completed(),
    ];
    let (url, frames) = ws_server(events).await;
    let mut client = OpenAIResponsesWsClient::new("sk-test".into(), MODEL.into(), url);
    let (callback, (seen, after)) = super::stopping_callback();
    let response = client
        .send_message(Message::new_user("Hi").into_request(), Some(&callback))
        .await
        .unwrap();
    super::assert_nothing_forwarded_after_the_stop(&after.lock().unwrap(), "websocket");
    assert_eq!(
        (response.usage.input_tokens, response.usage.output_tokens),
        (10, 5)
    );
    assert_eq!(
        without_timestamps(&response.content),
        vec![
            ContentBlock::new_text("Hello STOP refused").with_phase(Some(MessagePhase::Commentary))
        ]
    );
    assert_eq!(*seen.lock().unwrap(), "Hello STOP");

    let (callback, _) = collecting_callback();
    client
        .send_message(Message::new_user("Go on").into_request(), Some(&callback))
        .await
        .unwrap();
    let frames = frames.lock().unwrap();
    assert_eq!(frames.len(), 2);
    assert!(!frames[1].contains("previous_response_id"), "{}", frames[1]);
}

/// The terminal event of a response cut off at the output limit, with the
/// partial items the server lists in its output.
fn incomplete(output: Vec<serde_json::Value>) -> serde_json::Value {
    json!({"type": "response.incomplete", "response": {"id": "resp_1", "status": "incomplete",
        "incomplete_details": {"reason": "max_output_tokens"}, "output": output,
        "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}})
}

const CUT_ARGUMENTS: &str = r#"{"path": "a.txt", "content": "hel"#;

fn cut_call_started() -> Vec<serde_json::Value> {
    vec![
        json!({"type": "response.output_item.added",
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                "name": "write_file", "arguments": "", "status": "in_progress"}}),
        json!({"type": "response.function_call_arguments.delta",
            "item_id": "fc_1", "delta": r#"{"path": "a.txt", "#}),
        json!({"type": "response.function_call_arguments.delta",
            "item_id": "fc_1", "delta": r#""content": "hel"#}),
    ]
}

fn cut_call_item() -> serde_json::Value {
    json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
        "name": "write_file", "arguments": CUT_ARGUMENTS, "status": "incomplete"})
}

/// What a response that ends at the limit while the model writes `ending`
/// holds, through both transports.
async fn cut_off_responses(ending: Vec<serde_json::Value>) -> Vec<LLMResponse> {
    let mut events = vec![created()];
    events.extend(unencrypted_reasoning());
    events.extend(ending);
    let (http, _) = http_response(events.clone()).await.unwrap();
    let (ws, _) = ws_response(events.clone(), true).await.unwrap();
    let (ws_quiet, _) = ws_response(events, false).await.unwrap();
    vec![http, ws, ws_quiet]
}

fn assert_cut_off(responses: &[LLMResponse], last: ContentBlock) {
    let expected = vec![
        ContentBlock::new_redacted_thinking("rs_1", vec!["Sum"], ""),
        ContentBlock::new_thinking("Raw", ""),
        last,
    ];
    for response in responses {
        assert_eq!(without_timestamps(&response.content), expected);
        assert_eq!(response.stop_reason, Some(StopReason::OutputLimit));
    }
}

fn cut_tool_use() -> ContentBlock {
    ContentBlock::new_tool_use(
        "call_1",
        "write_file",
        serde_json::Value::String(CUT_ARGUMENTS.into()),
    )
}

/// A function call whose item never arrives in final form keeps the
/// arguments streamed so far, so the loop can tell the model its call was
/// cut instead of losing it.
#[tokio::test]
async fn a_function_call_open_at_the_limit_keeps_its_streamed_arguments() {
    let mut ending = cut_call_started();
    ending.push(incomplete(vec![]));
    assert_cut_off(&cut_off_responses(ending).await, cut_tool_use());
}

/// A partial function call listed in the output of `response.incomplete`
/// is taken from there, once.
#[tokio::test]
async fn a_function_call_listed_at_the_limit_is_kept_once() {
    let mut ending = cut_call_started();
    ending.push(incomplete(vec![cut_call_item()]));
    assert_cut_off(&cut_off_responses(ending).await, cut_tool_use());
}

/// A function call closed as incomplete is kept once, also when
/// `response.incomplete` lists it again.
#[tokio::test]
async fn a_function_call_closed_as_incomplete_is_kept_once() {
    let mut ending = cut_call_started();
    ending.push(json!({"type": "response.output_item.done", "item": cut_call_item()}));
    ending.push(incomplete(vec![cut_call_item()]));
    assert_cut_off(&cut_off_responses(ending).await, cut_tool_use());
}

fn cut_message_started() -> Vec<serde_json::Value> {
    vec![
        json!({"type": "response.output_item.added",
            "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": [],
                "status": "in_progress"}}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "The answer "}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "is"}),
    ]
}

fn cut_message_item() -> serde_json::Value {
    json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "incomplete",
        "content": [{"type": "output_text", "text": "The answer is"}]})
}

/// A message open at the limit keeps the text streamed so far, once,
/// whether the server sends nothing more, lists it in the output of
/// `response.incomplete`, or closes it as incomplete first.
#[tokio::test]
async fn a_message_open_at_the_limit_keeps_its_streamed_text() {
    let endings = [
        vec![incomplete(vec![])],
        vec![incomplete(vec![cut_message_item()])],
        vec![
            json!({"type": "response.output_item.done", "item": cut_message_item()}),
            incomplete(vec![cut_message_item()]),
        ],
    ];
    for end in endings {
        let mut ending = cut_message_started();
        ending.extend(end);
        assert_cut_off(
            &cut_off_responses(ending).await,
            ContentBlock::new_text("The answer is"),
        );
    }
}
