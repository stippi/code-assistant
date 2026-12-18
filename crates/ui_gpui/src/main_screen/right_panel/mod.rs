//! The right sidebar's views.
//!
//! The sidebar hosts the [`review_view::ReviewView`], the project's files
//! ([`files_view::FilesView`]), the session's pull request
//! ([`pull_request::PullRequestPanel`]), the user's own terminal
//! ([`user_terminal::UserTerminalPanel`]) and, with the `browser-panel`
//! feature, the agent's browser ([`browser::BrowserPanel`]). The title bar
//! switches between them ([`RightPanelView::ALL`]). The shown view is
//! remembered per session.

#[cfg(feature = "browser-panel")]
mod browser;
mod code_view;
mod file_filter;
mod file_renderers;
mod file_viewer;
pub mod files_view;
mod line_selection;
pub mod pull_request;
mod repo_picker;
pub mod review_view;
pub mod user_terminal;

pub use crate::comments::CommentChange;
use code_assistant_core::line_comments::LineComment;
use files_view::FilesView;
use gpui_kit::{Context, Entity, FocusHandle, Focusable, Render, Window, div, prelude::*};
use pull_request::PullRequestPanel;
use review_view::ReviewView;
use user_terminal::UserTerminalPanel;

/// Which view the right panel is currently showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RightPanelView {
    Review,
    Files,
    PullRequest,
    Terminal,
    #[cfg(feature = "browser-panel")]
    Browser,
}

impl RightPanelView {
    /// Every view with its label, in switch order.
    pub const ALL: &[(RightPanelView, &'static str)] = &[
        (RightPanelView::Review, "Review"),
        (RightPanelView::Files, "Files"),
        (RightPanelView::PullRequest, "PR"),
        (RightPanelView::Terminal, "Terminal"),
        #[cfg(feature = "browser-panel")]
        (RightPanelView::Browser, "Browser"),
    ];

    /// Stable string used for persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            RightPanelView::Review => "review",
            RightPanelView::Files => "files",
            RightPanelView::PullRequest => "pull-request",
            RightPanelView::Terminal => "terminal",
            #[cfg(feature = "browser-panel")]
            RightPanelView::Browser => "browser",
        }
    }

    /// Parse a persisted string back into a view (defaults to `Review`).
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "files" => RightPanelView::Files,
            "pull-request" => RightPanelView::PullRequest,
            "terminal" => RightPanelView::Terminal,
            #[cfg(feature = "browser-panel")]
            "browser" => RightPanelView::Browser,
            _ => RightPanelView::Review,
        }
    }
}

pub struct RightPanel {
    active_view: RightPanelView,
    review_view: Entity<ReviewView>,
    files_view: Entity<FilesView>,
    pull_request: Entity<PullRequestPanel>,
    terminal: Entity<UserTerminalPanel>,
    #[cfg(feature = "browser-panel")]
    browser: Entity<browser::BrowserPanel>,
    session_id: Option<String>,
    #[cfg(feature = "browser-panel")]
    _browser_events: gpui_kit::Subscription,
    _comment_subscriptions: Vec<gpui_kit::Subscription>,
    focus_handle: FocusHandle,
}

/// The views report comment edits; the main screen applies them to the
/// composer, which owns the draft's comments.
impl gpui_kit::EventEmitter<CommentChange> for RightPanel {}

impl RightPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let review_view = cx.new(|cx| ReviewView::new(window, cx));
        let files_view = cx.new(|cx| FilesView::new(window, cx));
        let pull_request = cx.new(|cx| PullRequestPanel::new(window, cx));
        let terminal = cx.new(UserTerminalPanel::new);
        let comment_subscriptions = vec![
            cx.subscribe(&files_view, |_, _, change: &CommentChange, cx| {
                cx.emit(change.clone())
            }),
        ];
        #[cfg(feature = "browser-panel")]
        let browser = cx.new(browser::BrowserPanel::new);
        Self {
            active_view: RightPanelView::Review,
            review_view,
            files_view,
            pull_request,
            terminal,
            #[cfg(feature = "browser-panel")]
            _browser_events: cx.subscribe(&browser, |this, _, event, cx| match event {
                // The agent started browsing: show it.
                browser::BrowserPanelEvent::BrowserOpened => {
                    this.set_active_view(RightPanelView::Browser, cx)
                }
            }),
            #[cfg(feature = "browser-panel")]
            browser,
            session_id: None,
            _comment_subscriptions: comment_subscriptions,
            focus_handle: cx.focus_handle(),
        }
    }

    /// The draft's comments, for the views' markers.
    pub fn set_comments(&mut self, comments: Vec<LineComment>, cx: &mut Context<Self>) {
        self.files_view
            .update(cx, |v, cx| v.set_comments(comments.clone(), cx));
        self.review_view
            .update(cx, |v, cx| v.set_comments(comments, cx));
    }

    /// The file the Files view shows, if any.
    #[cfg(test)]
    pub fn files_open_path(&self, cx: &gpui_kit::App) -> Option<String> {
        self.files_view
            .read(cx)
            .viewer()
            .read(cx)
            .path()
            .map(str::to_owned)
    }

    /// Show `path` (project-relative or absolute) in the Files view, with
    /// `line` (1-based) selected when given.
    pub fn open_file(&mut self, path: String, line: Option<usize>, cx: &mut Context<Self>) {
        self.set_active_view(RightPanelView::Files, cx);
        self.files_view
            .update(cx, |v, cx| v.open_path(path, line, cx));
    }

    /// Show the terminal with `command` (suggested by tool call `tool_id`)
    /// in its prompt, for the user to run.
    pub fn insert_suggested_command(
        &mut self,
        tool_id: String,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_active_view(RightPanelView::Terminal, cx);
        self.terminal.update(cx, |terminal, cx| {
            terminal.insert_suggestion(tool_id, command, window, cx)
        });
    }

    /// Show where `comment` was made and open it for editing.
    pub fn reveal_comment(&mut self, comment: LineComment, cx: &mut Context<Self>) {
        if comment.in_diff {
            self.set_active_view(RightPanelView::Review, cx);
            self.review_view
                .update(cx, |v, cx| v.reveal_comment(comment, cx));
        } else {
            self.set_active_view(RightPanelView::Files, cx);
            self.files_view
                .update(cx, |v, cx| v.reveal_comment(comment, cx));
        }
    }

    pub fn active_view(&self) -> RightPanelView {
        self.active_view
    }

    pub fn set_active_view(&mut self, view: RightPanelView, cx: &mut Context<Self>) {
        if self.active_view == view {
            return;
        }
        self.active_view = view;
        if let Some(session_id) = &self.session_id {
            crate::shared::ui_state::update(cx, |store| {
                store.set_right_panel_view(session_id, view.as_str())
            });
        }
        self.sync_view_sessions(cx);
        cx.notify();
    }

    /// Point the views at a session.
    pub fn set_session(&mut self, session_id: Option<String>, cx: &mut Context<Self>) {
        self.active_view = session_id
            .as_deref()
            .and_then(|id| {
                crate::shared::ui_state::read(cx, |store| store.get_right_panel_view(id)).flatten()
            })
            .map_or(RightPanelView::Review, |view| {
                RightPanelView::from_str(&view)
            });
        self.session_id = session_id.clone();
        #[cfg(feature = "browser-panel")]
        self.browser.update(cx, |browser, cx| {
            browser.set_session(session_id.clone(), cx)
        });
        self.sync_view_sessions(cx);
        self.review_view
            .update(cx, |v, cx| v.set_session(session_id, cx));
        cx.notify();
    }

    /// The Files and Pull request views follow the session only while
    /// shown, so a hidden one neither lists, watches nor polls; the terminal
    /// starts a session's shell only once shown.
    fn sync_view_sessions(&mut self, cx: &mut Context<Self>) {
        let shown = |view| {
            (self.active_view == view)
                .then(|| self.session_id.clone())
                .flatten()
        };
        let (files, pull_request) = (
            shown(RightPanelView::Files),
            shown(RightPanelView::PullRequest),
        );
        self.files_view
            .update(cx, |view, cx| view.set_session(files, cx));
        self.pull_request
            .update(cx, |view, cx| view.set_session(pull_request, cx));
        let terminal_shown = self.active_view == RightPanelView::Terminal;
        let session_id = self.session_id.clone();
        self.terminal.update(cx, |view, cx| {
            view.set_session(session_id, terminal_shown, cx)
        });
    }

    /// Re-request data for the active view.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.review_view.update(cx, |v, cx| v.reload(cx));
        match self.active_view {
            RightPanelView::Files => self.files_view.update(cx, |v, cx| v.reload(cx)),
            RightPanelView::PullRequest => self.pull_request.update(cx, |v, cx| v.reload(cx)),
            _ => {}
        }
    }
}

impl Focusable for RightPanel {
    fn focus_handle(&self, _cx: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for RightPanel {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.active_view {
            RightPanelView::Review => self.review_view.clone().into_any_element(),
            RightPanelView::Files => self.files_view.clone().into_any_element(),
            RightPanelView::PullRequest => self.pull_request.clone().into_any_element(),
            RightPanelView::Terminal => self.terminal.clone().into_any_element(),
            #[cfg(feature = "browser-panel")]
            RightPanelView::Browser => self.browser.clone().into_any_element(),
        };
        div().size_full().child(body)
    }
}
