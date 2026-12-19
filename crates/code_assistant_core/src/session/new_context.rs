//! Ending the current model context on purpose (see `docs/handoff.md`):
//!
//! - `/new [prompt]` opens a fresh context whose first user message is
//!   `prompt`;
//! - `/handoff [instruction]` (alias `/compact`) lets the agent write that
//!   prompt from the current context first.
//!
//! Both ask the user whether the new context continues behind a divider in
//! the same session or in a new session of the same project.

use crate::agent::Agent;
use crate::session::event_stream::EventStream;
use crate::ui::UiEvent;
use anyhow::Result;
use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::oneshot;

const HANDOFF_PROMPT: &str = include_str!("../../resources/handoff_prompt.md");

/// What the `/handoff` request asks the model to focus on. The user's
/// instruction is the typed text of the message the request is attached to.
const HANDOFF_FOCUS: &str = "The user asked for this handoff by starting this message with \
`/handoff`. The text after it, if any, says what the next context should work on or why the \
user hands off; follow it. Without such text, hand off the most obvious next step.";

/// What the idle preparation asks the model to focus on: nobody asked.
const IDLE_FOCUS: &str = "This is an automatic handoff: the user has been inactive for a while, \
and the prompt cache for this conversation expires soon. Writing the handoff now is cheap; \
later it would have to be written without the cache. The user did not ask for it and will find \
it in the input field when they return, to send, edit or discard. Hand off the most obvious \
next step for a follow-up session. The system cannot tell whether a handoff makes sense at \
this point; you can. If it does not, reply with exactly `[cancel handoff]` and nothing else.";

/// The reply with which the agent declines an automatic handoff.
const CANCEL_HANDOFF: &str = "[cancel handoff]";

/// Whether `reply` declines the handoff: the marker alone, also with the
/// backticks, quotes, brackets or trailing period a model may add.
fn declines_handoff(reply: &str) -> bool {
    let core = CANCEL_HANDOFF.trim_matches(['[', ']']);
    reply
        .trim()
        .trim_end_matches('.')
        .trim_matches(['`', '"', '\'', '[', ']'])
        .trim()
        .eq_ignore_ascii_case(core)
}

/// A slash command that ends the current context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewContextCommand {
    /// `/new [prompt]`: open a new context with `prompt` (may be empty).
    New { prompt: String },
    /// `/handoff [instruction]` or `/compact [instruction]`: the agent
    /// writes the prompt, steered by `instruction`.
    Handoff { instruction: String },
}

/// The built-in commands with their slash-menu descriptions, for frontends.
/// A skill of the same name is shadowed by these.
pub const COMMANDS: &[(&str, &str)] = &[
    ("new", "Start a new context with a prompt"),
    (
        "handoff",
        "Let the agent write a handoff prompt, then start a new context with it",
    ),
    ("compact", "Alias for /handoff"),
];

/// Whether `name` (without the slash) is one of [`COMMANDS`].
pub fn is_command(name: &str) -> bool {
    COMMANDS.iter().any(|(command, _)| *command == name)
}

impl NewContextCommand {
    /// The command a message starts with, if any.
    pub fn parse(text: &str) -> Option<Self> {
        let (name, argument) = crate::skills::parse_skill_trigger(text)?;
        let argument = argument.to_string();
        match name {
            "new" => Some(Self::New { prompt: argument }),
            "handoff" | "compact" => Some(Self::Handoff {
                instruction: argument,
            }),
            _ => None,
        }
    }
}

/// A `/new` or `/handoff` message sent while the agent was running. It
/// cannot join the queued message, which the running agent reads as part of
/// its turn; it waits in a slot of its own until the run ends. Then it
/// starts like a command sent to the idle session, or, if the run was
/// stopped or failed, goes back to the composer.
pub(crate) struct WaitingCommand {
    message: String,
    attachments: Vec<crate::persistence::DraftAttachment>,
    run_ended: oneshot::Sender<EndedRun>,
}

/// A [`WaitingCommand`] whose run has ended.
#[derive(Debug)]
pub(crate) struct EndedRun {
    pub(crate) message: String,
    pub(crate) attachments: Vec<crate::persistence::DraftAttachment>,
    /// Whether the run ended normally: neither stopped nor failed.
    pub(crate) finished: bool,
}

impl WaitingCommand {
    /// The command with the receiver that learns how the run ended. Dropping
    /// the command unsettled (taken back for editing, session deleted)
    /// closes the receiver.
    pub(crate) fn new(
        message: String,
        attachments: Vec<crate::persistence::DraftAttachment>,
    ) -> (Self, oneshot::Receiver<EndedRun>) {
        let (run_ended, receiver) = oneshot::channel();
        let command = Self {
            message,
            attachments,
            run_ended,
        };
        (command, receiver)
    }

    /// The typed text, for the pending-message summary.
    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    /// Taken out of its slot by a caller that starts it itself; the
    /// receiver closes.
    pub(crate) fn into_ended(self, finished: bool) -> EndedRun {
        EndedRun {
            message: self.message,
            attachments: self.attachments,
            finished,
        }
    }

    /// The run ended; `finished` says whether it ended normally.
    pub(crate) fn settle(self, finished: bool) {
        let _ = self.run_ended.send(EndedRun {
            message: self.message,
            attachments: self.attachments,
            finished,
        });
    }
}

/// The hidden block appended to a `/handoff` message: the request to write
/// the handoff prompt (see [`crate::injection`]).
pub(crate) fn handoff_request() -> String {
    crate::injection::wrap(
        "handoff-request",
        HANDOFF_PROMPT.replace("{focus}", HANDOFF_FOCUS).trim(),
    )
}

/// Whether `message` is a `/handoff` message carrying the request block.
pub(crate) fn is_handoff_request(message: &llm::Message) -> bool {
    message.role == llm::MessageRole::User
        && matches!(&message.content, llm::MessageContent::Structured(blocks)
            if blocks.iter().any(|block| matches!(block, llm::ContentBlock::Text { text, .. }
                if text.starts_with("<handoff-request>") && crate::injection::is_injection(text))))
}

/// How preparing a handoff ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Prepared {
    /// The prompt to offer in the composer.
    Prompt(String),
    /// Nothing to offer: the agent declined, or writing the prompt failed.
    Nothing,
    /// A user message was queued meanwhile and has been answered instead.
    Answered,
}

/// Write a handoff prompt for the composer while the session is idle,
/// without changing the history: the request is the history plus an
/// appended handoff request.
pub(crate) async fn prepare_handoff(
    agent: &mut Agent,
    pending: &Mutex<Option<Vec<llm::ContentBlock>>>,
) -> Result<Prepared> {
    let request = crate::injection::wrap(
        "handoff-request",
        HANDOFF_PROMPT.replace("{focus}", IDLE_FOCUS).trim(),
    );
    // Background work nobody asked for: a failure is logged, not shown as
    // the session's error.
    let prompt = match agent.generate_handoff(Some(&request)).await {
        Ok(prompt) => Some(prompt),
        Err(error) if error.is::<tools_core::Cancelled>() => return Err(error),
        Err(error) => {
            tracing::warn!("Preparing a handoff failed: {error:#}");
            None
        }
    };
    if pending.lock().unwrap().is_some() {
        agent.run_single_iteration().await?;
        return Ok(Prepared::Answered);
    }
    Ok(match prompt {
        Some(prompt) if !declines_handoff(&prompt) => Prepared::Prompt(prompt),
        _ => Prepared::Nothing,
    })
}

/// Where the new context continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewContextTarget {
    /// Behind a divider in the same session.
    SameSession,
    /// In a new session of the same project.
    NewSession,
}

/// One answer to a [`NewContextTargetRequest`], in display order.
#[derive(Debug, Clone)]
pub struct NewContextTargetOption {
    pub target: NewContextTarget,
    pub label: String,
    pub description: String,
}

/// The question where a new context continues, as shown to frontends.
/// Carried by [`UiEvent::RequestNewContextTarget`] and included in session
/// snapshots so a frontend connecting mid-request can still answer it.
#[derive(Debug, Clone)]
pub struct NewContextTargetRequest {
    /// Identifies the request towards `respond_new_context_target`.
    pub request_id: String,
    pub options: Vec<NewContextTargetOption>,
}

impl NewContextTargetRequest {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let option = |target, label: &str, description: &str| NewContextTargetOption {
            target,
            label: label.to_string(),
            description: description.to_string(),
        };
        Self {
            request_id: format!("new-context-{}", COUNTER.fetch_add(1, Ordering::Relaxed)),
            options: vec![
                option(
                    NewContextTarget::SameSession,
                    "This session",
                    "Continue here, behind a divider",
                ),
                option(
                    NewContextTarget::NewSession,
                    "New session",
                    "Continue in a new session of this project",
                ),
            ],
        }
    }
}

/// The open target question of a session, if any. Dropping it (stop
/// request, new run) cancels the command waiting for the answer.
#[derive(Default)]
pub struct PendingTargetRequest {
    slot: Mutex<Option<(NewContextTargetRequest, oneshot::Sender<NewContextTarget>)>>,
}

impl PendingTargetRequest {
    fn open(&self, request: NewContextTargetRequest) -> oneshot::Receiver<NewContextTarget> {
        let (tx, rx) = oneshot::channel();
        *self.slot.lock().unwrap() = Some((request, tx));
        rx
    }

    /// Feed the user's answer back. Returns false if the request is unknown
    /// (already answered or cancelled).
    pub fn resolve(&self, request_id: &str, target: NewContextTarget) -> bool {
        let mut slot = self.slot.lock().unwrap();
        if slot
            .as_ref()
            .is_none_or(|(request, _)| request.request_id != request_id)
        {
            return false;
        }
        let (_, responder) = slot.take().unwrap();
        responder.send(target).is_ok()
    }

    /// Drop the open request, cancelling the command waiting for it.
    pub fn cancel(&self) {
        self.slot.lock().unwrap().take();
    }

    /// The open request, for session snapshots.
    pub fn snapshot(&self) -> Option<NewContextTargetRequest> {
        self.slot
            .lock()
            .unwrap()
            .as_ref()
            .map(|(request, _)| request.clone())
    }
}

/// Ask the frontends viewing `session_id` where the new context continues.
/// Fails with [`tools_core::Cancelled`] when the request is dropped.
pub(crate) async fn ask_target(
    session_id: &str,
    events: &EventStream,
    pending: &PendingTargetRequest,
) -> Result<NewContextTarget> {
    let request = NewContextTargetRequest::new();
    let answer = pending.open(request.clone());
    // Settles the question on every exit, including a caller that drops
    // this future (e.g. the handoff generation failed meanwhile).
    let _settled = SettleOnDrop {
        session_id,
        request_id: request.request_id.clone(),
        events,
        pending,
    };
    events.publish_ui(session_id, UiEvent::RequestNewContextTarget { request });
    answer.await.map_err(|_| tools_core::Cancelled.into())
}

/// Closes the open question and tells every view it is settled.
struct SettleOnDrop<'a> {
    session_id: &'a str,
    request_id: String,
    events: &'a EventStream,
    pending: &'a PendingTargetRequest,
}

impl Drop for SettleOnDrop<'_> {
    fn drop(&mut self) {
        self.pending.cancel();
        self.events.publish_ui(
            self.session_id,
            UiEvent::NewContextTargetResolved {
                request_id: std::mem::take(&mut self.request_id),
            },
        );
    }
}

/// A run that opens a new context instead of answering a user message.
pub(crate) struct NewContextRun {
    /// The prompt of `/new`; `None` for `/handoff`, whose prompt the agent
    /// writes first (the request is the last message of the history).
    pub prompt: Option<String>,
    /// The attachments sent with the command, which the new context opens
    /// with after the prompt.
    pub attachments: Vec<llm::ContentBlock>,
    /// Receives the prompt when the user chose a new session, which the
    /// service then creates; the run itself only covers this session.
    pub new_session: oneshot::Sender<String>,
}

impl NewContextRun {
    /// Drive the run: get the prompt and the target concurrently, then open
    /// the new context here and continue from it (or from a message queued
    /// meanwhile), or hand the prompt over for a new session. Nothing of
    /// a handoff to a new session stays here: the caller takes the
    /// `/handoff` message back.
    pub(crate) async fn run(
        self,
        agent: &mut Agent,
        target: impl Future<Output = Result<NewContextTarget>>,
        pending: &Mutex<Option<Vec<llm::ContentBlock>>>,
    ) -> Result<NewContextOutcome> {
        let generated = self.prompt.is_none();
        let (prompt, target) = match self.prompt {
            Some(prompt) => (prompt, target.await?),
            None => tokio::try_join!(agent.generate_handoff(None), target)?,
        };
        match target {
            NewContextTarget::SameSession => {
                let opens_with_prompt = !prompt.trim().is_empty() || !self.attachments.is_empty();
                agent.append_new_context(prompt, self.attachments)?;
                if opens_with_prompt || pending.lock().unwrap().is_some() {
                    agent.run_single_iteration().await?;
                    return Ok(NewContextOutcome::Answered);
                }
                Ok(NewContextOutcome::Opened)
            }
            NewContextTarget::NewSession => {
                // The service went away: nobody is left to create the session.
                let _ = self.new_session.send(prompt);
                Ok(NewContextOutcome::HandedOver { generated })
            }
        }
    }
}

/// How a [`NewContextRun`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NewContextOutcome {
    /// The new context opened here and the agent answered in it.
    Answered,
    /// The new context opened here and waits for the user's first message.
    Opened,
    /// The prompt went to a new session; `generated` when `/handoff` wrote
    /// it, so this session still holds the `/handoff` message.
    HandedOver { generated: bool },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_commands() {
        assert_eq!(
            NewContextCommand::parse("/new write the tests"),
            Some(NewContextCommand::New {
                prompt: "write the tests".into()
            })
        );
        assert_eq!(
            NewContextCommand::parse("/new"),
            Some(NewContextCommand::New {
                prompt: String::new()
            })
        );
        assert_eq!(
            NewContextCommand::parse("  /handoff\nfocus on docs\n"),
            Some(NewContextCommand::Handoff {
                instruction: "focus on docs".into()
            })
        );
        assert_eq!(
            NewContextCommand::parse("/compact"),
            Some(NewContextCommand::Handoff {
                instruction: String::new()
            })
        );
        assert_eq!(NewContextCommand::parse("/newer"), None);
        assert_eq!(NewContextCommand::parse("new"), None);
        assert!(is_command("handoff") && !is_command("goal"));
    }

    #[test]
    fn recognizes_the_declined_handoff_in_common_spellings() {
        for reply in [
            "[cancel handoff]",
            "  [cancel handoff]\n",
            "`[cancel handoff]`",
            "cancel handoff",
            "`cancel handoff`",
            "\"[cancel handoff]\"",
            "[Cancel handoff].",
        ] {
            assert!(declines_handoff(reply), "{reply:?}");
        }
        for reply in [
            "Next: write the tests.",
            "Continue with X. If blocked, reply [cancel handoff].",
            "",
        ] {
            assert!(!declines_handoff(reply), "{reply:?}");
        }
    }

    #[test]
    fn handoff_request_is_a_hidden_block_with_the_focus() {
        let request = handoff_request();
        assert!(crate::injection::is_injection(&request));
        assert!(request.contains("`/handoff`"));
        assert!(!request.contains("{focus}"));
    }

    #[tokio::test]
    async fn ask_target_returns_the_answer() {
        let events = EventStream::new();
        let pending = std::sync::Arc::new(PendingTargetRequest::default());
        let mut subscription = events.subscribe();

        let asking = {
            let events = events.clone();
            let pending = pending.clone();
            tokio::spawn(async move { ask_target("s1", &events, &pending).await })
        };
        let request_id = loop {
            let event = subscription.recv().await.unwrap();
            if let crate::session::event_stream::EventPayload::Ui(
                UiEvent::RequestNewContextTarget { request },
            ) = event.payload
            {
                break request.request_id;
            }
        };
        assert_eq!(
            pending.snapshot().map(|request| request.request_id),
            Some(request_id.clone())
        );
        assert!(!pending.resolve("other", NewContextTarget::NewSession));
        assert!(pending.resolve(&request_id, NewContextTarget::NewSession));

        assert_eq!(asking.await.unwrap().unwrap(), NewContextTarget::NewSession);
        assert!(pending.snapshot().is_none());
    }

    #[tokio::test]
    async fn dropping_the_question_settles_it() {
        // E.g. `/handoff`: the generation failed while the question was open.
        let events = EventStream::new();
        let pending = PendingTargetRequest::default();
        let mut subscription = events.subscribe();
        {
            let asking = ask_target("s1", &events, &pending);
            tokio::pin!(asking);
            assert!(futures::poll!(asking.as_mut()).is_pending());
            assert!(pending.snapshot().is_some());
        }

        assert!(pending.snapshot().is_none());
        // The frontends are told to dismiss the prompt.
        loop {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(1), subscription.recv())
                    .await
                    .expect("NewContextTargetResolved")
                    .unwrap();
            if let crate::session::event_stream::EventPayload::Ui(
                UiEvent::NewContextTargetResolved { .. },
            ) = event.payload
            {
                break;
            }
        }
    }

    #[tokio::test]
    async fn ask_target_is_cancelled_when_the_request_is_dropped() {
        let events = EventStream::new();
        let pending = std::sync::Arc::new(PendingTargetRequest::default());
        let asking = {
            let events = events.clone();
            let pending = pending.clone();
            tokio::spawn(async move { ask_target("s1", &events, &pending).await })
        };
        while pending.snapshot().is_none() {
            tokio::task::yield_now().await;
        }
        pending.cancel();

        let error = asking.await.unwrap().unwrap_err();
        assert!(error.is::<tools_core::Cancelled>());
    }
}
