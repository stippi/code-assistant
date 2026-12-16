//! The events of a streamed response, reduced to its content: the same for
//! the SSE lines of the HTTP client and the frames of the WebSocket client.

use super::output::{
    IncompleteDetails, OutputItem, ResponsesUsage, convert_output, output_refusal, refusal_error,
    stop_reason,
};
use crate::types::*;
use crate::{CallbackRef, StreamingChunk};
use anyhow::Result;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

/// One event of a streamed response, as an SSE `data:` payload or a
/// WebSocket text frame.
#[derive(Debug, Deserialize)]
pub(crate) struct StreamEvent {
    #[serde(rename = "type")]
    pub(crate) event_type: String,
    #[serde(default)]
    pub(crate) response: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) item: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) delta: Option<String>,
    #[serde(default)]
    pub(crate) item_id: Option<String>,
    #[serde(default)]
    pub(crate) summary_index: Option<u32>,
    /// The full refusal text of a `response.refusal.done` event.
    #[serde(default)]
    pub(crate) refusal: Option<String>,
    /// The error of an `error` event.
    #[serde(default)]
    pub(crate) error: Option<serde_json::Value>,
    /// The HTTP status a WebSocket error frame stands for.
    #[serde(default)]
    pub(crate) status: Option<u16>,
    /// The headers of a WebSocket error frame (`retry-after`).
    #[serde(default)]
    pub(crate) headers: Option<serde_json::Value>,
}

/// What an event meant for the response as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Progress {
    /// More events follow.
    Streaming,
    /// `response.completed`: the response is done.
    Completed,
    /// `response.incomplete`: the response stopped early, see
    /// [`ResponseStream::incomplete_reason`].
    Incomplete,
}

#[derive(Debug, Clone)]
struct FunctionCallInfo {
    name: String,
    call_id: String,
    /// The arguments streamed so far.
    arguments: String,
}

/// State tracking for reasoning during streaming
#[derive(Debug, Default)]
struct ReasoningState {
    /// The summary part being streamed: reasoning item id plus summary index
    /// (one reasoning item can carry several summary parts)
    current_part: Option<(String, Option<u32>)>,
    current_item_content: String,
    completed_items: Vec<ReasoningSummaryItem>,
    /// The id of the reasoning item, kept for its round trip
    reasoning_block_id: Option<String>,
    /// A reasoning item arrived in final form, which carries the summary
    received_completed_reasoning: bool,
    /// The streamed reasoning was closed (announced and kept).
    finished: bool,
}

/// The text of the message being streamed, kept until its item arrives in
/// final form, so a stream that is stopped early keeps it.
#[derive(Debug)]
struct StreamedMessage {
    id: String,
    text: String,
    phase: Option<MessagePhase>,
}

/// The response a stream of events builds up, forwarding its deltas to the
/// callback.
///
/// The transports handle `error` and `response.failed` themselves, since
/// each classifies them in its own way (a WebSocket error frame carries an
/// HTTP status, some codes call for a new connection); the reducer ignores
/// them like any event it does not know.
pub(crate) struct ResponseStream<'a> {
    callback: Option<CallbackRef<'a>>,
    content: Vec<ContentBlock>,
    usage: Usage,
    response_id: Option<String>,
    /// Function calls whose item has not arrived in final form yet.
    active_function_calls: HashMap<String, FunctionCallInfo>,
    /// The ids of the items that arrived in final form.
    done_items: HashSet<String>,
    block_start_times: HashMap<String, SystemTime>,
    reasoning: ReasoningState,
    /// The model's refusal text, when it declined to answer.
    refusal: Option<String>,
    /// Why the response stopped early (`response.incomplete`).
    incomplete_reason: Option<String>,
    /// The terminal event's `status`.
    status: Option<String>,
    /// The callback ended the stream ([`Self::stop`]).
    stopped: bool,
    message: Option<StreamedMessage>,
}

impl<'a> ResponseStream<'a> {
    pub(crate) fn new(callback: Option<CallbackRef<'a>>) -> Self {
        Self {
            callback,
            content: Vec::new(),
            usage: Usage::zero(),
            response_id: None,
            active_function_calls: HashMap::new(),
            done_items: HashSet::new(),
            block_start_times: HashMap::new(),
            reasoning: ReasoningState::default(),
            refusal: None,
            incomplete_reason: None,
            status: None,
            stopped: false,
            message: None,
        }
    }

    fn emit(&self, chunk: StreamingChunk) -> Result<()> {
        match self.callback {
            Some(callback) => callback(&chunk),
            None => Ok(()),
        }
    }

    /// Take one event into the response.
    pub(crate) fn handle(&mut self, event: StreamEvent) -> Result<Progress> {
        match event.event_type.as_str() {
            "response.output_item.added" => {
                if let Some(item) = event.item {
                    self.on_output_item_added(item)?;
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = event.delta {
                    if let Some(message) = &mut self.message
                        && event.item_id.as_ref().is_none_or(|id| *id == message.id)
                    {
                        message.text.push_str(&delta);
                    }
                    self.emit(StreamingChunk::Text(delta))?;
                }
            }
            "response.reasoning_text.delta" => {
                if let Some(delta) = event.delta {
                    self.emit(StreamingChunk::Thinking(delta))?;
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = event.delta {
                    let id = event.item_id.unwrap_or_else(|| "default".to_string());
                    self.on_reasoning_summary_delta((id, event.summary_index), delta)?;
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = event.delta {
                    self.on_function_call_arguments_delta(event.item_id.as_deref(), delta)?;
                }
            }
            "response.output_item.done" => {
                if let Some(item) = event.item {
                    self.on_output_item_done(item)?;
                }
            }
            "response.refusal.done" => {
                if self.refusal.is_none() {
                    self.refusal = event.refusal;
                }
            }
            "response.incomplete" => {
                self.incomplete_reason = IncompleteDetails::reason_in(event.response.as_ref());
                self.status = Some("incomplete".to_string());
                if let Some(usage) = event
                    .response
                    .as_ref()
                    .and_then(ResponsesUsage::in_response)
                {
                    self.usage = usage;
                }
                self.keep_cut_items(event.response.as_ref())?;
                return Ok(Progress::Incomplete);
            }
            "response.completed" => {
                self.status = Some(
                    event
                        .response
                        .as_ref()
                        .and_then(|response| response.get("status"))
                        .and_then(|status| status.as_str())
                        .unwrap_or("completed")
                        .to_string(),
                );
                if let Some(reason) = IncompleteDetails::reason_in(event.response.as_ref()) {
                    self.incomplete_reason = Some(reason);
                }
                if let Some(response) = &event.response {
                    self.response_id = response
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    if let Some(usage) = ResponsesUsage::in_response(response) {
                        self.usage = usage;
                    }
                }
                self.finish()?;
                return Ok(Progress::Completed);
            }
            _ => {}
        }
        Ok(Progress::Streaming)
    }

    /// Close the streamed reasoning: announce its end and keep a summary
    /// whose reasoning item never arrived in final form. Runs at
    /// `response.completed` and `response.incomplete`; call it also when the
    /// stream ends, which may end without either. Closes the reasoning once.
    pub(crate) fn finish(&mut self) -> Result<()> {
        if self.reasoning.finished {
            return Ok(());
        }
        self.reasoning.finished = true;

        if self.reasoning.current_part.take().is_some() {
            self.reasoning
                .completed_items
                .push(ReasoningSummaryItem::SummaryText {
                    text: std::mem::take(&mut self.reasoning.current_item_content),
                });
        }

        if !self.reasoning.completed_items.is_empty() {
            self.emit(StreamingChunk::ReasoningComplete)?;
        }

        if !self.reasoning.completed_items.is_empty()
            && !self.reasoning.received_completed_reasoning
        {
            self.content.push(ContentBlock::RedactedThinking {
                id: self
                    .reasoning
                    .reasoning_block_id
                    .clone()
                    .unwrap_or_else(|| "reasoning_stream".to_string()),
                summary: self.reasoning.completed_items.clone(),
                data: String::new(),
                start_time: None,
                end_time: None,
            });
        }
        Ok(())
    }

    /// End the response where the stream was stopped (the callback returned
    /// [`crate::StopStreaming`]): keep the text of the message being
    /// streamed and close the reasoning, without calling the callback again.
    pub(crate) fn stop(&mut self) {
        self.callback = None;
        self.stopped = true;
        self.keep_open_message();
        // Without a callback, closing the reasoning cannot fail.
        let _ = self.finish();
    }

    /// Keep the text of the message being streamed, if it has any.
    fn keep_open_message(&mut self) {
        if let Some(message) = self.message.take()
            && !message.text.is_empty()
        {
            self.content.push(ContentBlock::Text {
                text: message.text,
                phase: message.phase,
                start_time: self.block_start_times.get(&message.id).copied(),
                end_time: Some(SystemTime::now()),
            });
        }
    }

    /// Keep the items `response.incomplete` cut off: those its output lists
    /// in their partial form, the others as far as they were streamed.
    /// Items that already arrived in final form are not kept again. A
    /// function call keeps its arguments as text when they do not parse.
    fn keep_cut_items(&mut self, response: Option<&serde_json::Value>) -> Result<()> {
        let listed = response
            .and_then(|response| response.get("output"))
            .and_then(|output| output.as_array())
            .cloned()
            .unwrap_or_default();
        for item in listed {
            let done = item
                .get("id")
                .and_then(|id| id.as_str())
                .is_some_and(|id| self.done_items.contains(id));
            // Only the kinds of item a stream makes content of.
            if !done && serde_json::from_value::<OutputItem>(item.clone()).is_ok() {
                self.on_output_item_done(item)?;
            }
        }
        self.finish()?;
        self.keep_open_message();

        let now = SystemTime::now();
        let mut calls: Vec<_> = self.active_function_calls.drain().collect();
        calls.sort_by_key(|(id, _)| self.block_start_times.get(id).copied());
        for (id, call) in calls {
            let input = serde_json::from_str(&call.arguments)
                .unwrap_or(serde_json::Value::String(call.arguments));
            self.content.push(ContentBlock::ToolUse {
                id: call.call_id,
                name: call.name,
                input,
                thought_signature: None,
                start_time: self.block_start_times.get(&id).copied(),
                end_time: Some(now),
            });
        }
        Ok(())
    }

    /// Take an event that arrives after [`Self::stop`]: only the usage the
    /// terminal event carries. True once the response has ended.
    pub(crate) fn drain(&mut self, event: &StreamEvent) -> bool {
        match event.event_type.as_str() {
            "response.completed" | "response.incomplete" => {
                if let Some(usage) = event
                    .response
                    .as_ref()
                    .and_then(ResponsesUsage::in_response)
                {
                    self.usage = usage;
                }
                true
            }
            "response.failed" | "error" => true,
            _ => false,
        }
    }

    /// The refusal to report instead of the streamed content, if any.
    pub(crate) fn refusal(&self) -> Option<ProviderRefusal> {
        refusal_error(
            &self.content,
            self.refusal.clone(),
            self.incomplete_reason.as_deref(),
        )
    }

    /// Why the response stopped early, when it did.
    pub(crate) fn incomplete_reason(&self) -> Option<&str> {
        self.incomplete_reason.as_deref()
    }

    /// The response built so far, and the id the server gave it.
    pub(crate) fn into_response(self) -> (LLMResponse, Option<String>) {
        (
            LLMResponse {
                stop_reason: if self.stopped {
                    Some(StopReason::StoppedByCallback)
                } else {
                    stop_reason(self.status.as_deref(), self.incomplete_reason.as_deref())
                },
                content: self.content,
                usage: self.usage,
                rate_limit_info: None,
            },
            self.response_id,
        )
    }

    fn on_output_item_added(&mut self, item: serde_json::Value) -> Result<()> {
        let Some(item_type) = item.get("type").and_then(|v| v.as_str()) else {
            return Ok(());
        };
        let field = |name: &str| {
            item.get(name)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let item_id = field("id");

        // Record start time for this item
        self.block_start_times
            .insert(item_id.clone(), SystemTime::now());

        if item_type == "function_call" {
            let info = FunctionCallInfo {
                name: field("name"),
                call_id: field("call_id"),
                arguments: String::new(),
            };
            self.active_function_calls.insert(item_id, info);
        } else if item_type == "message" {
            self.message = Some(StreamedMessage {
                id: item_id,
                text: String::new(),
                phase: item
                    .get("phase")
                    .and_then(|phase| serde_json::from_value(phase.clone()).ok()),
            });
        } else if item_type == "reasoning" {
            // Track the reasoning item ID for proper round-trip preservation
            self.reasoning.reasoning_block_id = Some(item_id);
            self.emit(StreamingChunk::ReasoningStarted)?;
        }
        Ok(())
    }

    fn on_reasoning_summary_delta(
        &mut self,
        part: (String, Option<u32>),
        delta: String,
    ) -> Result<()> {
        // A new summary part closes the previous one.
        if self.reasoning.current_part.as_ref() != Some(&part) {
            if self.reasoning.current_part.is_some() {
                self.reasoning
                    .completed_items
                    .push(ReasoningSummaryItem::SummaryText {
                        text: self.reasoning.current_item_content.clone(),
                    });
            }
            self.reasoning.current_part = Some(part);
            self.reasoning.current_item_content.clear();
            self.emit(StreamingChunk::ReasoningSummaryStart)?;
        }

        self.reasoning.current_item_content.push_str(&delta);
        self.emit(StreamingChunk::ReasoningSummaryDelta(delta))
    }

    fn on_function_call_arguments_delta(
        &mut self,
        item_id: Option<&str>,
        delta: String,
    ) -> Result<()> {
        let info = item_id.and_then(|id| self.active_function_calls.get_mut(id));
        let (tool_name, tool_id) = match info {
            Some(info) => {
                info.arguments.push_str(&delta);
                (Some(info.name.clone()), Some(info.call_id.clone()))
            }
            None => (None, None),
        };
        let chunk = StreamingChunk::InputJson {
            content: delta,
            tool_name,
            tool_id,
        };
        self.emit(chunk)
    }

    fn on_output_item_done(&mut self, item: serde_json::Value) -> Result<()> {
        let now = SystemTime::now();
        let item_id = item
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        self.done_items.insert(item_id.clone());
        self.active_function_calls.remove(&item_id);
        if self
            .message
            .as_ref()
            .is_some_and(|message| message.id == item_id)
        {
            self.message = None;
        }
        let output_item: OutputItem = serde_json::from_value(item)?;
        if let Some(refusal) = output_refusal(std::slice::from_ref(&output_item)) {
            self.refusal = Some(refusal);
        }

        let start_time = self.block_start_times.get(&item_id).copied();
        let mut converted = convert_output(vec![output_item]);
        for block in &mut converted {
            if let Some(start) = start_time {
                block.set_timestamps(start, now);
            }
            // The final reasoning item carries the summary; the streamed one
            // is not kept on top.
            if matches!(block, ContentBlock::RedactedThinking { .. }) {
                self.reasoning.received_completed_reasoning = true;
            }
        }
        self.content.extend(converted);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StreamingCallback;

    /// The event of an SSE `data:` line.
    fn event(line: &str) -> StreamEvent {
        serde_json::from_str(line.strip_prefix("data: ").unwrap()).unwrap()
    }

    #[test]
    fn test_summary_parts_of_one_reasoning_item_start_separate_items() {
        // One reasoning item can stream several summary parts. They share the
        // item_id and differ only in summary_index; each must start a new
        // summary item, otherwise the parts run together in the UI.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        let callback: StreamingCallback = Box::new(move |chunk| {
            match chunk {
                StreamingChunk::ReasoningSummaryStart => {
                    seen_cb.lock().unwrap().push("<start>".to_string())
                }
                StreamingChunk::ReasoningSummaryDelta(delta) => {
                    seen_cb.lock().unwrap().push(delta.clone())
                }
                _ => {}
            }
            Ok(())
        });

        {
            let mut stream = ResponseStream::new(Some(&callback));
            for line in [
                r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":"**A**"}"#,
                r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":" one"}"#,
                r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":1,"delta":"**B**"}"#,
                r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"rs_2","summary_index":0,"delta":"**C**"}"#,
            ] {
                stream.handle(event(line)).unwrap();
            }
        }

        assert_eq!(
            *seen.lock().unwrap(),
            [
                "<start>", "**A**", " one", "<start>", "**B**", "<start>", "**C**"
            ]
        );
    }

    #[test]
    fn test_reasoning_item_added_signals_reasoning_started() {
        // The reasoning item arrives long before any summary text (often
        // there is none); announcing it lets the UI tell a thinking model
        // from a request that hangs.
        let started = std::sync::Arc::new(std::sync::Mutex::new(0));
        let started_cb = started.clone();
        let callback: StreamingCallback = Box::new(move |chunk| {
            if matches!(chunk, StreamingChunk::ReasoningStarted) {
                *started_cb.lock().unwrap() += 1;
            }
            Ok(())
        });

        {
            let mut stream = ResponseStream::new(Some(&callback));
            stream.handle(event(r#"data: {"type":"response.output_item.added","item":{"type":"reasoning","id":"rs_1","summary":[]}}"#))
                .unwrap();
            stream.handle(event(r#"data: {"type":"response.output_item.added","item":{"type":"message","id":"msg_1"}}"#))
                .unwrap();
        }

        assert_eq!(*started.lock().unwrap(), 1);
    }
}
