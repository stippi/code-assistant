//! Display fragments every stream processor makes the same way, whatever
//! its tool syntax: notices, thinking and reasoning the provider marks
//! itself, hidden tools, and stored messages apart from the text of their
//! answers. A processor ([`StreamProcessorTrait`]) adds the parsing of its
//! syntax.
//!
//! [`StreamProcessorTrait`]: crate::ui::StreamProcessorTrait

use crate::ui::{AgentUi, DisplayFragment, HiddenTools};
use llm::{
    ContentBlock, Message, MessageContent, MessageRole, ReasoningSummaryItem, StreamingChunk,
};

/// Pass a rate limit or retry notice on to `ui`. False for every other
/// chunk.
pub fn forward_notice(ui: &dyn AgentUi, chunk: &StreamingChunk) -> bool {
    match chunk {
        StreamingChunk::RateLimit { seconds_remaining } => ui.notify_rate_limit(*seconds_remaining),
        StreamingChunk::RateLimitClear => ui.clear_rate_limit(),
        StreamingChunk::Retrying {
            reason,
            attempt,
            max_attempts,
        } => ui.notify_retrying(reason, *attempt, *max_attempts),
        _ => return false,
    }
    true
}

/// The fragment for a chunk of thinking or reasoning the provider marks
/// itself (no syntax to parse). `None` for every other chunk.
pub fn reasoning_fragment(chunk: &StreamingChunk) -> Option<DisplayFragment> {
    match chunk {
        StreamingChunk::Thinking(text) => Some(DisplayFragment::thinking_text(text.clone())),
        StreamingChunk::ReasoningStarted => Some(DisplayFragment::ReasoningStarted),
        StreamingChunk::ReasoningSummaryStart => Some(DisplayFragment::ReasoningSummaryStart),
        StreamingChunk::ReasoningSummaryDelta(delta) => {
            Some(DisplayFragment::ReasoningSummaryDelta(delta.clone()))
        }
        StreamingChunk::ReasoningComplete => Some(DisplayFragment::ReasoningComplete {
            duration_seconds: None,
        }),
        _ => None,
    }
}

/// Leaves the invocations of hidden tools out of a fragment sequence: their
/// name and parameters are dropped, their end becomes
/// [`DisplayFragment::HiddenToolCompleted`] (the UI may need a paragraph
/// break there).
pub struct HiddenToolFilter {
    hidden_tools: HiddenTools,
    in_hidden_tool: bool,
}

impl HiddenToolFilter {
    pub fn new(hidden_tools: HiddenTools) -> Self {
        Self {
            hidden_tools,
            in_hidden_tool: false,
        }
    }

    /// The fragment to show in place of `fragment`, if any.
    pub fn apply(&mut self, fragment: DisplayFragment) -> Option<DisplayFragment> {
        match fragment {
            DisplayFragment::ToolName { ref name, .. } => {
                self.in_hidden_tool = (self.hidden_tools)(name);
                (!self.in_hidden_tool).then_some(fragment)
            }
            DisplayFragment::ToolParameter { .. } if self.in_hidden_tool => None,
            DisplayFragment::ToolEnd { .. } if self.in_hidden_tool => {
                self.in_hidden_tool = false;
                Some(DisplayFragment::HiddenToolCompleted)
            }
            fragment => Some(fragment),
        }
    }
}

/// What a [`TextSegment`] does with the whitespace it starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeadingWhitespace {
    Keep,
    /// Drop one newline, e.g. the one that ends the line of a tag
    DropNewline,
    DropAll,
}

/// The text of one segment of an answer (say, between two tags) as it
/// streams in. Whitespace at its end waits for what follows: more text
/// shows it, the end of the segment drops it. So what is shown does not
/// depend on where the chunks of the stream were cut.
#[derive(Debug)]
pub struct TextSegment {
    held: String,
    /// How to treat leading whitespace, until the segment shows something
    leading: Option<LeadingWhitespace>,
}

impl TextSegment {
    pub fn new(leading: LeadingWhitespace) -> Self {
        Self {
            held: String::new(),
            leading: Some(leading),
        }
    }

    /// The part of the segment to show now that `text` arrived.
    pub fn push(&mut self, text: &str) -> Option<String> {
        self.held.push_str(text);
        let body_len = self.held.trim_end().len();
        if body_len == 0 {
            return None;
        }
        let mut shown: String = self.held.drain(..body_len).collect();
        match self.leading.take() {
            Some(LeadingWhitespace::DropNewline) if shown.starts_with('\n') => {
                shown.remove(0);
            }
            Some(LeadingWhitespace::DropAll) => shown = shown.trim_start().to_string(),
            _ => {}
        }
        Some(shown)
    }
}

/// The fragments that show a stored `message`. `answer_text` turns the text
/// of one block of an assistant message into fragments, as the stream
/// processor of the tool syntax showed it while it streamed (tool blocks
/// of hidden tools included: they are left out here). Messages the user
/// wrote show their text as typed, then their images.
pub fn message_fragments(
    message: &Message,
    hidden_tools: &HiddenTools,
    mut answer_text: impl FnMut(&str) -> Vec<DisplayFragment>,
) -> Vec<DisplayFragment> {
    if message.role == MessageRole::User {
        return user_message_fragments(message);
    }
    let mut hidden = HiddenToolFilter::new(hidden_tools.clone());
    let blocks = match &message.content {
        MessageContent::Text(text) => {
            return answer_text(text)
                .into_iter()
                .filter_map(|fragment| hidden.apply(fragment))
                .collect();
        }
        MessageContent::Structured(blocks) => blocks,
    };
    let mut fragments = Vec::new();
    for block in blocks {
        let duration_seconds = block.duration().map(|d| d.as_secs_f64());
        match block {
            ContentBlock::Thinking { thinking, .. } => {
                fragments.push(DisplayFragment::ThinkingText {
                    text: thinking.clone(),
                    duration_seconds,
                });
            }
            ContentBlock::Text { text, .. } => fragments.extend(
                answer_text(text)
                    .into_iter()
                    .filter_map(|fragment| hidden.apply(fragment)),
            ),
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                let invocation = std::iter::once(DisplayFragment::ToolName {
                    name: name.clone(),
                    id: id.clone(),
                    duration_seconds,
                })
                .chain(tool_parameters(id, input))
                .chain(std::iter::once(DisplayFragment::ToolEnd { id: id.clone() }));
                fragments.extend(invocation.filter_map(|fragment| hidden.apply(fragment)));
            }
            ContentBlock::RedactedThinking { summary, .. } => {
                // The fragments the reasoning summary streamed as
                for item in summary {
                    let ReasoningSummaryItem::SummaryText { text } = item;
                    fragments.push(DisplayFragment::ReasoningSummaryStart);
                    fragments.push(DisplayFragment::ReasoningSummaryDelta(text.clone()));
                }
                if !summary.is_empty() {
                    fragments.push(DisplayFragment::ReasoningComplete { duration_seconds });
                }
            }
            ContentBlock::Image {
                media_type, data, ..
            } => fragments.push(DisplayFragment::Image {
                media_type: media_type.clone(),
                data: data.clone(),
            }),
            // Results belong to the user's side; tools the provider ran
            // itself (tool search) are not shown, neither while streaming.
            ContentBlock::ToolResult { .. }
            | ContentBlock::ServerToolUse { .. }
            | ContentBlock::ServerToolResult { .. } => {}
        }
    }
    fragments
}

/// A user message: its text as typed (blocks, e.g. queued messages, stay
/// separate paragraphs), then its images.
fn user_message_fragments(message: &Message) -> Vec<DisplayFragment> {
    let (text, images) = match &message.content {
        MessageContent::Text(text) => (text.clone(), Vec::new()),
        MessageContent::Structured(blocks) => (
            blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
            DisplayFragment::images(blocks),
        ),
    };
    let mut fragments = Vec::new();
    if !text.trim().is_empty() {
        fragments.push(DisplayFragment::PlainText(text));
    }
    fragments.extend(images);
    fragments
}

/// The parameters of a tool call's `input`: strings as they are, other
/// values as JSON. Input that is no object (arguments that did not parse)
/// has none.
fn tool_parameters<'a>(
    tool_id: &'a str,
    input: &'a serde_json::Value,
) -> impl Iterator<Item = DisplayFragment> + 'a {
    input
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| DisplayFragment::ToolParameter {
            name: key.clone(),
            value: match value {
                serde_json::Value::String(text) => text.clone(),
                value => value.to_string(),
            },
            tool_id: tool_id.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn hidden(name: &'static str) -> HiddenTools {
        Arc::new(move |tool: &str| tool == name)
    }

    /// The text a segment shows when `text` streams in as `chunks`.
    fn segment_shows(leading: LeadingWhitespace, chunks: &[&str]) -> String {
        let mut segment = TextSegment::new(leading);
        chunks
            .iter()
            .filter_map(|chunk| segment.push(chunk))
            .collect()
    }

    #[test]
    fn a_segment_shows_whitespace_only_before_more_text() {
        for chunks in [
            &["Hello\n\nworld\n \n"][..],
            &["Hello", "\n\n", "world", "\n", " \n"],
            &["Hello\n", "\nworld\n \n"],
        ] {
            assert_eq!(
                segment_shows(LeadingWhitespace::Keep, chunks),
                "Hello\n\nworld",
                "{chunks:?}"
            );
        }
    }

    #[test]
    fn a_segment_drops_leading_whitespace_as_told() {
        let chunks = ["\n", "\n  indented", " "];
        assert_eq!(
            segment_shows(LeadingWhitespace::Keep, &chunks),
            "\n\n  indented"
        );
        assert_eq!(
            segment_shows(LeadingWhitespace::DropNewline, &chunks),
            "\n  indented"
        );
        assert_eq!(
            segment_shows(LeadingWhitespace::DropAll, &chunks),
            "indented"
        );
    }

    #[test]
    fn a_hidden_tool_leaves_only_its_completion() {
        let mut filter = HiddenToolFilter::new(hidden("update_plan"));
        let shown: Vec<_> = [
            DisplayFragment::tool_name("update_plan", "t1"),
            DisplayFragment::ToolParameter {
                name: "entries".into(),
                value: "[]".into(),
                tool_id: "t1".into(),
            },
            DisplayFragment::ToolEnd { id: "t1".into() },
            DisplayFragment::PlainText("Done.".into()),
            DisplayFragment::tool_name("read_files", "t2"),
            DisplayFragment::ToolEnd { id: "t2".into() },
        ]
        .into_iter()
        .filter_map(|fragment| filter.apply(fragment))
        .collect();
        assert_eq!(
            shown,
            [
                DisplayFragment::HiddenToolCompleted,
                DisplayFragment::PlainText("Done.".into()),
                DisplayFragment::tool_name("read_files", "t2"),
                DisplayFragment::ToolEnd { id: "t2".into() },
            ]
        );
    }

    #[test]
    fn a_stored_answer_shows_its_blocks_in_order() {
        let message = Message::new_assistant_content(vec![
            ContentBlock::new_thinking("Hmm", "sig"),
            ContentBlock::new_redacted_thinking("r1", vec!["Summary"], "data"),
            ContentBlock::new_text("Reading."),
            ContentBlock::new_tool_use(
                "t1",
                "read_files",
                // Keys in alphabetical order: serde_json may keep the written
                // order or sort, depending on the features of the build
                serde_json::json!({"limit": 3, "path": "a.rs"}),
            ),
            ContentBlock::new_tool_use("t2", "update_plan", serde_json::json!({"entries": []})),
            ContentBlock::new_image_base64("image/png", "AAAA"),
        ]);
        let fragments = message_fragments(&message, &hidden("update_plan"), |text| {
            vec![DisplayFragment::PlainText(text.to_uppercase())]
        });
        assert_eq!(
            fragments,
            [
                DisplayFragment::thinking_text("Hmm"),
                DisplayFragment::ReasoningSummaryStart,
                DisplayFragment::ReasoningSummaryDelta("Summary".into()),
                DisplayFragment::ReasoningComplete {
                    duration_seconds: None
                },
                DisplayFragment::PlainText("READING.".into()),
                DisplayFragment::tool_name("read_files", "t1"),
                DisplayFragment::ToolParameter {
                    name: "limit".into(),
                    value: "3".into(),
                    tool_id: "t1".into(),
                },
                DisplayFragment::ToolParameter {
                    name: "path".into(),
                    value: "a.rs".into(),
                    tool_id: "t1".into(),
                },
                DisplayFragment::ToolEnd { id: "t1".into() },
                DisplayFragment::HiddenToolCompleted,
                DisplayFragment::Image {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                },
            ]
        );
    }

    #[test]
    fn a_user_message_shows_its_text_as_typed() {
        let message = Message::new_user_content(vec![
            ContentBlock::new_text("<thinking>not parsed</thinking>"),
            ContentBlock::new_text("second"),
            ContentBlock::new_tool_result("t1", "a result"),
            ContentBlock::new_image_base64("image/png", "AAAA"),
        ]);
        let fragments = message_fragments(&message, &hidden("none"), |_| unreachable!());
        assert_eq!(
            fragments,
            [
                DisplayFragment::PlainText("<thinking>not parsed</thinking>\n\nsecond".into()),
                DisplayFragment::Image {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                },
            ]
        );
    }
}
