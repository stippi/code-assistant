//! The tool journal: every call's outcome record in request order, and the
//! loop's own self-describing entries for calls without a concrete tool
//! result. Successful and functionally failed tool outputs keep the codec
//! of their tool.

use crate::types::ToolExecution;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use tools_core::{Render, ResourcesTracker, ToolResult};

pub(crate) const RUNTIME_OUTPUT_CODEC: &str = "__agent_runtime_outcome_v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionState {
    /// The call was rejected or cancelled before anything ran.
    NotStarted,
    /// Persisted BEFORE invoking a tool. After interruption we cannot tell
    /// whether its effects happened, including the save/invoke crash window.
    Started,
    /// The invocation itself failed (as opposed to a tool reporting an error
    /// through its own output type).
    Failed,
}

/// The loop's own outcome record for a call. Never a success: successful
/// tools journal their real output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeToolOutput {
    pub state: ExecutionState,
    pub message: String,
}

impl RuntimeToolOutput {
    pub fn not_started(reason: impl AsRef<str>) -> Self {
        Self {
            state: ExecutionState::NotStarted,
            message: format!("Tool execution has not started. {}", reason.as_ref()),
        }
    }

    pub fn started() -> Self {
        Self {
            state: ExecutionState::Started,
            message: "Tool execution may have started, but its outcome is unknown. Verify the state before retrying any side effects.".into(),
        }
    }

    /// The run was stopped while the tool still ran, and it did not finish
    /// within the grace period, so the loop stopped waiting for it.
    pub fn abandoned() -> Self {
        Self {
            state: ExecutionState::Started,
            message: "The user stopped the run while this tool was still running, and it did not finish in time, so it was abandoned. Its outcome is unknown. Verify the state before retrying any side effects.".into(),
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            state: ExecutionState::Failed,
            message: message.into(),
        }
    }
}

impl Render for RuntimeToolOutput {
    fn status(&self) -> String {
        match self.state {
            ExecutionState::NotStarted => "Not started",
            ExecutionState::Started => "Outcome unknown",
            ExecutionState::Failed => "Error",
        }
        .into()
    }

    fn render(&self, _: &mut ResourcesTracker) -> String {
        self.message.clone()
    }
}

impl ToolResult for RuntimeToolOutput {
    fn is_success(&self) -> bool {
        false
    }
}

/// The run's record of tool calls in request order, plus which entries
/// changed since the last checkpoint.
#[derive(Default)]
pub struct ToolJournal {
    entries: Vec<ToolExecution>,
    changed: BTreeSet<String>,
}

impl ToolJournal {
    /// Restore the journal from persisted entries; nothing counts as changed.
    pub fn restore(entries: Vec<ToolExecution>) -> Self {
        Self {
            entries,
            changed: BTreeSet::new(),
        }
    }

    pub fn entries(&self) -> &[ToolExecution] {
        &self.entries
    }

    pub fn find(&self, id: &str) -> Option<&ToolExecution> {
        self.entries
            .iter()
            .find(|entry| entry.tool_request.id == id)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.find(id).is_some()
    }

    /// Record the entry for a call, replacing an earlier entry with the same
    /// id in place so request order is preserved.
    pub fn record(&mut self, execution: ToolExecution) {
        let id = execution.tool_request.id.clone();
        match self
            .entries
            .iter()
            .position(|entry| entry.tool_request.id == id)
        {
            Some(index) => self.entries[index] = execution,
            None => self.entries.push(execution),
        }
        self.changed.insert(id);
    }

    /// Entries recorded or updated since the last checkpoint, in journal order.
    pub fn changed(&self) -> impl Iterator<Item = &ToolExecution> + '_ {
        self.entries
            .iter()
            .filter(|entry| self.changed.contains(&entry.tool_request.id))
    }

    /// Forget the change marks after a successful checkpoint.
    pub fn mark_checkpointed(&mut self) {
        self.changed.clear();
    }
}
