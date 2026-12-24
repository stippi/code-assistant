//! Session-layer question mediation for the `ask_question` tool: the agent
//! poses up to four multiple-choice questions, the request travels through
//! the broadcast [`EventStream`] to whatever frontend views the session, and
//! the answers come back via
//! [`crate::session::SessionService::answer_questions`].
//!
//! Mirrors the permission flow in [`crate::session::permissions`]: open
//! requests are included in session snapshots and are cancelled when the
//! user stops the agent or a new run starts.
//!
//! Besides the frontend's form, answers can come from elsewhere (the voice
//! agent): [`PendingQuestions::answer`] checks them against the open request
//! first ([`UserQuestionRequest::check_answers`]), and [`OptionChoice`]
//! names an option by label or number the way a speaker would.
//!
//! [`EventStream`]: crate::session::event_stream::EventStream

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::oneshot;

/// Maximum number of questions per request.
pub const MAX_QUESTIONS: usize = 4;
/// Minimum and maximum number of options per question.
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 4;

/// One selectable answer to a question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// One multiple-choice question posed by the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserQuestion {
    pub question: String,
    /// Short label (a few words) frontends can show as a tab or chip.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub header: String,
    pub options: Vec<QuestionOption>,
    /// Checkboxes when true, radio buttons otherwise.
    #[serde(default)]
    pub multi_select: bool,
}

/// The user's answer to one question.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    /// Labels of the selected options, in option order.
    #[serde(default)]
    pub selected: Vec<String>,
    /// Free-text comment; may stand in for a selection ("other").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub comment: String,
}

/// A question request as shown to frontends. Carried by
/// [`crate::ui::UiEvent::RequestUserQuestions`] and included in session
/// snapshots so a frontend connecting mid-request can still answer it.
#[derive(Debug, Clone)]
pub struct UserQuestionRequest {
    /// Identifies the request towards `answer_questions`.
    pub request_id: String,
    /// The `ask_question` tool invocation this request belongs to.
    pub tool_id: Option<String>,
    pub questions: Vec<UserQuestion>,
}

impl UserQuestionRequest {
    pub fn new(tool_id: Option<String>, questions: Vec<UserQuestion>) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        Self {
            request_id: format!("question-{}", COUNTER.fetch_add(1, Ordering::Relaxed)),
            tool_id,
            questions,
        }
    }
}

impl UserQuestion {
    /// Check one answer against this question and return it with the
    /// selection in option order. Every label must name an option (exact
    /// match), a single-select question takes at most one, and an answer
    /// needs a selection or a comment (the comment stands for "other").
    pub fn check_answer(&self, answer: &QuestionAnswer) -> Result<QuestionAnswer> {
        for label in &answer.selected {
            if !self.options.iter().any(|option| &option.label == label) {
                bail!(
                    "'{label}' is not an option; the options are: {}",
                    self.option_labels()
                );
            }
        }
        let selected: Vec<String> = self
            .options
            .iter()
            .filter(|option| answer.selected.contains(&option.label))
            .map(|option| option.label.clone())
            .collect();
        if !self.multi_select && selected.len() > 1 {
            bail!("only one option can be chosen");
        }
        let comment = answer.comment.trim().to_string();
        if selected.is_empty() && comment.is_empty() {
            bail!("choose an option or give a comment");
        }
        Ok(QuestionAnswer { selected, comment })
    }

    /// The option a choice names.
    pub fn option_for(&self, choice: &OptionChoice) -> Result<&QuestionOption> {
        match choice {
            OptionChoice::Number(number) => number
                .checked_sub(1)
                .and_then(|index| self.options.get(index))
                .ok_or_else(|| {
                    anyhow!(
                        "there is no option {number}; the options are numbered 1 to {}",
                        self.options.len()
                    )
                }),
            OptionChoice::Label(label) => {
                let wanted = label.trim();
                self.options
                    .iter()
                    .find(|option| option.label == wanted)
                    .or_else(|| {
                        self.options
                            .iter()
                            .find(|option| option.label.trim().eq_ignore_ascii_case(wanted))
                    })
                    .or_else(|| {
                        // "2" spoken as text still means the number.
                        wanted
                            .parse::<usize>()
                            .ok()
                            .and_then(|number| number.checked_sub(1))
                            .and_then(|index| self.options.get(index))
                    })
                    .ok_or_else(|| {
                        anyhow!(
                            "'{wanted}' is not an option; the options are: {}",
                            self.option_labels()
                        )
                    })
            }
        }
    }

    fn option_labels(&self) -> String {
        self.options
            .iter()
            .map(|option| format!("'{}'", option.label))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// An option named the way a speaker or another agent would: by its label
/// (case does not matter) or by its number, counted from 1.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum OptionChoice {
    Number(usize),
    Label(String),
}

impl UserQuestionRequest {
    /// Check a full set of answers, one per question in question order
    /// (see [`UserQuestion::check_answer`]). Returns them normalised.
    pub fn check_answers(&self, answers: &[QuestionAnswer]) -> Result<Vec<QuestionAnswer>> {
        if answers.len() != self.questions.len() {
            bail!(
                "expected {} answer(s), one per question, got {}",
                self.questions.len(),
                answers.len()
            );
        }
        self.questions
            .iter()
            .zip(answers)
            .enumerate()
            .map(|(index, (question, answer))| {
                question
                    .check_answer(answer)
                    .map_err(|e| anyhow!("question {} ({}): {e}", index + 1, question.question))
            })
            .collect()
    }
}

/// How a question request ended.
#[derive(Debug, Clone, PartialEq)]
pub enum QuestionOutcome {
    /// One answer per question, in question order.
    Answered(Vec<QuestionAnswer>),
    /// The user dismissed the questions without answering.
    Declined,
    /// The request was dropped (agent stopped or a new run started).
    Cancelled,
}

/// Pending question requests of one session, keyed by request id.
///
/// Dropping an entry (e.g. `cancel_all` on stop) resolves the waiter as
/// [`QuestionOutcome::Cancelled`].
#[derive(Default)]
pub struct PendingQuestions {
    entries: Mutex<HashMap<String, PendingEntry>>,
    /// Insertion counter, so requests list oldest first.
    next_order: AtomicU64,
}

struct PendingEntry {
    responder: oneshot::Sender<QuestionOutcome>,
    request: UserQuestionRequest,
    order: u64,
}

impl PendingQuestions {
    pub(crate) fn insert(
        &self,
        request: UserQuestionRequest,
    ) -> oneshot::Receiver<QuestionOutcome> {
        let (tx, rx) = oneshot::channel();
        let order = self.next_order.fetch_add(1, Ordering::Relaxed);
        self.entries.lock().unwrap().insert(
            request.request_id.clone(),
            PendingEntry {
                responder: tx,
                request,
                order,
            },
        );
        rx
    }

    /// Feed the user's answers back to the waiting agent. Returns false if
    /// the request is unknown (already settled).
    pub fn resolve(&self, request_id: &str, outcome: QuestionOutcome) -> bool {
        match self.entries.lock().unwrap().remove(request_id) {
            Some(entry) => entry.responder.send(outcome).is_ok(),
            None => false,
        }
    }

    /// Answer an open request after checking the answers against it
    /// ([`UserQuestionRequest::check_answers`]). Fails, and leaves the
    /// request open, when the answers do not fit; fails when the request is
    /// no longer open. The waiter gets exactly what a frontend's answer
    /// would give it; the normalised answers it got are returned.
    pub fn answer(
        &self,
        request_id: &str,
        answers: &[QuestionAnswer],
    ) -> Result<Vec<QuestionAnswer>> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.get(request_id).ok_or_else(|| {
            anyhow!("the questions {request_id} are no longer open (answered, skipped or stopped)")
        })?;
        let answers = entry.request.check_answers(answers)?;
        let entry = entries.remove(request_id).expect("checked above");
        entry
            .responder
            .send(QuestionOutcome::Answered(answers.clone()))
            .map_err(|_| anyhow!("the agent stopped waiting for the answers"))?;
        Ok(answers)
    }

    /// Drop all pending requests, resolving their waiters as cancelled.
    pub fn cancel_all(&self) {
        self.entries.lock().unwrap().clear();
    }

    /// The currently open requests, oldest first, for session snapshots.
    pub fn snapshot(&self) -> Vec<UserQuestionRequest> {
        let entries = self.entries.lock().unwrap();
        let mut open: Vec<&PendingEntry> = entries.values().collect();
        open.sort_by_key(|entry| entry.order);
        open.into_iter()
            .map(|entry| entry.request.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> UserQuestionRequest {
        UserQuestionRequest::new(
            None,
            vec![UserQuestion {
                question: "Which?".to_string(),
                header: String::new(),
                options: vec![],
                multi_select: false,
            }],
        )
    }

    #[tokio::test]
    async fn resolve_feeds_answers_to_waiter() {
        let pending = PendingQuestions::default();
        let request = request();
        let id = request.request_id.clone();
        let rx = pending.insert(request);
        let answers = vec![QuestionAnswer {
            selected: vec!["A".to_string()],
            comment: "because".to_string(),
        }];
        assert!(pending.resolve(&id, QuestionOutcome::Answered(answers.clone())));
        assert_eq!(rx.await.unwrap(), QuestionOutcome::Answered(answers));
        assert!(!pending.resolve(&id, QuestionOutcome::Declined));
    }

    #[tokio::test]
    async fn cancel_all_drops_waiters() {
        let pending = PendingQuestions::default();
        let rx = pending.insert(request());
        assert_eq!(pending.snapshot().len(), 1);
        pending.cancel_all();
        assert!(pending.snapshot().is_empty());
        assert!(rx.await.is_err());
    }

    fn choice(question: &str, labels: &[&str], multi_select: bool) -> UserQuestion {
        UserQuestion {
            question: question.to_string(),
            header: String::new(),
            options: labels
                .iter()
                .map(|label| QuestionOption {
                    label: label.to_string(),
                    description: String::new(),
                })
                .collect(),
            multi_select,
        }
    }

    fn answer(selected: &[&str], comment: &str) -> QuestionAnswer {
        QuestionAnswer {
            selected: selected.iter().map(|s| s.to_string()).collect(),
            comment: comment.to_string(),
        }
    }

    #[test]
    fn answers_are_checked_against_their_question() {
        let single = choice("Which database?", &["Postgres", "SQLite"], false);
        assert_eq!(
            single
                .check_answer(&answer(&["SQLite"], " embedded "))
                .unwrap(),
            answer(&["SQLite"], "embedded")
        );
        let error = single.check_answer(&answer(&["MySQL"], "")).unwrap_err();
        assert!(error.to_string().contains("'MySQL' is not an option"));
        assert!(
            single
                .check_answer(&answer(&["Postgres", "SQLite"], ""))
                .is_err()
        );
        assert!(single.check_answer(&answer(&[], "  ")).is_err());
        // A comment alone stands for "other".
        assert_eq!(
            single.check_answer(&answer(&[], "neither")).unwrap(),
            answer(&[], "neither")
        );

        let multi = choice("Which targets?", &["macOS", "Linux", "Windows"], true);
        // The selection comes back in option order, without duplicates.
        assert_eq!(
            multi
                .check_answer(&answer(&["Windows", "macOS", "Windows"], ""))
                .unwrap(),
            answer(&["macOS", "Windows"], "")
        );
    }

    #[test]
    fn options_are_found_by_label_or_number() {
        let question = choice("Which?", &["Postgres", "SQLite"], false);
        let label = |choice: OptionChoice| question.option_for(&choice).map(|o| o.label.clone());
        assert_eq!(label(OptionChoice::Number(2)).unwrap(), "SQLite");
        assert_eq!(
            label(OptionChoice::Label("sqlite ".into())).unwrap(),
            "SQLite"
        );
        assert_eq!(label(OptionChoice::Label("1".into())).unwrap(), "Postgres");
        assert!(label(OptionChoice::Number(0)).is_err());
        assert!(label(OptionChoice::Number(3)).is_err());
        assert!(label(OptionChoice::Label("MySQL".into())).is_err());

        let parsed: Vec<OptionChoice> = serde_json::from_str(r#"[2, "SQLite"]"#).unwrap();
        assert_eq!(
            parsed,
            vec![
                OptionChoice::Number(2),
                OptionChoice::Label("SQLite".into())
            ]
        );
    }

    #[tokio::test]
    async fn answering_checks_first_and_settles_once() {
        let pending = PendingQuestions::default();
        let request = UserQuestionRequest::new(
            None,
            vec![
                choice("Which database?", &["Postgres", "SQLite"], false),
                choice("Which targets?", &["macOS", "Linux"], true),
            ],
        );
        let id = request.request_id.clone();
        let mut rx = pending.insert(request);

        // One answer short: refused, nothing sent, still open.
        assert!(pending.answer(&id, &[answer(&["SQLite"], "")]).is_err());
        assert!(rx.try_recv().is_err());
        let error = pending
            .answer(&id, &[answer(&["SQLite"], ""), answer(&["BSD"], "")])
            .unwrap_err();
        assert!(error.to_string().contains("question 2"), "{error}");
        assert_eq!(pending.snapshot().len(), 1);

        let answers = [answer(&["SQLite"], ""), answer(&["Linux", "macOS"], "")];
        pending.answer(&id, &answers).unwrap();
        assert_eq!(
            rx.await.unwrap(),
            QuestionOutcome::Answered(vec![
                answer(&["SQLite"], ""),
                answer(&["macOS", "Linux"], "")
            ])
        );
        let error = pending.answer(&id, &answers).unwrap_err();
        assert!(error.to_string().contains("no longer open"));
    }

    #[test]
    fn snapshot_lists_oldest_first() {
        let pending = PendingQuestions::default();
        let ids: Vec<String> = (0..5)
            .map(|_| {
                let request = request();
                let id = request.request_id.clone();
                drop(pending.insert(request));
                id
            })
            .collect();
        let listed: Vec<String> = pending
            .snapshot()
            .into_iter()
            .map(|request| request.request_id)
            .collect();
        assert_eq!(listed, ids);
    }
}
