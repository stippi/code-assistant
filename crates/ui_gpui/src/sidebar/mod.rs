//! The session sidebar: two views of the same sessions.
//!
//! The inbox holds every session that is not settled, across projects. A
//! session enters it at the top; after that only the user moves it, by
//! dragging (see [`session_order`]). Activity does not move rows; what a
//! session needs from the user shows as emphasis (see [`SessionListItem`]).
//! The projects view holds every session, settled or not, in its project's
//! folder; folders keep a stable order the user rearranges by dragging. The
//! header switches between the two ("Active" and "Projects"); its buttons start a session (a picker
//! asks where) and add a project.

mod project_order;
mod project_picker;
mod projects_view;
mod session_item;
mod session_order;

pub use session_item::{SessionListItem, SessionListItemEvent};

use crate::shared::segmented_switch::segmented_switch;
use crate::shared::settings::SidebarView;
use code_assistant_core::persistence::ChatMetadata;
use code_assistant_core::session::instance::SessionActivityState;
use code_assistant_core::session::lifecycle::{AwaitingUser, SessionLifecycle};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, Icon, Sizable, Size};
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, Pixels, SharedString, StatefulInteractiveElement, Styled, Subscription,
    Window, div, prelude::*, px,
};
use project_picker::{ProjectPicker, ProjectPickerEvent, animated_surface};
use projects_view::ProjectFolder;
use std::collections::{HashMap, HashSet};
use std::time::SystemTime;
use tracing::debug;

/// The sidebar's width, which follows the UI font size. Whole pixels, like
/// every width beside the message list (see its `messages` container).
pub fn sidebar_width(cx: &App) -> Pixels {
    px((cx.theme().font_size / px(16.) * 260.).round())
}

/// Events emitted by the SessionSidebar component
#[derive(Clone, Debug)]
pub enum SessionSidebarEvent {
    /// User selected a specific chat session
    SessionSelected { session_id: String },
    /// User requested deletion of a chat session
    SessionDeleteRequested { session_id: String },
    /// User settled a session: it leaves the inbox
    SessionSettleRequested { session_id: String },
    /// User pulled a settled session back into the inbox
    SessionUnsettleRequested { session_id: String },
    /// User requested creation of a new chat session in a specific project
    NewSessionRequested {
        name: Option<String>,
        initial_project: Option<String>,
    },
    /// User clicked "New project" in the header
    AddProjectRequested,
    /// User saved a temporary project to projects.json
    PersistProjectRequested { project_name: String },
}

pub struct SessionSidebar {
    sessions: Vec<ChatMetadata>,
    /// Whether a session list arrived yet; until then no project is new.
    sessions_loaded: bool,
    /// Whether `sessions` came from a complete listing. Before the first
    /// one it may hold only the sessions loaded so far, so a session it
    /// lacks may still exist and keeps its place in the inbox order.
    sessions_listed: bool,
    lifecycles: HashMap<String, SessionLifecycle>,
    /// Row entities by session id, shared by both views.
    items: HashMap<String, Entity<SessionListItem>>,
    /// Unsettled sessions in display order.
    inbox: Vec<Entity<SessionListItem>>,
    inbox_list: gpui_kit::ListState,
    /// Stored inbox order: session ids, as the user arranged them.
    inbox_order: Vec<String>,
    /// Project folders in display order, "No project" last.
    folders: Vec<ProjectFolder>,
    view: SidebarView,
    /// Stored folder order; may name projects that are gone.
    project_order: Vec<String>,
    collapsed_projects: HashSet<String>,
    /// Folders showing all their sessions after "Show more".
    expanded_lists: HashSet<String>,
    hovered_folder: Option<String>,
    /// Project names that are persisted in projects.json.
    /// Projects not in this set are "temporary".
    persisted_projects: HashSet<String>,
    /// The header's project picker for new sessions.
    project_picker: Entity<ProjectPicker>,
    picker_open: bool,

    selected_session_id: Option<String>,
    focus_handle: FocusHandle,
    activity_states: HashMap<String, SessionActivityState>,
    /// When each session's next wakeup fires, for sessions with one to fire.
    next_wakeups: HashMap<String, chrono::DateTime<chrono::Utc>>,
    /// How many monitors run per session, for sessions with any.
    monitors: HashMap<String, usize>,
    awaiting_user: HashMap<String, AwaitingUser>,
    _item_subscriptions: Vec<Subscription>,
    _picker_subscription: Subscription,
}

impl SessionSidebar {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project_picker = cx.new(|cx| ProjectPicker::new(window, cx));
        let picker_subscription = cx.subscribe(&project_picker, Self::on_project_picker_event);
        let settings = cx
            .try_global::<crate::UiSettingsGlobal>()
            .map(|settings| settings.0.sidebar.clone())
            .unwrap_or_default();
        Self {
            sessions: Vec::new(),
            sessions_loaded: false,
            sessions_listed: false,
            lifecycles: HashMap::new(),
            items: HashMap::new(),
            inbox: Vec::new(),
            inbox_list: gpui_kit::ListState::new(0, gpui_kit::ListAlignment::Top, px(128.))
                .measure_all(),
            inbox_order: settings.inbox_order,
            folders: Vec::new(),
            view: settings.view,
            project_order: settings.project_order,
            collapsed_projects: settings.collapsed_projects.into_iter().collect(),
            expanded_lists: HashSet::new(),
            hovered_folder: None,
            persisted_projects: HashSet::new(),
            project_picker,
            picker_open: false,
            selected_session_id: None,
            focus_handle: cx.focus_handle(),
            activity_states: HashMap::new(),
            next_wakeups: HashMap::new(),
            monitors: HashMap::new(),
            awaiting_user: HashMap::new(),
            _item_subscriptions: Vec::new(),
            _picker_subscription: picker_subscription,
        }
    }

    /// Replace the session list and every lifecycle record. `listed`: the
    /// sessions come from (or include) a complete listing, not only the
    /// ones loaded before the first listing arrived.
    pub fn update_sessions(
        &mut self,
        sessions: Vec<ChatMetadata>,
        lifecycles: HashMap<String, SessionLifecycle>,
        listed: bool,
        cx: &mut Context<Self>,
    ) {
        if self.sessions_loaded
            && self.sessions == sessions
            && self.lifecycles == lifecycles
            && (self.sessions_listed || !listed)
        {
            return;
        }
        self.sessions = sessions;
        self.sessions_loaded = true;
        self.sessions_listed |= listed;
        self.lifecycles = lifecycles;
        self.sync_items(cx);
        self.relayout(cx);
    }

    /// A metadata event normally changes one existing row. New sessions
    /// still need the full listing to pick up their lifecycle and subscriptions.
    pub(crate) fn update_metadata(
        &mut self,
        metadata: &ChatMetadata,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(row) = self.items.get(&metadata.id) else {
            return false;
        };
        let Some(old) = self.sessions.iter_mut().find(|s| s.id == metadata.id) else {
            return false;
        };
        if old != metadata {
            let regroup = old.created_at != metadata.created_at
                || old.initial_project != metadata.initial_project;
            let reorder = old.updated_at != metadata.updated_at;
            *old = metadata.clone();
            row.update(cx, |item, cx| item.update_metadata(metadata.clone(), cx));
            if regroup {
                self.relayout(cx);
            } else if reorder {
                self.relayout_folders(cx);
                cx.notify();
            }
        }
        true
    }

    /// One session's lifecycle changed (visited, settled, un-settled).
    pub fn update_session_lifecycle(
        &mut self,
        session_id: String,
        lifecycle: SessionLifecycle,
        cx: &mut Context<Self>,
    ) {
        if self.lifecycles.get(&session_id) == Some(&lifecycle) {
            return;
        }
        if let Some(item) = self.items.get(&session_id) {
            let lifecycle = lifecycle.clone();
            item.update(cx, |item, cx| item.update_lifecycle(lifecycle, cx));
        }
        self.lifecycles.insert(session_id, lifecycle);
        // Only this row moved; the other rows' entities are untouched. A
        // startup sweep can settle hundreds of sessions in a row.
        self.relayout(cx);
    }

    /// Bring the row entities in line with the stored sessions, reusing
    /// existing ones.
    fn sync_items(&mut self, cx: &mut Context<Self>) {
        self._item_subscriptions.clear();
        let mut existing = std::mem::take(&mut self.items);
        let show_project = self.view == SidebarView::Inbox;

        let mut items = HashMap::new();
        for session in &self.sessions {
            let lifecycle = self
                .lifecycles
                .get(&session.id)
                .cloned()
                .unwrap_or_default();
            let activity = self.activity_states.get(&session.id).cloned();
            let awaiting = self.awaiting_user.get(&session.id).copied();
            let next_wakeup = self.next_wakeups.get(&session.id).copied();
            let monitors = self.monitors.get(&session.id).copied().unwrap_or(0);
            let entity = match existing.remove(&session.id) {
                Some(entity) => {
                    entity.update(cx, |item, cx| {
                        item.update_metadata(session.clone(), cx);
                        item.update_lifecycle(lifecycle, cx);
                    });
                    entity
                }
                None => {
                    let is_selected = self.selected_session_id.as_deref() == Some(&session.id);
                    cx.new(|cx| SessionListItem::new(session.clone(), lifecycle, is_selected, cx))
                }
            };
            entity.update(cx, |item, cx| {
                if let Some(state) = activity {
                    item.update_activity_state(state, cx);
                }
                item.set_awaiting_user(awaiting, cx);
                item.set_next_wakeup(next_wakeup, cx);
                item.set_monitors(monitors, cx);
                item.set_show_project(show_project, cx);
            });
            self._item_subscriptions
                .push(cx.subscribe(&entity, Self::on_chat_list_item_event));
            items.insert(session.id.clone(), entity);
        }
        self.items = items;
    }

    /// Recompute the inbox, the project folders and the picker's projects
    /// from the stored sessions and lifecycles. Touches no row entity.
    fn relayout(&mut self, cx: &mut Context<Self>) {
        // Inbox: a session enters at the top (an un-settled one too); then
        // only the user moves it.
        let inbox: Vec<(String, SystemTime)> = self
            .sessions
            .iter()
            .filter_map(|session| {
                let lifecycle = self.lifecycles.get(&session.id);
                if lifecycle.is_some_and(SessionLifecycle::is_settled) {
                    return None;
                }
                let anchor = lifecycle
                    .map(|l| l.inbox_anchor(session.created_at))
                    .unwrap_or(session.created_at);
                Some((session.id.clone(), anchor))
            })
            .collect();
        // Before the first listing nothing is known; the stored order waits.
        // Until a complete listing arrived, a session missing from the list
        // may only not be loaded yet: it keeps its place.
        if self.sessions_loaded
            && session_order::sync(&mut self.inbox_order, &inbox, self.sessions_listed)
        {
            let order = self.inbox_order.clone();
            crate::update_ui_settings(cx, |settings| settings.sidebar.inbox_order = order);
        }
        let inbox: Vec<_> = self
            .inbox_order
            .iter()
            .filter_map(|id| self.items.get(id).cloned())
            .collect();
        if self.inbox != inbox {
            let top = self.inbox_list.logical_scroll_top();
            self.inbox_list.reset(inbox.len());
            if top.item_ix < inbox.len() {
                self.inbox_list.scroll_to(top);
            }
            self.inbox = inbox;
        }

        self.relayout_folders(cx);
        cx.notify();
    }

    /// The projects' latest activity: those with sessions and those saved in
    /// projects.json.
    fn known_projects(&self) -> Vec<(String, SystemTime)> {
        let mut latest: HashMap<String, SystemTime> = HashMap::new();
        for session in &self.sessions {
            if session.initial_project.is_empty() {
                continue;
            }
            latest
                .entry(session.initial_project.clone())
                .and_modify(|at| *at = (*at).max(session.updated_at))
                .or_insert(session.updated_at);
        }
        for project in &self.persisted_projects {
            latest
                .entry(project.clone())
                .or_insert(std::time::UNIX_EPOCH);
        }
        latest.into_iter().collect()
    }

    fn set_view(&mut self, view: SidebarView, cx: &mut Context<Self>) {
        if self.view == view {
            return;
        }
        self.view = view;
        let show_project = view == SidebarView::Inbox;
        for item in self.items.values() {
            item.update(cx, |item, cx| item.set_show_project(show_project, cx));
        }
        crate::update_ui_settings(cx, |settings| settings.sidebar.view = view);
        cx.notify();
    }

    pub fn set_selected_session(&mut self, session_id: Option<String>, cx: &mut Context<Self>) {
        if self.selected_session_id == session_id {
            return;
        }
        for id in self.selected_session_id.iter().chain(session_id.iter()) {
            if let Some(item) = self.items.get(id) {
                item.update(cx, |item, cx| {
                    item.update_selection(Some(id) == session_id.as_ref(), cx)
                });
            }
        }
        self.selected_session_id = session_id;
    }

    pub fn update_single_session_activity_state(
        &mut self,
        session_id: String,
        activity_state: SessionActivityState,
        cx: &mut Context<Self>,
    ) {
        if let Some(item) = self.items.get(&session_id) {
            item.update(cx, |item, cx| {
                item.update_activity_state(activity_state.clone(), cx);
            });
        }
        self.activity_states.insert(session_id, activity_state);
        // A collapsed folder's attention mark may change.
        cx.notify();
    }

    /// Sessions whose agent runs in this process.
    pub fn working_session_count(&self) -> usize {
        self.activity_states
            .values()
            .filter(|state| !state.is_terminal() && !state.is_running_externally())
            .count()
    }

    /// The status the row of `session_id` shows.
    #[cfg(test)]
    pub(crate) fn session_status(
        &self,
        session_id: &str,
        cx: &App,
    ) -> Option<code_assistant_core::session::lifecycle::SessionStatus> {
        Some(self.items.get(session_id)?.read(cx).status())
    }

    /// When the session's next wakeup fires; `None` when none is to fire.
    pub fn update_session_wakeup(
        &mut self,
        session_id: String,
        next_wakeup: Option<chrono::DateTime<chrono::Utc>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(item) = self.items.get(&session_id) {
            item.update(cx, |item, cx| item.set_next_wakeup(next_wakeup, cx));
        }
        match next_wakeup {
            Some(at) => self.next_wakeups.insert(session_id, at),
            None => self.next_wakeups.remove(&session_id),
        };
        cx.notify();
    }

    /// How many monitors run in the session.
    pub fn update_session_monitors(
        &mut self,
        session_id: String,
        monitors: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(item) = self.items.get(&session_id) {
            item.update(cx, |item, cx| item.set_monitors(monitors, cx));
        }
        let changed = if monitors > 0 {
            self.monitors.insert(session_id, monitors) != Some(monitors)
        } else {
            self.monitors.remove(&session_id).is_some()
        };
        // Activity updates repeat the count; only a change re-renders.
        if changed {
            cx.notify();
        }
    }

    /// The sessions blocked on the user (open permission request or
    /// questions), and what for.
    pub fn set_awaiting_user(
        &mut self,
        sessions: HashMap<String, AwaitingUser>,
        cx: &mut Context<Self>,
    ) {
        if self.awaiting_user == sessions {
            return;
        }
        for (id, item) in &self.items {
            let awaiting = sessions.get(id).copied();
            item.update(cx, |item, cx| item.set_awaiting_user(awaiting, cx));
        }
        self.awaiting_user = sessions;
        cx.notify();
    }

    pub fn set_persisted_projects(&mut self, projects: HashSet<String>, cx: &mut Context<Self>) {
        if self.persisted_projects != projects {
            self.persisted_projects = projects;
            self.relayout_folders(cx);
            cx.notify();
        }
    }

    fn set_picker_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker_open == open {
            return;
        }
        self.picker_open = open;
        if open {
            self.project_picker
                .update(cx, |picker, cx| picker.reset(window, cx));
        }
        cx.notify();
    }

    fn on_project_picker_event(
        &mut self,
        _: Entity<ProjectPicker>,
        event: &ProjectPickerEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            ProjectPickerEvent::Picked { project } => {
                debug!("New session in {:?}", project);
                cx.emit(SessionSidebarEvent::NewSessionRequested {
                    name: None,
                    initial_project: project.clone(),
                });
            }
            ProjectPickerEvent::Dismissed => {}
        }
        self.picker_open = false;
        cx.notify();
    }

    fn on_chat_list_item_event(
        &mut self,
        _item: Entity<SessionListItem>,
        event: &SessionListItemEvent,
        cx: &mut Context<Self>,
    ) {
        let event = match event {
            SessionListItemEvent::SessionClicked { session_id } => {
                SessionSidebarEvent::SessionSelected {
                    session_id: session_id.clone(),
                }
            }
            SessionListItemEvent::DeleteClicked { session_id } => {
                SessionSidebarEvent::SessionDeleteRequested {
                    session_id: session_id.clone(),
                }
            }
            SessionListItemEvent::SettleClicked { session_id } => {
                SessionSidebarEvent::SessionSettleRequested {
                    session_id: session_id.clone(),
                }
            }
            SessionListItemEvent::UnsettleClicked { session_id } => {
                SessionSidebarEvent::SessionUnsettleRequested {
                    session_id: session_id.clone(),
                }
            }
        };
        cx.emit(event);
    }

    // ── rendering helpers ────────────────────────────────────────────────

    /// The view switch and the two buttons: new session, new project.
    fn render_header(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let picker = self.project_picker.clone();
        let input_focus = picker.read(cx).input_focus_handle(cx);
        let sidebar = cx.entity().downgrade();
        div()
            .flex_none()
            // In line with the rows below: the list's 12px plus a row's 2px.
            .px(px(14.))
            .py(px(8.))
            .bg(cx.theme().title_bar)
            .border_b_1()
            .border_color(cx.theme().sidebar_border)
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child({
                let sidebar = cx.entity().downgrade();
                segmented_switch(
                    "sidebar-view",
                    &[
                        (SidebarView::Inbox, "Active"),
                        (SidebarView::Projects, "Projects"),
                    ],
                    self.view,
                    move |view, _, cx| {
                        sidebar
                            .update(cx, |sidebar, cx| sidebar.set_view(view, cx))
                            .ok();
                    },
                    window,
                    cx,
                )
            })
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Popover::new("new-session-popover")
                            .anchor(gpui_kit::Anchor::TopRight)
                            .trigger(
                                Button::new("new-session")
                                    .icon(
                                        Icon::default()
                                            .path(SharedString::from(
                                                "icons/message_circle_plus.svg",
                                            ))
                                            .with_size(Size::Medium),
                                    )
                                    .ghost()
                                    .small()
                                    .tooltip("New session"),
                            )
                            .open(self.picker_open)
                            .on_open_change(move |open, window, cx| {
                                let open = *open;
                                let _ = sidebar
                                    .update(cx, |this, cx| this.set_picker_open(open, window, cx));
                            })
                            .track_focus(&input_focus)
                            .appearance(false)
                            .content(move |_, _, cx| animated_surface(picker.clone(), cx)),
                    )
                    .child(
                        Button::new("new-project")
                            .icon(
                                Icon::default()
                                    .path(SharedString::from("icons/folder_plus.svg"))
                                    .with_size(Size::Medium),
                            )
                            .ghost()
                            .small()
                            .tooltip("New project")
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(SessionSidebarEvent::AddProjectRequested)
                            })),
                    ),
            )
    }

    fn render_empty_inbox(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.sessions.is_empty() {
            return vec![render_hint("No sessions yet", cx).into_any_element()];
        }
        vec![
            div()
                .px_2()
                .py_3()
                .flex()
                .flex_col()
                .gap_1()
                .text_xs()
                .child(
                    div()
                        .text_color(cx.theme().muted_foreground.opacity(0.7))
                        .child("Nothing needs you"),
                )
                .child(
                    div()
                        .id("inbox-browse-projects")
                        .cursor_pointer()
                        .text_color(cx.theme().link)
                        .hover(|s| s.underline())
                        .on_click(
                            cx.listener(|this, _, _, cx| this.set_view(SidebarView::Projects, cx)),
                        )
                        .child("Browse projects"),
                )
                .into_any_element(),
        ]
    }
}

/// The payload of an inbox session being dragged.
#[derive(Clone)]
struct DraggedSession {
    id: String,
    title: SharedString,
    /// Its place in the inbox: whether a drop target lies above or below.
    index: usize,
}

/// What follows the pointer while a session is dragged.
struct DraggedSessionView {
    title: SharedString,
}

impl Render for DraggedSessionView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(240.))
            .px_2()
            .py_1()
            .rounded_sm()
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().drag_border)
            .text_xs()
            .truncate()
            .text_color(cx.theme().foreground)
            .child(self.title.clone())
    }
}

/// Thickness of the line marking where a dragged session lands.
const SESSION_DROP_LINE: Pixels = px(2.);

impl SessionSidebar {
    /// Move inbox session `dragged` to where `target` is.
    pub(crate) fn move_inbox_session(
        &mut self,
        dragged: &str,
        target: &str,
        cx: &mut Context<Self>,
    ) {
        if session_order::move_session(&mut self.inbox_order, dragged, target) {
            let order = self.inbox_order.clone();
            crate::update_ui_settings(cx, |settings| settings.sidebar.inbox_order = order);
            self.relayout(cx);
        }
    }

    /// The inbox's sessions, in order.
    #[cfg(test)]
    pub(crate) fn inbox_ids(&self, cx: &App) -> Vec<String> {
        self.inbox
            .iter()
            .map(|item| item.read(cx).session_id().to_string())
            .collect()
    }

    /// Replace the stored inbox order, as the UI settings would bring it.
    #[cfg(test)]
    pub(crate) fn set_stored_inbox_order(&mut self, order: Vec<String>) {
        self.inbox_order = order;
    }

    /// One inbox row, which the user drags to move it. Dragging another
    /// row over it draws a line where that one will land: above when it
    /// comes from below, below when it comes from above.
    fn render_inbox_row(
        &self,
        index: usize,
        item: &Entity<SessionListItem>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (id, title) = {
            let item = item.read(cx);
            (item.session_id().to_string(), item.title())
        };
        let target = id.clone();
        div()
            .id(SharedString::from(format!("inbox-row-{id}")))
            .debug_selector(move || format!("inbox-row-{index}"))
            .w_full()
            // Room for the drop line, kept so it does not shift the list;
            // the margins take it back, so rows sit as close as before.
            .border_y(SESSION_DROP_LINE)
            .border_color(cx.theme().transparent)
            .my(-SESSION_DROP_LINE)
            .on_drag(
                DraggedSession {
                    id,
                    title: title.into(),
                    index,
                },
                |dragged, _, _, cx| {
                    cx.new(|_| DraggedSessionView {
                        title: dragged.title.clone(),
                    })
                },
            )
            .drag_over::<DraggedSession>(move |style, dragged, _, cx| {
                let line = cx.theme().drag_border;
                match dragged.index.cmp(&index) {
                    std::cmp::Ordering::Greater => {
                        style.border_color(line).border_b_0().pb(SESSION_DROP_LINE)
                    }
                    std::cmp::Ordering::Less => {
                        style.border_color(line).border_t_0().pt(SESSION_DROP_LINE)
                    }
                    std::cmp::Ordering::Equal => style,
                }
            })
            .on_drop(cx.listener(move |this, dragged: &DraggedSession, _, cx| {
                this.move_inbox_session(&dragged.id, &target, cx)
            }))
            .child(item.clone())
            .into_any_element()
    }
}

fn render_hint(text: &'static str, cx: &App) -> impl IntoElement {
    div()
        .px_2()
        .py_3()
        .text_xs()
        .text_color(cx.theme().muted_foreground.opacity(0.7))
        .child(text)
}

impl EventEmitter<SessionSidebarEvent> for SessionSidebar {}

impl Focusable for SessionSidebar {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SessionSidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = div().id("chat-items").px(px(12.)).py(px(6.)).size_full();
        let body = if self.view == SidebarView::Inbox && !self.inbox.is_empty() {
            body.child(
                gpui_kit::list(
                    self.inbox_list.clone(),
                    cx.processor(|this: &mut Self, ix: usize, _, cx| {
                        this.render_inbox_row(ix, &this.inbox[ix], cx)
                    }),
                )
                .size_full(),
            )
            .vertical_scrollbar(&self.inbox_list)
            .into_any_element()
        } else {
            let children = match self.view {
                SidebarView::Inbox => self.render_empty_inbox(cx),
                SidebarView::Projects => self.render_folders(cx),
            };
            body.overflow_y_scrollbar()
                .flex()
                .flex_col()
                .children(children)
                .into_any_element()
        };
        div()
            .id("chat-sidebar")
            .flex_none()
            .w(sidebar_width(cx))
            .h_full()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .flex()
            .flex_col()
            .child(self.render_header(window, cx))
            .child(div().flex_1().min_h_0().w_full().child(body))
    }
}
