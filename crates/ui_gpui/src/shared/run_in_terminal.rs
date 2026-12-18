//! Requests to put a command the agent suggested into the user's terminal
//! in the right panel, from a `suggest_command` card in the transcript.
//!
//! Like [`super::open_file`]: the card cannot reach the right panel, so it
//! emits a [`RunInTerminalRequest`] on the app-wide [`RunInTerminalBus`],
//! which the main screen subscribes to.

use gpui_kit::{App, Entity, EventEmitter, Global};

/// Put `command`, suggested by tool call `tool_id`, into the prompt of the
/// current session's terminal (opening it), for the user to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunInTerminalRequest {
    pub tool_id: String,
    pub command: String,
}

pub struct RunInTerminalBus;

impl EventEmitter<RunInTerminalRequest> for RunInTerminalBus {}

#[derive(Clone)]
pub struct RunInTerminalGlobal(pub Entity<RunInTerminalBus>);

impl Global for RunInTerminalGlobal {}

/// Ask for `request`; a no-op before the main screen exists.
pub fn request(request: RunInTerminalRequest, cx: &mut App) {
    if let Some(bus) = cx.try_global::<RunInTerminalGlobal>().map(|g| g.0.clone()) {
        bus.update(cx, |_, cx| cx.emit(request));
    }
}
