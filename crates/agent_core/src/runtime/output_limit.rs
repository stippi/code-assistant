//! Answers cut off at a token limit (`llm::StopReason::is_cut_off`).
//!
//! The provider stops generating in the middle of whatever the model was
//! writing, so only the last part of such an answer is incomplete. When
//! that last part is a tool call, its arguments may be partial, and a
//! client may even hand over the input the call started with (Anthropic
//! keeps the block's initial `{}` when the partial JSON does not parse;
//! Chat Completions streams keep the last arguments that parsed). Whether
//! the input looks complete therefore proves nothing, and the call is never
//! run: running a `write_file` or `execute_command` with part of its input
//! does damage that a repeated call does not. A call that happened to end
//! exactly at the limit costs one round trip.

use crate::dialect::ToolDialect;
use crate::types::ToolRequest;
use llm::{ContentBlock, LLMResponse};
use tools_core::ToolRegistry;

/// The id of the tool call `response` ends with, when the provider cut the
/// answer off at a token limit. `requests` are the calls the dialect
/// extracted from `response` for request `request_id`.
///
/// Native tool calls: the last content block is the call. Text dialects:
/// the last content block is text whose last tool block reaches its end,
/// closed or not (what follows it is only whitespace).
pub(super) fn cut_off_tool_call(
    response: &LLMResponse,
    requests: &[ToolRequest],
    request_id: u64,
    dialect: &dyn ToolDialect,
    registry: &ToolRegistry,
) -> Option<String> {
    if !response.stop_reason.as_ref()?.is_cut_off() {
        return None;
    }
    let last_request = requests.last()?;
    match response.content.last()? {
        ContentBlock::ToolUse { id, .. } => (*id == last_request.id).then(|| id.clone()),
        ContentBlock::Text { text, .. } if !dialect.uses_native_tools() => {
            // Offsets are local to the text block they were parsed from, so
            // parse the last block alone to see where its last call ends.
            // The stop reason goes along: a dialect may read a block left
            // open differently in an answer that was cut off.
            let alone = LLMResponse {
                content: vec![ContentBlock::new_text(text.clone())],
                stop_reason: response.stop_reason.clone(),
                ..Default::default()
            };
            let (in_block, _) = dialect
                .extract_requests(&alone, request_id, 0, registry)
                .ok()?;
            let last_in_block = in_block.last()?;
            let reaches_end = last_in_block
                .end_offset
                .and_then(|end| text.get(end..))
                .is_some_and(|rest| rest.trim().is_empty());
            (reaches_end && last_in_block.id == last_request.id).then(|| last_request.id.clone())
        }
        _ => None,
    }
}

/// The result a cut-off tool call is recorded with (after "Tool execution
/// has not started."). `limit` names the limit, e.g. "the output limit".
pub(super) fn cut_off_tool_call_notice(limit: &str) -> String {
    format!(
        "Your response reached {limit} while you were writing this tool call, so its input \
         may be incomplete; it was not run. Send the call again in a shorter form, for \
         example split a large file write into several smaller edits."
    )
}
