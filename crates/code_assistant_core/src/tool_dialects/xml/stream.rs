use crate::tool_dialects::tool_gate::ToolGate;
use crate::tools::core::ToolRegistry;
use agent_core::fragments::{self, HiddenToolFilter, LeadingWhitespace, TextSegment};
use agent_core::ui::{AgentUi, DisplayFragment, HiddenTools, StreamProcessorTrait, UIError};
use llm::{Message, StreamingChunk};
use std::sync::Arc;

/// Manages the conversion of LLM streaming chunks to display fragments using XML-style tags
pub struct XmlStreamProcessor {
    text: XmlText,
    ui: Arc<dyn AgentUi>,
    hidden_tools: HiddenTools,
    hidden: HiddenToolFilter,
    gate: ToolGate,
}

impl XmlStreamProcessor {
    pub fn new(
        ui: Arc<dyn AgentUi>,
        request_id: u64,
        hidden_tools: HiddenTools,
        registry: Arc<ToolRegistry>,
    ) -> Self {
        Self {
            text: XmlText::new(request_id),
            ui,
            hidden: HiddenToolFilter::new(hidden_tools.clone()),
            hidden_tools,
            gate: ToolGate::new(registry),
        }
    }
}

impl StreamProcessorTrait for XmlStreamProcessor {
    /// Process a streaming chunk and send display fragments to the UI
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

            // The XML syntax offers no native tools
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
        let mut answer = XmlText::new(message.request_id.unwrap_or(self.text.request_id));
        Ok(fragments::message_fragments(
            message,
            &self.hidden_tools,
            |text| {
                let mut fragments = Vec::new();
                answer.push(text, &mut fragments);
                answer.finish(&mut fragments);
                fragments
            },
        ))
    }
}

impl XmlStreamProcessor {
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
}

/// How far a tool or parameter tag may reach before its `>`; a longer one is
/// text.
const MAX_TAG_LEN: usize = 120;

/// The tags that may start where a `<` is.
const TAG_STARTS: [&str; 6] = [
    "<thinking>",
    "</thinking>",
    "<tool:",
    "</tool:",
    "<param:",
    "</param:",
];

enum Tag {
    ThinkingStart,
    ThinkingEnd,
    ToolStart(String),
    ToolEnd,
    ParamStart(String),
    ParamEnd,
}

enum TagAt {
    Tag(Tag, usize),
    /// The text may still become a tag
    Partial,
    None,
}

/// The tag `text` starts with.
fn tag_at(text: &str) -> TagAt {
    if text.starts_with("<thinking>") {
        return TagAt::Tag(Tag::ThinkingStart, "<thinking>".len());
    }
    if text.starts_with("</thinking>") {
        return TagAt::Tag(Tag::ThinkingEnd, "</thinking>".len());
    }
    for prefix in ["<tool:", "</tool:", "<param:", "</param:"] {
        let Some(rest) = text.strip_prefix(prefix) else {
            continue;
        };
        return match rest.find('>') {
            Some(end) if prefix.len() + end < MAX_TAG_LEN => {
                let name = &rest[..end];
                let named =
                    |default: &str| if name.is_empty() { default } else { name }.to_string();
                let tag = match prefix {
                    "<tool:" => Tag::ToolStart(named("unknown")),
                    "</tool:" => Tag::ToolEnd,
                    "<param:" => Tag::ParamStart(named("param")),
                    _ => Tag::ParamEnd,
                };
                TagAt::Tag(tag, prefix.len() + end + 1)
            }
            None if text.len() < MAX_TAG_LEN => TagAt::Partial,
            _ => TagAt::None,
        };
    }
    if TAG_STARTS.iter().any(|start| start.starts_with(text)) {
        TagAt::Partial
    } else {
        TagAt::None
    }
}

/// Answer text in the XML syntax, parsed as it streams in. Each tag starts
/// a new text segment: whitespace after a thinking tag is dropped, one
/// newline after other tags, and whitespace before the next tag and at the
/// end of the text.
struct XmlText {
    request_id: u64,
    /// The tool blocks so far, numbering their ids
    tool_counter: u64,
    /// The end of the text so far that may start a tag
    pending: String,
    in_thinking: bool,
    in_tool: bool,
    in_param: bool,
    tool_id: String,
    param_name: String,
    segment: TextSegment,
}

impl XmlText {
    fn new(request_id: u64) -> Self {
        Self {
            request_id,
            tool_counter: 0,
            pending: String::new(),
            in_thinking: false,
            in_tool: false,
            in_param: false,
            tool_id: String::new(),
            param_name: String::new(),
            segment: TextSegment::new(LeadingWhitespace::DropNewline),
        }
    }

    fn push(&mut self, text: &str, out: &mut Vec<DisplayFragment>) {
        self.pending.push_str(text);
        while let Some(lt) = self.pending.find('<') {
            let before: String = self.pending.drain(..lt).collect();
            self.show(&before, out);
            let entered = match tag_at(&self.pending) {
                TagAt::Tag(tag, len) => {
                    // Thinking around answer text is trimmed; parameter
                    // values keep their indentation
                    let leading = match tag {
                        Tag::ThinkingStart | Tag::ThinkingEnd => LeadingWhitespace::DropAll,
                        _ => LeadingWhitespace::DropNewline,
                    };
                    self.enter(tag, out).then_some((len, leading))
                }
                TagAt::Partial => return,
                TagAt::None => None,
            };
            match entered {
                Some((len, leading)) => {
                    self.pending.drain(..len);
                    self.segment = TextSegment::new(leading);
                }
                // Not a tag, or a parameter tag outside a tool
                None => {
                    self.pending.remove(0);
                    self.show("<", out);
                }
            }
        }
        let rest = std::mem::take(&mut self.pending);
        self.show(&rest, out);
    }

    /// The text ended: what could have started a tag is text. Tool ids go
    /// on counting in the next text.
    fn finish(&mut self, out: &mut Vec<DisplayFragment>) {
        let rest = std::mem::take(&mut self.pending);
        self.show(&rest, out);
        *self = Self {
            tool_counter: self.tool_counter,
            ..Self::new(self.request_id)
        };
    }

    /// Act on `tag`; false if it is no tag where it stands.
    fn enter(&mut self, tag: Tag, out: &mut Vec<DisplayFragment>) -> bool {
        match tag {
            Tag::ThinkingStart => self.in_thinking = true,
            Tag::ThinkingEnd => self.in_thinking = false,
            Tag::ToolStart(name) => {
                self.in_tool = true;
                self.tool_counter += 1;
                self.tool_id = format!("tool-{}-{}", self.request_id, self.tool_counter);
                out.push(DisplayFragment::tool_name(name, self.tool_id.clone()));
            }
            Tag::ToolEnd => {
                if self.in_tool && !self.tool_id.is_empty() {
                    out.push(DisplayFragment::ToolEnd {
                        id: std::mem::take(&mut self.tool_id),
                    });
                }
                self.in_tool = false;
                self.tool_id.clear();
                self.in_param = false;
                self.param_name.clear();
            }
            Tag::ParamStart(name) if self.in_tool && !self.tool_id.is_empty() => {
                self.in_param = true;
                self.param_name = name;
            }
            Tag::ParamEnd if self.in_param && self.in_tool && !self.tool_id.is_empty() => {
                self.in_param = false;
                self.param_name.clear();
            }
            Tag::ParamStart(_) | Tag::ParamEnd => return false,
        }
        true
    }

    fn show(&mut self, text: &str, out: &mut Vec<DisplayFragment>) {
        let Some(shown) = self.segment.push(text) else {
            return;
        };
        out.push(if self.in_thinking {
            DisplayFragment::thinking_text(shown)
        } else if self.in_param {
            DisplayFragment::ToolParameter {
                name: self.param_name.clone(),
                value: shown,
                tool_id: self.tool_id.clone(),
            }
        } else {
            DisplayFragment::PlainText(shown)
        });
    }
}
