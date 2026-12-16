//! Common test utilities for streaming processors
//!
//! This module contains shared test helpers, mocks and utilities that are used
//! by both the XML and JSON processor tests.
use crate::tools::core::ToolScope;
use crate::ui::streaming::{DisplayFragment, HiddenTools};
use crate::ui::{UIError, UserInterface};
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Hidden-tool predicate matching the agent's default behavior.
pub fn hidden_tools() -> HiddenTools {
    crate::tools::test_registry().hidden_tools(ToolScope::Agent.tag())
}

/// A test UI that collects display fragments and merges them appropriately
#[derive(Clone)]
pub struct TestUI {
    fragments: Arc<Mutex<VecDeque<DisplayFragment>>>,
    raw_fragments: Arc<Mutex<Vec<DisplayFragment>>>, // Added to record raw fragments
    notices: Arc<Mutex<Vec<String>>>,
}

impl TestUI {
    pub fn new() -> Self {
        Self {
            fragments: Arc::new(Mutex::new(VecDeque::new())),
            raw_fragments: Arc::new(Mutex::new(Vec::new())), // Initialize new field
            notices: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn get_fragments(&self) -> Vec<DisplayFragment> {
        let guard = self.fragments.lock().unwrap();
        guard.iter().cloned().collect()
    }

    // Attempt to merge a new fragment with the last one if they are of the same type
    fn merge_fragments(last: &mut DisplayFragment, new: &DisplayFragment) -> bool {
        match (last, new) {
            // Merge plain text fragments
            (DisplayFragment::PlainText(last_text), DisplayFragment::PlainText(new_text)) => {
                last_text.push_str(new_text);
                true
            }

            // Merge thinking text fragments
            (
                DisplayFragment::ThinkingText {
                    text: last_text, ..
                },
                DisplayFragment::ThinkingText { text: new_text, .. },
            ) => {
                last_text.push_str(new_text);
                true
            }

            // Merge tool parameters with the same name and tool_id
            (
                DisplayFragment::ToolParameter {
                    name: last_name,
                    value: last_value,
                    tool_id: last_id,
                },
                DisplayFragment::ToolParameter {
                    name: new_name,
                    value: new_value,
                    tool_id: new_id,
                },
            ) if last_name == new_name && last_id == new_id => {
                last_value.push_str(new_value);
                true
            }

            // Merge the deltas of one reasoning summary item
            (
                DisplayFragment::ReasoningSummaryDelta(last_delta),
                DisplayFragment::ReasoningSummaryDelta(new_delta),
            ) => {
                last_delta.push_str(new_delta);
                true
            }

            // No other fragments can be merged
            _ => false,
        }
    }

    /// The rate limit and retry notices the processor passed on, in order.
    pub fn get_notices(&self) -> Vec<String> {
        self.notices.lock().unwrap().clone()
    }

    // Method to get the raw, unmerged fragments
    pub fn get_raw_fragments(&self) -> Vec<DisplayFragment> {
        self.raw_fragments.lock().unwrap().clone()
    }
}

#[async_trait]
impl UserInterface for TestUI {
    async fn send_event(&self, _event: crate::ui::UiEvent) -> Result<(), UIError> {
        Ok(())
    }

    fn display_fragment(&self, fragment: &DisplayFragment) -> Result<(), UIError> {
        // Record the raw fragment before any merging
        self.raw_fragments.lock().unwrap().push(fragment.clone());

        let mut guard = self.fragments.lock().unwrap();

        // Check if we can merge this fragment with the previous one
        if let Some(last_fragment) = guard.back_mut()
            && Self::merge_fragments(last_fragment, fragment)
        {
            // Successfully merged, don't add a new fragment
            return Ok(());
        }

        // If we couldn't merge, add the new fragment
        guard.push_back(fragment.clone());
        Ok(())
    }

    fn should_streaming_continue(&self) -> bool {
        // Test implementation always continues streaming
        true
    }

    fn notify_rate_limit(&self, seconds_remaining: u64) {
        self.notices
            .lock()
            .unwrap()
            .push(format!("rate limit {seconds_remaining}"));
    }

    fn clear_rate_limit(&self) {
        self.notices.lock().unwrap().push("rate limit clear".into());
    }

    fn notify_retrying(&self, reason: &str, attempt: u32, max_attempts: u32) {
        self.notices
            .lock()
            .unwrap()
            .push(format!("retrying {attempt}/{max_attempts}: {reason}"));
    }
}

/// The stream processors consume the agent core's UI boundary; fragments take
/// the same path as through the domain trait.
#[async_trait]
impl agent_core::AgentUi for TestUI {
    async fn send_event(&self, _event: agent_core::AgentUiEvent) -> Result<(), UIError> {
        Ok(())
    }

    fn display_fragment(&self, fragment: &DisplayFragment) -> Result<(), UIError> {
        UserInterface::display_fragment(self, fragment)
    }

    fn should_streaming_continue(&self) -> bool {
        true
    }

    fn notify_rate_limit(&self, seconds_remaining: u64) {
        UserInterface::notify_rate_limit(self, seconds_remaining)
    }

    fn clear_rate_limit(&self) {
        UserInterface::clear_rate_limit(self)
    }

    fn notify_retrying(&self, reason: &str, attempt: u32, max_attempts: u32) {
        UserInterface::notify_retrying(self, reason, attempt, max_attempts)
    }
}

/// Helper function to split text into small chunks for testing tag handling
pub fn chunk_str(s: &str, chunk_size: usize) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut chunks = Vec::new();

    for chunk in chars.chunks(chunk_size) {
        chunks.push(chunk.iter().collect::<String>());
    }

    chunks
}

/// Helper function to print fragments for debugging
pub fn print_fragments(fragments: &[DisplayFragment]) {
    println!("Collected {} fragments:", fragments.len());
    for (i, fragment) in fragments.iter().enumerate() {
        match fragment {
            DisplayFragment::PlainText(text) => println!("  [{i}] PlainText: {text}"),
            DisplayFragment::Image {
                media_type: _,
                data: _,
            } => println!("  [{i}] Image: ..."),

            DisplayFragment::ThinkingText { text, .. } => {
                println!("  [{i}] ThinkingText: {text}")
            }
            DisplayFragment::ToolName { name, id, .. } => {
                println!("  [{i}] ToolName: {name} (id: {id})")
            }
            DisplayFragment::ToolParameter {
                name,
                value,
                tool_id,
            } => println!("  [{i}] ToolParameter: {name}={value} (tool_id: {tool_id})"),
            DisplayFragment::ToolEnd { id } => println!("  [{i}] ToolEnd: (id: {id})"),
            DisplayFragment::ReasoningStarted => println!("  [{i}] ReasoningStarted"),
            DisplayFragment::ReasoningSummaryStart => {
                println!("  [{i}] ReasoningSummaryStart",);
            }
            DisplayFragment::ReasoningSummaryDelta(delta) => {
                println!(
                    "  [{i}] ReasoningSummaryDelta: {}",
                    delta.chars().take(50).collect::<String>()
                )
            }
            DisplayFragment::ToolOutput { tool_id, chunk } => {
                println!("  [{i}] ToolOutput(tool_id: {tool_id}, chunk: {chunk:?})")
            }
            DisplayFragment::ToolTerminalOutput { tool_id, bytes } => {
                println!(
                    "  [{i}] ToolTerminalOutput(tool_id: {tool_id}, {} bytes)",
                    bytes.len()
                )
            }
            DisplayFragment::ToolTerminalExited { tool_id, exit_code } => {
                println!("  [{i}] ToolTerminalExited(tool_id: {tool_id}, exit_code: {exit_code:?})")
            }
            DisplayFragment::ToolTerminal {
                tool_id,
                terminal_id,
            } => println!("  [{i}] ToolTerminal(tool_id: {tool_id}, terminal_id: {terminal_id})"),
            DisplayFragment::ReasoningComplete { .. } => println!("  [{i}] ReasoningComplete"),

            DisplayFragment::ContextDivider { boundary, summary } => {
                println!("  [{i}] ContextDivider({boundary:?}): {summary}");
            }
            DisplayFragment::HiddenToolCompleted => {
                println!("  [{i}] HiddenToolCompleted");
            }
        }
    }
}

/// Helper function to check if two fragments match in content (ignoring IDs)
pub fn fragments_match(expected: &DisplayFragment, actual: &DisplayFragment) -> bool {
    match (expected, actual) {
        (DisplayFragment::PlainText(expected_text), DisplayFragment::PlainText(actual_text)) => {
            expected_text == actual_text
        }

        (
            DisplayFragment::ThinkingText {
                text: expected_text,
                ..
            },
            DisplayFragment::ThinkingText {
                text: actual_text, ..
            },
        ) => expected_text == actual_text,
        (
            DisplayFragment::ToolName {
                name: expected_name,
                ..
            },
            DisplayFragment::ToolName {
                name: actual_name, ..
            },
        ) => expected_name == actual_name,
        (
            DisplayFragment::ToolParameter {
                name: expected_name,
                value: expected_value,
                ..
            },
            DisplayFragment::ToolParameter {
                name: actual_name,
                value: actual_value,
                ..
            },
        ) => expected_name == actual_name && expected_value == actual_value,
        (DisplayFragment::ToolEnd { .. }, DisplayFragment::ToolEnd { .. }) => true,
        (DisplayFragment::ReasoningSummaryStart, DisplayFragment::ReasoningSummaryStart) => true,
        (
            DisplayFragment::ReasoningSummaryDelta(expected_delta),
            DisplayFragment::ReasoningSummaryDelta(actual_delta),
        ) => expected_delta == actual_delta,
        (
            DisplayFragment::ToolTerminal {
                terminal_id: expected_terminal,
                ..
            },
            DisplayFragment::ToolTerminal {
                terminal_id: actual_terminal,
                ..
            },
        ) => expected_terminal == actual_terminal,
        (
            DisplayFragment::ContextDivider {
                boundary: expected_boundary,
                summary: expected,
            },
            DisplayFragment::ContextDivider {
                boundary: actual_boundary,
                summary: actual,
            },
        ) => expected_boundary == actual_boundary && expected == actual,
        _ => false,
    }
}

/// Helper function to assert that actual fragments match expected fragments
pub fn assert_fragments_match(expected: &[DisplayFragment], actual: &[DisplayFragment]) {
    assert_eq!(
        expected.len(),
        actual.len(),
        "Different number of fragments. Expected {}, got {}",
        expected.len(),
        actual.len()
    );

    for (i, (expected, actual)) in expected.iter().zip(actual.iter()).enumerate() {
        assert!(
            fragments_match(expected, actual),
            "Fragment mismatch at position {i}: \nExpected: {expected:?}\nActual: {actual:?}"
        );
    }
}
