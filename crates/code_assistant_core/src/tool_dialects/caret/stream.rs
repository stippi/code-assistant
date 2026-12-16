//! Caret-style tool invocation processor for streaming responses
use crate::tool_dialects::tool_gate::ToolGate;
use crate::tools::core::ToolRegistry;
use agent_core::fragments::{self, HiddenToolFilter, LeadingWhitespace, TextSegment};
use agent_core::ui::{AgentUi, DisplayFragment, HiddenTools, StreamProcessorTrait, UIError};
use llm::{Message, StreamingChunk};
use regex::Regex;
use std::sync::{Arc, LazyLock};

/// The line that opens a tool block: `^^^tool_name`
static TOOL_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\^\^\^([a-zA-Z0-9_]+)$").unwrap());
/// The line that opens a multi-line parameter: `name ---`
static MULTILINE_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-zA-Z0-9_]+)\s+---$").unwrap());
/// The line that closes a multi-line parameter: `--- name`
static MULTILINE_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^---\s+([a-zA-Z0-9_]+)$").unwrap());

#[derive(Debug, PartialEq, Clone)]
enum ParserState {
    OutsideTool,
    InsideTool,
    CollectingMultiline {
        param_name: String,
        /// No content line yet
        first_line: bool,
    },
    CollectingArray {
        param_name: String,
        elements: Vec<String>,
    },
}

pub struct CaretStreamProcessor {
    text: CaretText,
    ui: Arc<dyn AgentUi>,
    hidden_tools: HiddenTools,
    hidden: HiddenToolFilter,
    gate: ToolGate,
}

impl CaretStreamProcessor {
    pub fn new(
        ui: Arc<dyn AgentUi>,
        request_id: u64,
        hidden_tools: HiddenTools,
        registry: Arc<ToolRegistry>,
    ) -> Self {
        Self {
            text: CaretText::new(request_id),
            ui,
            hidden: HiddenToolFilter::new(hidden_tools.clone()),
            hidden_tools,
            gate: ToolGate::new(registry),
        }
    }
}

impl StreamProcessorTrait for CaretStreamProcessor {
    fn process(&mut self, chunk: &StreamingChunk) -> Result<(), UIError> {
        match chunk {
            StreamingChunk::Text(text) => {
                let mut fragments = Vec::new();
                self.text.push(text, &mut fragments);
                self.emit_all(fragments)
            }
            StreamingChunk::StreamingComplete => {
                let mut fragments = Vec::new();
                self.text.finish(&mut fragments);
                self.emit_all(fragments)?;
                self.gate.finish(self.ui.as_ref())
            }
            // The caret syntax offers no native tools
            StreamingChunk::InputJson { .. } => Ok(()),
            chunk => {
                if fragments::forward_notice(self.ui.as_ref(), chunk) {
                    return Ok(());
                }
                match fragments::reasoning_fragment(chunk) {
                    Some(fragment) => self.emit_fragment(fragment),
                    None => Ok(()),
                }
            }
        }
    }

    fn extract_fragments_from_message(
        &mut self,
        message: &Message,
    ) -> Result<Vec<DisplayFragment>, UIError> {
        Ok(fragments::message_fragments(
            message,
            &self.hidden_tools,
            |text| self.extract_fragments_from_text(text, message.request_id),
        ))
    }
}

impl CaretStreamProcessor {
    /// Show `fragment` unless it belongs to a hidden tool, as far as the
    /// tool blocks before it allow
    fn emit_fragment(&mut self, fragment: DisplayFragment) -> Result<(), UIError> {
        match self.hidden.apply(fragment) {
            Some(fragment) => self.gate.emit(self.ui.as_ref(), fragment),
            None => Ok(()),
        }
    }

    fn emit_all(&mut self, fragments: Vec<DisplayFragment>) -> Result<(), UIError> {
        fragments
            .into_iter()
            .try_for_each(|fragment| self.emit_fragment(fragment))
    }

    /// Extract fragments from text without sending to UI (used for session loading)
    fn extract_fragments_from_text(
        &self,
        text: &str,
        request_id: Option<u64>,
    ) -> Vec<DisplayFragment> {
        let mut fragments = Vec::new();
        let lines: Vec<&str> = text.lines().collect();
        let mut current_pos = 0;
        let mut tool_counter = 1;
        let request_id = request_id.unwrap_or(1);

        while current_pos < lines.len() {
            // Look for tool start pattern: ^^^tool_name on its own line
            if let Some(tool_start_idx) = self.find_tool_start(&lines[current_pos..]) {
                let absolute_tool_start = current_pos + tool_start_idx;

                // Add any plain text before the tool block
                if tool_start_idx > 0 {
                    let plain_text_lines = &lines[current_pos..absolute_tool_start];
                    let plain_text = plain_text_lines.join("\n");
                    if !plain_text.trim().is_empty() {
                        fragments.push(DisplayFragment::PlainText(plain_text));
                    }
                }

                // Parse the tool block
                if let Some((tool_fragments, tool_end_idx)) =
                    self.parse_tool_block(&lines[absolute_tool_start..], request_id, tool_counter)
                {
                    fragments.extend(tool_fragments);
                    current_pos = absolute_tool_start + tool_end_idx + 1; // +1 to skip the ^^^ line
                    tool_counter += 1;
                } else {
                    // No valid tool block found, treat as plain text
                    fragments.push(DisplayFragment::PlainText(
                        lines[absolute_tool_start].to_string(),
                    ));
                    current_pos = absolute_tool_start + 1;
                }
            } else {
                // No more tool blocks, add remaining lines as plain text
                let remaining_lines = &lines[current_pos..];
                let remaining_text = remaining_lines.join("\n");
                if !remaining_text.trim().is_empty() {
                    fragments.push(DisplayFragment::PlainText(remaining_text));
                }
                break;
            }
        }

        fragments
    }

    /// Find the next tool start pattern in the given lines
    /// Returns the relative index of the line containing ^^^tool_name
    fn find_tool_start(&self, lines: &[&str]) -> Option<usize> {
        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            if TOOL_START.is_match(trimmed) {
                return Some(idx);
            }
        }
        None
    }

    /// Parse a complete tool block starting from ^^^tool_name
    /// Returns (fragments, end_line_index) where end_line_index is the index of the closing ^^^
    fn parse_tool_block(
        &self,
        lines: &[&str],
        request_id: u64,
        tool_counter: u64,
    ) -> Option<(Vec<DisplayFragment>, usize)> {
        if lines.is_empty() {
            return None;
        }

        // First line should be ^^^tool_name
        let first_line = lines[0].trim();
        if let Some(caps) = TOOL_START.captures(first_line) {
            let tool_name = caps.get(1).unwrap().as_str();
            let tool_id = format!("tool-{request_id}-{tool_counter}");

            // Find the closing ^^^
            let mut tool_end_idx = None;
            for (idx, line) in lines.iter().enumerate().skip(1) {
                if line.trim() == "^^^" {
                    tool_end_idx = Some(idx);
                    break;
                }
            }

            if let Some(end_idx) = tool_end_idx {
                let mut fragments = Vec::new();

                // Add tool name fragment
                fragments.push(DisplayFragment::tool_name(
                    tool_name.to_string(),
                    tool_id.clone(),
                ));

                // Parse parameters between start and end
                let param_lines = &lines[1..end_idx];
                let param_content = param_lines.join("\n");
                let params = self.parse_tool_parameters(&param_content);

                for (name, value) in params {
                    fragments.push(DisplayFragment::ToolParameter {
                        name,
                        value,
                        tool_id: tool_id.clone(),
                    });
                }

                // Add tool end fragment
                fragments.push(DisplayFragment::ToolEnd { id: tool_id });

                return Some((fragments, end_idx));
            }
        }

        None
    }
    fn parse_tool_parameters(&self, content: &str) -> Vec<(String, String)> {
        let mut params = Vec::new();
        let mut lines = content.lines().peekable();
        while let Some(line) = lines.next() {
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_string();
                let value = value.trim();
                if value == "[" {
                    let mut elements = vec![];
                    for element_line in lines.by_ref() {
                        if element_line.trim() == "]" {
                            break;
                        }
                        elements.push(format!("\"{}\"", element_line.trim()));
                    }
                    params.push((key, format!("[{}]", elements.join(","))));
                } else {
                    params.push((key, value.to_string()));
                }
            } else if let Some(caps) = MULTILINE_START.captures(line) {
                let param_name = caps.get(1).unwrap().as_str();
                let mut content = String::new();
                for content_line in lines.by_ref() {
                    if let Some(end_caps) = MULTILINE_END.captures(content_line)
                        && end_caps.get(1).is_some_and(|m| m.as_str() == param_name)
                    {
                        break;
                    }
                    content.push_str(content_line);
                    content.push('\n');
                }
                params.push((param_name.to_string(), content.trim_end().to_string()));
            }
        }
        params
    }
}

/// Answer text in the caret syntax, parsed as it streams in. Tool blocks are
/// parsed a line at a time; plain text is shown as it arrives, except what
/// could still become a fence at the start of a line, and whitespace at its
/// end before a tool block or the end of the text.
struct CaretText {
    request_id: u64,
    /// The tool blocks so far, numbering their ids
    tool_counter: u64,
    buffer: String,
    state: ParserState,
    /// The buffer starts at the start of a line
    line_start: bool,
    /// A closing fence was taken before its newline; that newline ends its
    /// line
    fence_newline_pending: bool,
    tool_id: String,
    segment: TextSegment,
}

impl CaretText {
    fn new(request_id: u64) -> Self {
        Self {
            request_id,
            tool_counter: 0,
            buffer: String::new(),
            state: ParserState::OutsideTool,
            line_start: true,
            fence_newline_pending: false,
            tool_id: String::new(),
            segment: TextSegment::new(LeadingWhitespace::Keep),
        }
    }

    fn push(&mut self, text: &str, out: &mut Vec<DisplayFragment>) {
        self.buffer.push_str(text);
        while !self.buffer.is_empty() {
            if std::mem::take(&mut self.fence_newline_pending) {
                if self.buffer.starts_with('\n') {
                    self.buffer.remove(0);
                } else {
                    self.line_start = false;
                }
                continue;
            }
            let progress = match self.state {
                ParserState::OutsideTool => self.outside_tool(out),
                _ => match self.buffer.find('\n') {
                    Some(end) => {
                        let line: String = self.buffer.drain(..=end).collect();
                        self.process_line(line.trim_end(), out);
                        true
                    }
                    // A closing fence ends the block before its newline
                    // arrives (or the stream ends after it)
                    None if self.state == ParserState::InsideTool
                        && self.buffer.trim_end() == "^^^" =>
                    {
                        self.buffer.clear();
                        self.process_line("^^^", out);
                        self.fence_newline_pending = true;
                        true
                    }
                    None => false,
                },
            };
            if !progress {
                break;
            }
        }
    }

    /// The text ended: the last line counts as complete, and what could
    /// have started a fence is text. Tool ids go on counting in the next
    /// text.
    fn finish(&mut self, out: &mut Vec<DisplayFragment>) {
        let rest = std::mem::take(&mut self.buffer);
        match self.state {
            ParserState::OutsideTool => match Self::tool_start(rest.trim_end()) {
                Some(name) if self.line_start => self.start_tool(name, out),
                _ => self.show(&rest, out),
            },
            _ if !rest.trim().is_empty() => self.process_line(rest.trim_end(), out),
            _ => {}
        }
        *self = Self {
            tool_counter: self.tool_counter,
            ..Self::new(self.request_id)
        };
    }

    /// Take what the buffer starts with outside a tool block. False when
    /// that has to wait for more text.
    fn outside_tool(&mut self, out: &mut Vec<DisplayFragment>) -> bool {
        let line_end = self.buffer.find('\n');
        if !self.line_start {
            let end = line_end.map_or(self.buffer.len(), |end| end + 1);
            let piece: String = self.buffer.drain(..end).collect();
            self.line_start = piece.ends_with('\n');
            self.show(&piece, out);
            return true;
        }
        match line_end {
            Some(end) => {
                let line: String = self.buffer.drain(..=end).collect();
                match Self::tool_start(line.trim_end()) {
                    Some(name) => self.start_tool(name, out),
                    None => self.show(&line, out),
                }
                true
            }
            None if could_be_tool_start(&self.buffer) => false,
            None => {
                let piece = std::mem::take(&mut self.buffer);
                self.line_start = false;
                self.show(&piece, out);
                true
            }
        }
    }

    fn tool_start(line: &str) -> Option<String> {
        TOOL_START
            .captures(line)
            .map(|captures| captures[1].to_string())
    }

    fn start_tool(&mut self, name: String, out: &mut Vec<DisplayFragment>) {
        self.tool_counter += 1;
        self.tool_id = format!("tool-{}-{}", self.request_id, self.tool_counter);
        out.push(DisplayFragment::tool_name(name, self.tool_id.clone()));
        self.state = ParserState::InsideTool;
        // Whitespace before the block is not shown
        self.segment = TextSegment::new(LeadingWhitespace::Keep);
    }

    /// Process a complete line inside a tool block.
    fn process_line(&mut self, line: &str, out: &mut Vec<DisplayFragment>) {
        match std::mem::replace(&mut self.state, ParserState::InsideTool) {
            ParserState::OutsideTool | ParserState::InsideTool => self.process_tool_line(line, out),
            ParserState::CollectingMultiline {
                param_name,
                first_line,
            } => {
                let ends_here = MULTILINE_END
                    .captures(line)
                    .is_some_and(|captures| captures[1] == param_name);
                if !ends_here {
                    // Lines after the first start with their newline, so the
                    // parts merge into the value
                    let value = if first_line {
                        line.to_string()
                    } else {
                        format!("\n{line}")
                    };
                    out.push(self.parameter(&param_name, value));
                    self.state = ParserState::CollectingMultiline {
                        param_name,
                        first_line: false,
                    };
                }
            }
            ParserState::CollectingArray {
                param_name,
                mut elements,
            } => {
                if line.trim() == "]" {
                    let value = format!(
                        "[{}]",
                        elements
                            .iter()
                            .map(|e| format!("\"{e}\""))
                            .collect::<Vec<_>>()
                            .join(",")
                    );
                    out.push(self.parameter(&param_name, value));
                } else {
                    if !line.trim().is_empty() {
                        elements.push(line.trim().to_string());
                    }
                    self.state = ParserState::CollectingArray {
                        param_name,
                        elements,
                    };
                }
            }
        }
    }

    /// A line of a tool block outside multi-line and array parameters.
    fn process_tool_line(&mut self, line: &str, out: &mut Vec<DisplayFragment>) {
        if line == "^^^" {
            out.push(DisplayFragment::ToolEnd {
                id: std::mem::take(&mut self.tool_id),
            });
            self.state = ParserState::OutsideTool;
            self.line_start = true;
        } else if let Some(captures) = MULTILINE_START.captures(line) {
            self.state = ParserState::CollectingMultiline {
                param_name: captures[1].to_string(),
                first_line: true,
            };
        } else if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_string();
            let value = value.trim();
            if value == "[" {
                self.state = ParserState::CollectingArray {
                    param_name: key,
                    elements: vec![],
                };
            } else {
                out.push(self.parameter(&key, value.to_string()));
            }
        }
    }

    fn parameter(&self, name: &str, value: String) -> DisplayFragment {
        DisplayFragment::ToolParameter {
            name: name.to_string(),
            value,
            tool_id: self.tool_id.clone(),
        }
    }

    fn show(&mut self, text: &str, out: &mut Vec<DisplayFragment>) {
        if let Some(shown) = self.segment.push(text) {
            out.push(DisplayFragment::PlainText(shown));
        }
    }
}

/// Whether `line`, the start of a line so far, may still become the line
/// that opens a tool block.
fn could_be_tool_start(line: &str) -> bool {
    match line.strip_prefix("^^^") {
        Some(name) => name.chars().all(|c| c.is_alphanumeric() || c == '_'),
        None => line == "^^" || line == "^",
    }
}
