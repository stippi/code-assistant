//! Draft message persistence.
//!
//! Manages per-session draft text and attachments, using an in-memory cache
//! backed by the injected [`DraftStore`](code_assistant_core::persistence::DraftStore)
//! for persistence across restarts.

use super::super::Gpui;
use code_assistant_core::persistence::{DraftAttachment, MessageEdit, SessionDraft};
use code_assistant_core::ui::UiEvent;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tracing::warn;

struct PendingDraft {
    message: String,
    attachments: Arc<Vec<DraftAttachment>>,
    editing: Option<MessageEdit>,
}

impl PendingDraft {
    fn snapshot(&self, session_id: &str) -> SessionDraft {
        SessionDraft {
            session_id: session_id.to_owned(),
            message: self.message.clone(),
            attachments: self.attachments.as_ref().clone(),
            editing: self.editing,
        }
    }
}

#[derive(Default)]
pub(crate) struct DraftWrites {
    pending: Mutex<HashMap<String, Arc<PendingDraft>>>,
    // Serializes disk operations only. Typing never takes this lock.
    writer: Mutex<()>,
    failed: Mutex<HashMap<String, Arc<PendingDraft>>>,
}

/// `returned` in front of `typed`, with a blank line between them.
pub(crate) fn join_drafts(returned: &str, typed: &str) -> String {
    match (returned.trim().is_empty(), typed.trim().is_empty()) {
        (_, true) => returned.to_string(),
        (true, false) => typed.to_string(),
        (false, false) => format!("{returned}\n\n{typed}"),
    }
}

impl Gpui {
    /// Give a message the session did not take back to its composer, in
    /// front of what the user has typed since, so it is not lost (see
    /// [`UiEvent::DraftReturned`]). The viewed session's composer picks it
    /// up when it next renders; another session finds it in its draft.
    pub(crate) fn return_draft(
        &self,
        session_id: &str,
        text: String,
        attachments: Vec<DraftAttachment>,
    ) {
        if self.is_current_session(session_id) {
            {
                let mut returned = self.returned_draft.lock().unwrap();
                match returned.as_mut() {
                    Some((id, earlier, earlier_attachments)) if id == session_id => {
                        *earlier = join_drafts(earlier, &text);
                        earlier_attachments.extend(attachments.iter().cloned());
                    }
                    _ => {
                        *returned =
                            Some((session_id.to_string(), text.clone(), attachments.clone()))
                    }
                }
            }
            // Wakes the main screen to pick it up.
            self.push_event(UiEvent::DraftReturned { text, attachments });
            return;
        }
        let (typed, typed_attachments, editing) = self
            .load_draft_for_session(session_id)
            .map(|draft| (draft.message, draft.attachments, draft.editing))
            .unwrap_or_default();
        let mut all = attachments;
        all.extend(typed_attachments);
        self.save_draft_for_session(session_id, &join_drafts(&text, &typed), &all, editing);
    }

    /// Take the message given back to `session_id`'s composer, if any.
    pub(crate) fn take_returned_draft(
        &self,
        session_id: &str,
    ) -> Option<(String, Vec<DraftAttachment>)> {
        let mut returned = self.returned_draft.lock().unwrap();
        if returned.as_ref().is_some_and(|(id, _, _)| id == session_id) {
            return returned
                .take()
                .map(|(_, text, attachments)| (text, attachments));
        }
        None
    }

    /// Save draft text, attachments and edit state for a session.
    ///
    /// `editing` is `Some(_)` when the user is editing an existing message.
    /// Persisting it lets the editing banner and truncated
    /// transcript be restored when the session is reconnected.
    ///
    /// Updates the in-memory cache immediately and schedules an async store write.
    pub fn save_draft_for_session(
        &self,
        session_id: &str,
        content: &str,
        attachments: &[DraftAttachment],
        editing: Option<MessageEdit>,
    ) {
        self.queue_draft(session_id, content, Arc::new(attachments.to_vec()), editing);
    }

    pub(crate) fn queue_draft(
        &self,
        session_id: &str,
        content: &str,
        attachments: Arc<Vec<DraftAttachment>>,
        editing: Option<MessageEdit>,
    ) {
        let empty = content.is_empty() && attachments.is_empty() && editing.is_none();
        let draft = Arc::new(PendingDraft {
            message: content.to_owned(),
            attachments,
            editing,
        });
        let mut pending = self.draft_writes.pending.lock().unwrap();
        let mut cache = self.session_drafts.lock().unwrap();
        if empty {
            cache.remove(session_id);
        } else {
            cache.insert(session_id.to_owned(), content.to_owned());
        }
        let first = pending.insert(session_id.to_owned(), draft).is_none();
        drop(cache);
        drop(pending);
        // One timer per burst. Keep saving during continuous typing and
        // expedite a clear so a sent draft disappears promptly.
        if (first || empty)
            && let Some(executor) = self.background_executor.lock().unwrap().clone()
        {
            let session_id = session_id.to_owned();
            let gpui = self.clone();
            let timer = executor.timer(if empty {
                std::time::Duration::ZERO
            } else {
                std::time::Duration::from_millis(250)
            });
            executor
                .spawn(async move {
                    timer.await;
                    gpui.flush_draft(&session_id);
                })
                .detach();
        }
    }

    fn flush_draft(&self, session_id: &str) {
        let writes = &self.draft_writes;
        let _writer = writes.writer.lock().unwrap();
        let Some(pending) = writes.pending.lock().unwrap().get(session_id).cloned() else {
            return;
        };
        let draft = pending.snapshot(session_id);
        let result = if draft.is_empty() {
            self.stores.drafts.delete(session_id)
        } else {
            self.stores.drafts.save(&draft)
        };
        {
            let mut failed = writes.failed.lock().unwrap();
            if let Err(e) = result {
                warn!("Failed to persist draft for session {session_id}: {e}");
                failed.insert(session_id.to_owned(), pending.clone());
            } else {
                failed.remove(session_id);
            }
        }
        let mut queue = writes.pending.lock().unwrap();
        if queue
            .get(session_id)
            .is_some_and(|latest| Arc::ptr_eq(latest, &pending))
        {
            queue.remove(session_id);
        } else {
            // An edit landed during I/O. It joined this writer's batch.
            drop(queue);
            drop(_writer);
            let gpui = self.clone();
            let id = session_id.to_owned();
            self.dispatch(async move { gpui.flush_draft(&id) });
        }
    }

    pub(crate) fn flush_drafts(&self) {
        let sessions: Vec<_> = self
            .draft_writes
            .pending
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        for session in sessions {
            self.flush_draft(&session);
        }
    }

    /// The pending snapshot includes clears and edits that have not yet
    /// reached disk. Never restore an older draft over those changes.
    pub fn load_draft_for_session(&self, session_id: &str) -> Option<SessionDraft> {
        let pending = self
            .draft_writes
            .pending
            .lock()
            .unwrap()
            .get(session_id)
            .cloned();
        if let Some(pending) = pending.or_else(|| {
            self.draft_writes
                .failed
                .lock()
                .unwrap()
                .get(session_id)
                .cloned()
        }) {
            let draft = pending.snapshot(session_id);
            return (!draft.is_empty()).then_some(draft);
        }
        match self.stores.drafts.load(session_id) {
            Ok(Some(draft)) => {
                self.session_drafts
                    .lock()
                    .unwrap()
                    .insert(session_id.to_owned(), draft.message.clone());
                return Some(draft);
            }
            Ok(None) => {}
            Err(e) => warn!("Failed to load draft for session {session_id}: {e}"),
        }
        self.session_drafts
            .lock()
            .unwrap()
            .get(session_id)
            .map(|message| SessionDraft {
                session_id: session_id.to_owned(),
                message: message.clone(),
                attachments: Vec::new(),
                editing: None,
            })
    }

    pub fn clear_draft_for_session(&self, session_id: &str) {
        self.queue_draft(session_id, "", Arc::default(), None);
    }
}
