//! What a text tool syntax shows of an answer once it has written a tool
//! block. The model sees the results of its tool calls only after the
//! answer, so the chaining rules ([`SmartToolFilter`]) decide which further
//! blocks run; the execution parser cuts the stored answer off after the
//! last one. While streaming, the gate shows the same: text after a block
//! waits until the next block turns out to be allowed (or the answer
//! ends), and the stream ends ([`llm::StopStreaming`]) where the stored
//! answer will end. Blocks of hidden tools count like any other: the gate
//! sees them before they are hidden.

use crate::tools::core::ToolRegistry;
use crate::tools::tool_use_filter::{SmartToolFilter, ToolUseFilter};
use agent_core::fragments::HiddenToolFilter;
use agent_core::ui::{AgentUi, DisplayFragment, HiddenTools, UIError};
use std::sync::Arc;

enum State {
    /// No tool block yet: everything is shown at once
    BeforeFirstTool,
    /// After an allowed block: what follows waits for the next block
    AfterTool { held: Vec<DisplayFragment> },
    /// No further content is allowed
    Blocked,
}

pub(crate) struct ToolGate {
    registry: Arc<ToolRegistry>,
    hidden: HiddenToolFilter,
    state: State,
    /// The tool whose block is being shown
    tool_name: String,
    /// The tool blocks shown so far
    tools_shown: usize,
}

impl ToolGate {
    pub(crate) fn new(registry: Arc<ToolRegistry>, hidden_tools: HiddenTools) -> Self {
        Self {
            registry,
            hidden: HiddenToolFilter::new(hidden_tools),
            state: State::BeforeFirstTool,
            tool_name: String::new(),
            tools_shown: 0,
        }
    }

    /// Show `fragment` on `ui` unless it belongs to a hidden tool, hold it
    /// back until the next tool block is allowed, or end the stream.
    pub(crate) fn emit(
        &mut self,
        ui: &dyn AgentUi,
        fragment: DisplayFragment,
    ) -> Result<(), UIError> {
        let registry = self.registry.clone();
        let filter = SmartToolFilter::new(registry.as_ref());
        match (&mut self.state, &fragment) {
            (State::Blocked, DisplayFragment::PlainText(text)) if text.trim().is_empty() => Ok(()),
            (State::Blocked, _) => Err(tool_limit_reached()),
            (_, DisplayFragment::ToolName { name, .. }) => {
                if !filter.allow_tool_at_position(name, self.tools_shown + 1) {
                    self.state = State::Blocked;
                    return Err(tool_limit_reached());
                }
                self.tool_name = name.clone();
                self.tools_shown += 1;
                self.show_held(ui)?;
                self.show(ui, fragment)
            }
            (_, DisplayFragment::ToolEnd { .. }) => {
                self.show(ui, fragment)?;
                self.state = if filter.allow_content_after_tool(&self.tool_name, self.tools_shown) {
                    State::AfterTool { held: Vec::new() }
                } else {
                    State::Blocked
                };
                Ok(())
            }
            (
                State::AfterTool { held },
                DisplayFragment::PlainText(_)
                | DisplayFragment::ThinkingText { .. }
                | DisplayFragment::ContextDivider { .. }
                | DisplayFragment::Image { .. }
                | DisplayFragment::ReasoningStarted
                | DisplayFragment::ReasoningSummaryStart
                | DisplayFragment::ReasoningSummaryDelta(_)
                | DisplayFragment::ReasoningComplete { .. },
            ) => {
                held.push(fragment);
                Ok(())
            }
            // Parts of an allowed block, tool output
            _ => self.show(ui, fragment),
        }
    }

    fn show(&mut self, ui: &dyn AgentUi, fragment: DisplayFragment) -> Result<(), UIError> {
        match self.hidden.apply(fragment) {
            Some(fragment) => ui.display_fragment(&fragment),
            None => Ok(()),
        }
    }

    /// The answer ended: show what waited for a next tool block.
    pub(crate) fn finish(&mut self, ui: &dyn AgentUi) -> Result<(), UIError> {
        self.show_held(ui)
    }

    /// Show what waited for a next tool block.
    fn show_held(&mut self, ui: &dyn AgentUi) -> Result<(), UIError> {
        let held = match &mut self.state {
            State::AfterTool { held } => std::mem::take(held),
            _ => Vec::new(),
        };
        held.into_iter()
            .try_for_each(|fragment| self.show(ui, fragment))
    }
}

/// The error that ends the stream once a complete tool block allows no
/// further text.
fn tool_limit_reached() -> UIError {
    UIError::StopStreaming(llm::StopStreaming::new(
        "Tool limit reached - no additional text after complete tool block allowed",
    ))
}
