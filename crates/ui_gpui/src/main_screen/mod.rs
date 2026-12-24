mod about_dialog;
pub(crate) mod agents_panel;
mod mcp_login_prompt;
pub(crate) mod monitors_panel;
pub mod project_dialog;
mod question_prompt;
pub mod right_panel;
pub(crate) mod selection_guard;
pub mod session_title;
mod status_popover;
mod titlebar_drag;
mod update_control;
mod voice_control;

use crate::shared::collapse_animation::CollapseAnimator;
use crate::shared::dragged_file::DraggedProjectFile;
use crate::shared::{frame_profile, ui_state};
use crate::sidebar::{SessionSidebar, SessionSidebarEvent};

use crate::input::{InputArea, InputAreaEvent};
use crate::messages::MessagesView;
use code_assistant_core::persistence::ChatMetadata;
use code_assistant_core::session::lifecycle::SessionLifecycle;

use crate::shared::plan_banner;
use crate::shared::settings;
use crate::shared::theme;
use crate::{CloseWindow, Gpui, UiSettingsGlobal, WorktreeData};

use about_dialog::{AboutDialog, AboutDialogEvent};
use project_dialog::{NewProjectDialog, NewProjectDialogEvent};

use gpui_kit::{
    App, ClickEvent, Context, Entity, FocusHandle, Focusable, PathPromptOptions, Pixels,
    SharedString, Subscription, Task, div, prelude::*, px,
};

use gpui_kit::component::{ActiveTheme, Icon, Sizable, Size};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

// ---------------------------------------------------------------------------
// Sidebar animation helpers
// ---------------------------------------------------------------------------

const SIDEBAR_ANIMATION_DURATION: Duration = Duration::from_millis(250);

/// Fixed width of the right (review) sidebar when fully expanded.
const RIGHT_SIDEBAR_WIDTH: f32 = 440.0;
/// The group of the chat column, which shows a highlight while files are
/// dragged over it.
const CHAT_DROP_GROUP: &str = "chat-file-drop";

/// A sidebar's width on screen at an animation scale: whole pixels, so the
/// message list (laid out as wide as the window and centered in what the
/// sidebars leave) lands on the same half pixel every frame. A fractional
/// column width shifted the list's rounded bounds by half a pixel, which
/// made it measure every row again.
fn animated_width(full: Pixels, scale: f32) -> Pixels {
    px((f32::from(full) * scale).round())
}

/// Return the argument text for a syntactically separate `/goal` command.
/// Prefixes such as `/goals` remain ordinary input.
fn goal_command_args(input: &str) -> Option<&str> {
    let input = input.trim();
    let split = input
        .char_indices()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(index, _)| index)
        .unwrap_or(input.len());
    let (command, rest) = input.split_at(split);
    command
        .eq_ignore_ascii_case("/goal")
        .then(|| rest.trim_start())
}

/// Events emitted by MainScreen to its parent (the AppShell/RootView).
#[derive(Clone, Debug)]
pub enum MainScreenEvent {
    /// User clicked the settings gear icon.
    OpenSettings,
}

impl gpui_kit::EventEmitter<MainScreenEvent> for MainScreen {}

// Main screen - handles overall layout and coordination (chat + sidebar)
pub struct MainScreen {
    input_area: Entity<InputArea>,
    project_sidebar: Entity<SessionSidebar>,
    messages_view: Entity<MessagesView>,
    plan_banner: Entity<plan_banner::PlanBanner>,
    focus_handle: FocusHandle,
    // Project sidebar state
    sidebar_collapsed: bool,
    current_session_id: Option<String>,
    sessions: Vec<ChatMetadata>,
    session_lifecycles: HashMap<String, SessionLifecycle>,
    plan_collapsed_sessions: HashMap<String, bool>,
    plan_collapsed: bool,
    /// Throttles the composer activity reported to the core.
    activity_reports: code_assistant_core::session::idle_handoff::ActivityThrottle,
    /// Last worktree data synced to the selector (for change detection).
    last_worktree_data: Option<WorktreeData>,
    /// Modal dialog for creating a new project (shown as overlay when Some)
    new_project_dialog: Option<Entity<NewProjectDialog>>,
    /// Modal "About" dialog (shown as overlay when Some)
    about_dialog: Option<Entity<AboutDialog>>,
    /// Pending folder path from the file picker, waiting to create the dialog in render
    pending_project_path: Option<std::path::PathBuf>,

    // Right (review) sidebar state
    right_sidebar_collapsed: bool,
    right_panel: Entity<right_panel::RightPanel>,
    /// Session id last pushed into the right panel (change detection).
    right_panel_session_id: Option<String>,

    /// Form for the viewed session's oldest open `ask_question` request.
    question_prompt: Option<Entity<question_prompt::QuestionPrompt>>,

    /// Whether the voice transcript popover below the title bar is open.
    voice_transcript_open: bool,
    /// Whether the restart-to-update confirmation below the title bar is
    /// open (sessions are working).
    update_confirm_open: bool,
    /// Whether the sidebar got the first session listing. Without it, an
    /// empty listing equals the initial `sessions` and never reaches the
    /// sidebar, which then shows no project folders.
    sidebar_sessions_synced: bool,

    // Sidebar animation
    left_animator: CollapseAnimator,
    right_animator: CollapseAnimator,
    /// Profiling aids (see [`frame_profile`]): the sweep toggling the
    /// sidebars, and the draw times of the animation in flight.
    profile_sweep_task: Option<Task<()>>,
    profile_animation_frames: Vec<Instant>,

    /// UI zoom scale factor (1.0 = 100%, multiplied with the base font size)
    ui_scale: f32,
    /// Current (persisted) width of the right review sidebar when expanded.
    right_sidebar_width: Pixels,
    /// Whether the user is currently dragging the sidebar's resize handle.
    right_sidebar_resizing: bool,
    /// Drag anchor: pointer x and sidebar width captured at mouse-down.
    resize_start_x: f32,
    resize_start_width: f32,
    /// Which side of the right panel a text selection drag started on.
    selection_drag: selection_guard::DragOrigin,
    /// A held press on empty title bar space, which may move the window.
    titlebar_press: titlebar_drag::Press,
    /// Cached context token limit for the current model (model_name, limit).
    /// Reloaded when the model changes.
    context_limit_cache: Option<(String, u32)>,
    // Subscription to input area events
    _input_area_subscription: Subscription,
    /// The running agents, above the input.
    agents_panel: Entity<agents_panel::AgentsPanel>,
    /// The running monitors, above the agents.
    monitors_panel: Entity<monitors_panel::MonitorsPanel>,
    /// The viewed session's name in the title bar, renamed in place.
    session_title: Entity<session_title::SessionTitle>,
    _session_title_subscription: Subscription,
    _right_panel_subscription: Subscription,
    _open_file_subscription: Subscription,
    _run_in_terminal_subscription: Subscription,
    _comment_bus_subscription: Subscription,
    _plan_banner_subscription: Subscription,
    _project_sidebar_subscription: Subscription,
    _new_project_dialog_subscription: Option<Subscription>,
    _about_dialog_subscription: Option<Subscription>,
    _window_bounds_subscription: Subscription,
    _window_activation_subscription: Subscription,
}

impl MainScreen {
    pub fn new(
        messages_view: Entity<MessagesView>,
        project_sidebar: Entity<SessionSidebar>,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Create the plan banner
        let plan_banner = cx.new(plan_banner::PlanBanner::new);
        let agents_panel = {
            let messages_view = messages_view.clone();
            cx.new(|cx| agents_panel::AgentsPanel::new(messages_view, cx))
        };
        let monitors_panel = {
            let messages_view = messages_view.clone();
            cx.new(|cx| monitors_panel::MonitorsPanel::new(messages_view, cx))
        };

        // Create the input area
        let input_area = cx.new(|cx| InputArea::new(window, cx));

        let session_title = cx.new(|cx| session_title::SessionTitle::new(window, cx));
        let session_title_subscription =
            cx.subscribe(&session_title, |_this: &mut Self, _, event, cx| {
                let session_title::SessionTitleEvent::Renamed { session_id, name } = event;
                if let Some(gpui) = cx.try_global::<Gpui>() {
                    gpui.cmd_rename_session(session_id.clone(), name.clone());
                }
            });

        // Subscribe to input area events
        let input_area_subscription =
            cx.subscribe_in(&input_area, window, Self::on_input_area_event);

        // Subscribe to project sidebar events
        let project_sidebar_subscription =
            cx.subscribe_in(&project_sidebar, window, Self::on_project_sidebar_event);

        // Subscribe to plan banner events
        let plan_banner_subscription =
            cx.subscribe_in(&plan_banner, window, Self::on_plan_banner_event);

        // Restore saved ui_scale from persisted settings
        let initial_scale = cx
            .try_global::<UiSettingsGlobal>()
            .map(|s| s.0.ui_scale)
            .unwrap_or(1.0);

        // Restore the persisted right-sidebar width (default fallback).
        let initial_sidebar_width = cx
            .try_global::<UiSettingsGlobal>()
            .and_then(|s| s.0.right_sidebar_width)
            .unwrap_or(RIGHT_SIDEBAR_WIDTH);

        // Watch for window move / resize so we can persist bounds.
        let window_bounds_subscription =
            cx.observe_window_bounds(window, Self::on_window_bounds_changed);
        let window_activation_subscription =
            cx.observe_window_activation(window, Self::on_window_activation_changed);

        // Create the right (review) sidebar panel.
        let right_panel = cx.new(|cx| right_panel::RightPanel::new(window, cx));
        // File paths clicked anywhere (e.g. in tool cards) open in the panel.
        let open_file_bus = cx.new(|_| crate::shared::open_file::OpenFileBus);
        cx.set_global(crate::shared::open_file::OpenFileGlobal(
            open_file_bus.clone(),
        ));
        let open_file_subscription = cx.subscribe(
            &open_file_bus,
            |this: &mut Self, _, request: &crate::shared::open_file::OpenFileRequest, cx| {
                this.open_file_in_panel(request.clone(), cx);
            },
        );
        // "Run in terminal" on a suggested command opens the user's terminal.
        let run_in_terminal_bus = cx.new(|_| crate::shared::run_in_terminal::RunInTerminalBus);
        cx.set_global(crate::shared::run_in_terminal::RunInTerminalGlobal(
            run_in_terminal_bus.clone(),
        ));
        let run_in_terminal_subscription = cx.subscribe_in(
            &run_in_terminal_bus,
            window,
            |this: &mut Self,
             _,
             request: &crate::shared::run_in_terminal::RunInTerminalRequest,
             window,
             cx| {
                this.run_suggested_command(request.clone(), window, cx);
            },
        );
        // Comments made on chat messages change the composer's draft too.
        let comment_bus = cx.new(|_| crate::comments::CommentBus);
        cx.set_global(crate::comments::CommentBusGlobal(comment_bus.clone()));
        let comment_bus_subscription = cx.subscribe(
            &comment_bus,
            |this: &mut Self, _, change: &crate::comments::CommentChange, cx| {
                this.apply_comment_change(change, cx);
            },
        );
        // Comment edits in the panel change the composer's draft.
        let right_panel_subscription = cx.subscribe(
            &right_panel,
            |this: &mut Self, _, change: &right_panel::CommentChange, cx| {
                this.apply_comment_change(change, cx);
            },
        );

        let mut root_view = Self {
            input_area,
            project_sidebar,
            messages_view,
            agents_panel,
            monitors_panel,
            session_title,
            _session_title_subscription: session_title_subscription,
            plan_banner,
            focus_handle: cx.focus_handle(),
            sidebar_collapsed: false, // Project sidebar is visible by default
            current_session_id: None,
            sessions: Vec::new(),
            session_lifecycles: HashMap::new(),

            plan_collapsed_sessions: HashMap::new(),
            activity_reports: Default::default(),
            plan_collapsed: false,
            last_worktree_data: None,
            new_project_dialog: None,
            about_dialog: None,
            pending_project_path: None,

            right_sidebar_collapsed: true, // Review sidebar hidden by default
            right_panel,
            right_panel_session_id: None,
            question_prompt: None,

            left_animator: CollapseAnimator::new(SIDEBAR_ANIMATION_DURATION),
            right_animator: CollapseAnimator::new(SIDEBAR_ANIMATION_DURATION),
            profile_sweep_task: None,
            profile_animation_frames: Vec::new(),

            ui_scale: initial_scale,
            right_sidebar_width: px(initial_sidebar_width.round()),
            right_sidebar_resizing: false,
            voice_transcript_open: false,
            update_confirm_open: false,
            sidebar_sessions_synced: false,
            resize_start_x: 0.0,
            resize_start_width: 0.0,
            selection_drag: Default::default(),
            titlebar_press: Default::default(),
            context_limit_cache: None,
            _input_area_subscription: input_area_subscription,
            _right_panel_subscription: right_panel_subscription,
            _open_file_subscription: open_file_subscription,
            _run_in_terminal_subscription: run_in_terminal_subscription,
            _comment_bus_subscription: comment_bus_subscription,
            _plan_banner_subscription: plan_banner_subscription,
            _project_sidebar_subscription: project_sidebar_subscription,
            _new_project_dialog_subscription: None,
            _about_dialog_subscription: None,
            _window_bounds_subscription: window_bounds_subscription,
            _window_activation_subscription: window_activation_subscription,
        };

        // Request initial chat session list
        root_view.refresh_chat_list(cx);

        root_view
    }

    pub fn on_toggle_project_sidebar(
        &mut self,
        _: &ClickEvent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_project_sidebar(cx);
    }

    fn toggle_project_sidebar(&mut self, cx: &mut Context<Self>) {
        let should_expand = self.sidebar_collapsed;
        self.sidebar_collapsed = !self.sidebar_collapsed;
        self.left_animator.start(should_expand, cx);
        cx.notify();
    }

    pub fn on_toggle_right_sidebar(
        &mut self,
        _: &ClickEvent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_right_sidebar(cx);
    }

    /// Apply a comment change from the panel or the transcript to the draft.
    fn apply_comment_change(
        &mut self,
        change: &crate::comments::CommentChange,
        cx: &mut Context<Self>,
    ) {
        self.input_area.update(cx, |input, cx| match change {
            crate::comments::CommentChange::Upsert(comment) => {
                input.upsert_comment(comment.clone(), cx)
            }
            crate::comments::CommentChange::Remove(id) => input.remove_comment(*id, cx),
            crate::comments::CommentChange::Attach(attachment) => {
                input.add_attachment(attachment.clone(), cx)
            }
        });
    }

    /// Scroll to the message quoted by `comment` and open the comment there.
    fn reveal_message_comment(
        &mut self,
        comment: code_assistant_core::line_comments::LineComment,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let Some(gpui) = cx.try_global::<Gpui>() else {
            return;
        };
        let containers = gpui.message_queue.lock().unwrap().clone();
        let quote = comment.excerpt.trim().to_owned();
        let found = containers.iter().enumerate().find_map(|(ix, container)| {
            container
                .read(cx)
                .elements()
                .into_iter()
                .find(|block| {
                    block
                        .read(cx)
                        .text_content()
                        .is_some_and(|text| text.contains(&quote))
                })
                .map(|block| (ix, block))
        });
        let Some((ix, block)) = found else {
            gpui.display_status("The commented message is not shown");
            return;
        };
        self.messages_view.read(cx).reveal_message(ix);
        block.update(cx, |block, cx| block.reveal_comment(comment, window, cx));
    }

    /// Show a file in the right panel's Files view, opening the panel. A file
    /// of another project than the session's is not shown.
    fn open_file_in_panel(
        &mut self,
        request: crate::shared::open_file::OpenFileRequest,
        cx: &mut Context<Self>,
    ) {
        let session_project = self
            .current_session_id
            .as_ref()
            .and_then(|id| self.sessions.iter().find(|s| &s.id == id))
            .map(|s| s.initial_project.clone());
        if let (Some(project), Some(session_project)) = (&request.project, &session_project)
            && !project.is_empty()
            && project != session_project
        {
            if let Some(gpui) = cx.try_global::<Gpui>() {
                gpui.display_status(format!(
                    "{} belongs to project {project}, not this session's",
                    request.path
                ));
            }
            return;
        }
        if self.current_session_id.is_none() {
            return;
        }
        if self.right_sidebar_collapsed {
            self.toggle_right_sidebar(cx);
        }
        self.right_panel.update(cx, |panel, cx| {
            panel.open_file(request.path, request.line, cx)
        });
    }

    /// Put a command the agent suggested into the session's terminal,
    /// opening the panel on it.
    fn run_suggested_command(
        &mut self,
        request: crate::shared::run_in_terminal::RunInTerminalRequest,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        if self.current_session_id.is_none() {
            return;
        }
        if self.right_sidebar_collapsed {
            self.toggle_right_sidebar(cx);
        }
        self.right_panel.update(cx, |panel, cx| {
            panel.run_suggested_command(request.tool_id, request.command, window, cx)
        });
    }

    /// A click on a view in the title bar's switch.
    fn on_right_panel_view_clicked(
        &mut self,
        view: right_panel::RightPanelView,
        cx: &mut Context<Self>,
    ) {
        if self.right_sidebar_collapsed {
            self.toggle_right_sidebar(cx);
        } else if self.right_panel.read(cx).active_view() == view {
            self.toggle_right_sidebar(cx);
            return;
        }
        self.right_panel
            .update(cx, |panel, cx| panel.set_active_view(view, cx));
        cx.notify();
    }

    fn toggle_right_sidebar(&mut self, cx: &mut Context<Self>) {
        let should_expand = self.right_sidebar_collapsed;
        self.right_sidebar_collapsed = !self.right_sidebar_collapsed;
        self.right_animator.start(should_expand, cx);

        // When opening, make sure the panel reflects the current session and
        // has fresh data. When closing, detach it so it stops watching and
        // refreshing for nobody.
        let session_id = should_expand
            .then(|| self.current_session_id.clone())
            .flatten();
        self.right_panel.update(cx, |panel, cx| {
            panel.set_session(session_id, cx);
        });

        // Persist the open/closed state for the active session.
        if let Some(session_id) = &self.current_session_id {
            let open = !self.right_sidebar_collapsed;
            ui_state::update(cx, |store| store.set_right_panel_open(session_id, open));
        }

        cx.notify();
    }

    fn on_open_settings(
        &mut self,
        _: &ClickEvent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        cx.emit(MainScreenEvent::OpenSettings);
    }

    fn on_open_about(
        &mut self,
        _: &ClickEvent,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let dialog = cx.new(|cx| AboutDialog::new(window, cx));
        let subscription = cx.subscribe_in(&dialog, window, Self::on_about_dialog_event);
        self.about_dialog = Some(dialog);
        self._about_dialog_subscription = Some(subscription);
        cx.notify();
    }

    fn on_about_dialog_event(
        &mut self,
        _dialog: &Entity<AboutDialog>,
        event: &AboutDialogEvent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AboutDialogEvent::Closed => {
                self.about_dialog = None;
                self._about_dialog_subscription = None;
                cx.notify();
            }
        }
    }

    // ── Sidebar animation ─────────────────────────────────────────────────

    /// Advances the sidebar animations by one drawn frame (see
    /// [`CollapseAnimator`]).
    fn tick_sidebar_animations(&mut self, window: &gpui_kit::Window, cx: &App) {
        self.record_profile_frame();
        self.left_animator.tick(window, cx);
        self.right_animator.tick(window, cx);
    }

    /// Profiling aid: after a settle time, opens and closes the left and the
    /// right sidebar in turn for a while, so frame reports cover the sidebar
    /// animations without anyone at the mouse, and logs every animation's
    /// frame intervals (see [`frame_profile`]).
    pub fn start_profile_sidebar_sweep(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        const SETTLE: Duration = Duration::from_secs(8);
        const SWEEP: Duration = Duration::from_secs(40);
        const PAUSE: Duration = Duration::from_millis(1000);

        let task = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            frame_profile::set_scrolling(true);
            let end = Instant::now() + SWEEP;
            let mut step = 0u32;
            while Instant::now() < end {
                let toggled = this.update_in(cx, |view, _window, cx| {
                    view.flush_profile_frames();
                    if step % 4 < 2 {
                        view.toggle_project_sidebar(cx);
                    } else {
                        view.toggle_right_sidebar(cx);
                    }
                });
                if toggled.is_err() {
                    break;
                }
                step += 1;
                cx.background_executor().timer(PAUSE).await;
            }
            let _ = this.update_in(cx, |view, _window, _cx| view.flush_profile_frames());
            frame_profile::set_scrolling(false);
        });
        self.profile_sweep_task = Some(task);
    }

    /// Profiling aid: remembers when a frame of a running sidebar animation
    /// was drawn.
    fn record_profile_frame(&mut self) {
        if frame_profile::enabled()
            && (self.left_animator.is_animating() || self.right_animator.is_animating())
        {
            self.profile_animation_frames.push(Instant::now());
        }
    }

    /// Profiling aid: logs the frame intervals of the last animation.
    fn flush_profile_frames(&mut self) {
        if !self.profile_animation_frames.is_empty() {
            let frames = std::mem::take(&mut self.profile_animation_frames);
            eprint!("{}", frame_profile::animation_report("sidebar", &frames));
        }
    }

    /// Current left (project) sidebar animation scale.
    fn sidebar_animation_scale(&self) -> f32 {
        self.left_animator.scale(self.sidebar_collapsed)
    }

    /// Current right (review) sidebar animation scale.
    fn right_sidebar_animation_scale(&self) -> f32 {
        self.right_animator.scale(self.right_sidebar_collapsed)
    }

    fn on_plan_banner_event(
        &mut self,
        _: &Entity<plan_banner::PlanBanner>,
        event: &plan_banner::PlanBannerEvent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            plan_banner::PlanBannerEvent::Toggle { collapsed } => {
                self.plan_collapsed = *collapsed;
                if let Some(session_id) = &self.current_session_id {
                    self.plan_collapsed_sessions
                        .insert(session_id.clone(), self.plan_collapsed);

                    // Persist via the UI state store (debounced write)
                    let collapsed = self.plan_collapsed;
                    ui_state::update(cx, |store| store.set_plan_collapsed(session_id, collapsed));
                }
                cx.notify();
            }
        }
    }

    // Trigger refresh of chat list on startup
    pub fn refresh_chat_list(&mut self, cx: &mut Context<Self>) {
        debug!("Requesting chat list refresh");
        if let Some(gpui) = cx.try_global::<Gpui>() {
            gpui.cmd_refresh_chat_list();
        } else {
            warn!("No Gpui global available");
        }
    }

    fn on_toggle_theme(
        &mut self,
        _: &ClickEvent,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let new_mode = theme::toggle_theme(Some(window), cx);

        // Persist the new theme choice
        Self::update_settings(cx, |s| {
            s.theme_mode = match new_mode {
                gpui_kit::component::theme::ThemeMode::Light => settings::ThemeModeSetting::Light,
                gpui_kit::component::theme::ThemeMode::Dark => settings::ThemeModeSetting::Dark,
            };
        });

        cx.notify();
    }

    /// Base font size in pixels (matches gpui-component default).
    const BASE_FONT_SIZE: f32 = 16.0;

    /// Predefined zoom levels (as percentages). Finer steps around 100%,
    /// coarser towards the extremes.
    const ZOOM_LEVELS: &[u32] = &[
        60, 70, 80, 85, 90, 95, 98, 100, 102, 105, 110, 120, 130, 150, 175, 200,
    ];

    fn on_zoom_in(
        &mut self,
        _: &ClickEvent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let current_pct = (self.ui_scale * 100.0).round() as u32;
        if let Some(&next) = Self::ZOOM_LEVELS.iter().find(|&&l| l > current_pct) {
            self.ui_scale = next as f32 / 100.0;
            self.apply_ui_scale(cx);
            self.save_ui_scale(cx);
        }
    }

    fn on_zoom_out(
        &mut self,
        _: &ClickEvent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let current_pct = (self.ui_scale * 100.0).round() as u32;
        if let Some(&prev) = Self::ZOOM_LEVELS.iter().rev().find(|&&l| l < current_pct) {
            self.ui_scale = prev as f32 / 100.0;
            self.apply_ui_scale(cx);
            self.save_ui_scale(cx);
        }
    }

    fn apply_ui_scale(&self, cx: &mut Context<Self>) {
        let scaled = px(Self::BASE_FONT_SIZE * self.ui_scale);
        cx.global_mut::<gpui_kit::component::theme::Theme>()
            .font_size = scaled;
        cx.notify();
    }

    fn save_ui_scale(&self, cx: &mut Context<Self>) {
        let scale = self.ui_scale;
        Self::update_settings(cx, |s| {
            s.ui_scale = scale;
        });
    }

    // ── Settings persistence helpers ─────────────────────────────────────

    /// Update the global [`UiSettings`], persist to disk on a background thread.
    fn update_settings(cx: &mut Context<Self>, f: impl FnOnce(&mut settings::UiSettings)) {
        crate::update_ui_settings(cx, f);
    }

    /// Coming back to the window: re-list the review panel's changes. The
    /// panel's filesystem watcher normally keeps it fresh; this covers the
    /// cases a watcher can miss (e.g. inotify limits on large trees).
    fn on_window_activation_changed(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        if window.is_window_active() && !self.right_sidebar_collapsed {
            self.right_panel.update(cx, |panel, cx| panel.reload(cx));
        }
    }

    /// Called when the window is moved or resized.
    fn on_window_bounds_changed(&mut self, window: &mut gpui_kit::Window, cx: &mut Context<Self>) {
        let bounds = window.bounds();
        Self::update_settings(cx, |s| {
            s.window_bounds = Some(settings::WindowBoundsSettings::from_gpui_bounds(bounds));
        });
    }

    /// Handle InputArea events
    fn on_input_area_event(
        &mut self,
        _input_area: &Entity<InputArea>,
        event: &InputAreaEvent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputAreaEvent::MessageSubmitted {
                content,
                attachments,
                editing,
            } => {
                if let Some(args) = goal_command_args(content) {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    if !attachments.is_empty() || editing.is_some() {
                        gpui.display_status(
                            "A goal cannot contain attachments or be submitted while editing. \
                             Use /goal <completion criteria> or /goal cancel.",
                        );
                    } else if let Some(session_id) = self.current_session_id.clone() {
                        gpui.cmd_goal_command(session_id, args.to_string());
                    } else {
                        gpui.display_status("No active session to manage goals");
                    }
                    return;
                }
                if let Some(session_id) = self.current_session_id.clone() {
                    self.send_message(
                        &session_id,
                        content.clone(),
                        attachments.clone(),
                        *editing,
                        cx,
                    );
                }
            }

            InputAreaEvent::ContentChanged {
                content,
                attachments,
            } => {
                if let Some(session_id) = self.current_session_id.clone() {
                    // Persist the edit anchor alongside the text so the editing
                    // banner/truncated view can be restored on reconnect.
                    let editing = self.input_area.read(cx).editing();
                    self.save_draft_for_session(&session_id, content, attachments, editing, cx);
                    self.report_user_activity(session_id, cx);
                }
            }
            InputAreaEvent::CommentsChanged { comments } => {
                // Message blocks read the comments to mark what was commented.
                cx.set_global(crate::comments::CurrentComments(comments.clone()));
                cx.refresh_windows();
                let comments = comments.clone();
                self.right_panel
                    .update(cx, |panel, cx| panel.set_comments(comments, cx));
            }
            InputAreaEvent::RevealComment { comment } if comment.on_message => {
                self.reveal_message_comment(comment.clone(), _window, cx);
            }
            InputAreaEvent::RevealComment { comment } => {
                if self.right_sidebar_collapsed {
                    self.toggle_right_sidebar(cx);
                }
                let comment = comment.clone();
                self.right_panel
                    .update(cx, |panel, cx| panel.reveal_comment(comment, cx));
            }
            InputAreaEvent::FocusRequested => {
                // Handle focus request if needed
            }
            InputAreaEvent::CancelEditRequested => {
                // Cancel edit mode - reload original messages for this session
                if let Some(session_id) = &self.current_session_id
                    && let Some(gpui) = cx.try_global::<Gpui>()
                {
                    gpui.cmd_cancel_message_edit(session_id.clone());
                }
            }
            InputAreaEvent::CancelRequested => {
                // Handle cancel/stop request
                if let Some(session_id) = &self.current_session_id
                    && let Some(gpui) = cx.try_global::<Gpui>()
                {
                    gpui.cmd_request_stop(session_id.clone());
                }
                cx.notify();
            }
            InputAreaEvent::ClearDraftRequested => {
                // Clear draft immediately and synchronously
                if let Some(session_id) = &self.current_session_id
                    && let Some(gpui) = cx.try_global::<Gpui>()
                {
                    gpui.clear_draft_for_session(session_id);
                }
            }
            InputAreaEvent::ModelChanged { model_name } => {
                debug!("Model selection changed to: {}", model_name);

                if let Some(session_id) = &self.current_session_id {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_switch_model(session_id.clone(), model_name.clone());
                }
            }
            InputAreaEvent::EffortChanged { effort } => {
                if let Some(session_id) = &self.current_session_id {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_set_effort(session_id.clone(), *effort);
                }
            }

            InputAreaEvent::SandboxChanged { policy } => {
                if let Some(session_id) = &self.current_session_id {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_change_sandbox_policy(session_id.clone(), policy.clone());
                }
            }
            InputAreaEvent::PermissionTierChanged { tier } => {
                if let Some(session_id) = &self.current_session_id {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_change_permission_tier(session_id.clone(), *tier);
                }
            }
            InputAreaEvent::McpServerToggled { name, enabled } => {
                if let Some(session_id) = &self.current_session_id {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_toggle_mcp_server(session_id.clone(), name.clone(), *enabled);
                }
            }
            InputAreaEvent::McpServerRestartRequested { name } => {
                if let Some(session_id) = &self.current_session_id {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_restart_mcp_server(session_id.clone(), name.clone());
                    cx.notify();
                }
            }
            InputAreaEvent::McpServerLoginRequested { name } => {
                if let Some(session_id) = &self.current_session_id {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_login_mcp_server(session_id.clone(), name.clone());
                    cx.notify();
                }
            }
            InputAreaEvent::McpStatusesRequested => {
                let gpui = cx
                    .try_global::<Gpui>()
                    .expect("Failed to obtain Gpui global");
                gpui.cmd_refresh_mcp_server_statuses();
            }
            InputAreaEvent::BuiltinToolToggled { id, enabled } => {
                if let Some(session_id) = &self.current_session_id {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_toggle_builtin_tool(session_id.clone(), id.clone(), *enabled);
                }
            }
            InputAreaEvent::WorktreeSwitchedToLocal => {
                if let Some(session_id) = &self.current_session_id {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_switch_worktree(session_id.clone(), None, None);
                }
            }
            InputAreaEvent::WorktreeSwitched {
                worktree_path,
                branch,
            } => {
                if let Some(session_id) = &self.current_session_id {
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_switch_worktree(
                        session_id.clone(),
                        Some(worktree_path.clone()),
                        Some(branch.clone()),
                    );
                }
            }

            InputAreaEvent::WorktreeCreateRequested => {
                if let Some(session_id) = &self.current_session_id {
                    // Generate a branch name from the session id (last 8 chars)
                    let short_id = if session_id.len() > 8 {
                        &session_id[session_id.len() - 8..]
                    } else {
                        session_id.as_str()
                    };
                    let branch_name = format!("worktree-{short_id}");
                    let gpui = cx
                        .try_global::<Gpui>()
                        .expect("Failed to obtain Gpui global");
                    gpui.cmd_create_worktree(session_id.clone(), branch_name);
                }
            }
        }
    }

    /// Handle SessionSidebar events
    fn on_project_sidebar_event(
        &mut self,
        _project_sidebar: &Entity<SessionSidebar>,
        event: &SessionSidebarEvent,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        if let SessionSidebarEvent::AddProjectRequested = event {
            self.open_add_project_flow(window, cx);
            return;
        }

        // Handle session deletion separately because it needs to update the
        // MessagesView entity (which requires &mut cx) before the immutable
        // borrow on the Gpui global for the backend sender.
        if let SessionSidebarEvent::SessionDeleteRequested { session_id } = event {
            // If the deleted session is the one currently shown in the messages
            // view, disconnect the UI from it *before* telling the backend to
            // delete it.  This avoids a race where the messages view (or another
            // pending event) tries to access the session after it has been
            // removed on the backend side.
            {
                let gpui = cx
                    .try_global::<Gpui>()
                    .expect("Failed to obtain Gpui global");
                let is_current =
                    gpui.current_session_id.lock().unwrap().as_deref() == Some(session_id.as_str());
                if is_current {
                    debug!("Pre-clearing UI for deleted current session {}", session_id);
                    gpui.clear_current_session_state();
                }
            }
            // The gpui borrow is now dropped, so we can mutably borrow cx.
            // Always reset the view to be safe (clear_current_session_state
            // already set current_session_id to None, so the current-session
            // check after `cmd_delete_session` succeeds will be a no-op).
            self.messages_view.update(cx, |view, cx| {
                view.set_current_session_id(None);
                view.forget_session_scroll(session_id.as_str());
                // Disconnect the view: clear to the empty state. Passing `None`
                // routes through the session-aware reset (displayed session was
                // just cleared above), so no stale scroll is restored.
                view.messages_reset_for_session(None, 0, cx);
                cx.notify();
            });

            let gpui = cx
                .try_global::<Gpui>()
                .expect("Failed to obtain Gpui global");
            gpui.cmd_delete_session(session_id.clone());
            return;
        }

        let gpui = cx
            .try_global::<Gpui>()
            .expect("Failed to obtain Gpui global");
        match event {
            SessionSidebarEvent::SessionSelected { session_id } => {
                // If the session's draft is in edit mode, load it already
                // truncated to the edited message so the edit view is
                // restored in a single event (no full-then-truncate flash).
                let edited_node_id = gpui
                    .load_draft_for_session(session_id)
                    .and_then(|draft| draft.editing)
                    .map(|edit| edit.node_id);
                gpui.cmd_load_session(session_id.clone(), edited_node_id);
            }
            SessionSidebarEvent::NewSessionRequested {
                name,
                initial_project,
            } => {
                gpui.cmd_create_session(name.clone(), initial_project.clone());
            }

            SessionSidebarEvent::SessionSettleRequested { session_id } => {
                gpui.cmd_settle_session(session_id.clone());
            }
            SessionSidebarEvent::SessionUnsettleRequested { session_id } => {
                gpui.cmd_unsettle_session(session_id.clone());
            }
            SessionSidebarEvent::PersistProjectRequested { project_name } => {
                gpui.cmd_persist_project(project_name.clone());
            }
            SessionSidebarEvent::SessionDeleteRequested { .. }
            | SessionSidebarEvent::AddProjectRequested => {
                // Handled above
            }
        }
    }

    fn send_message(
        &mut self,
        session_id: &str,
        content: String,
        attachments: Vec<code_assistant_core::persistence::DraftAttachment>,
        editing: Option<code_assistant_core::persistence::MessageEdit>,
        cx: &mut Context<Self>,
    ) {
        if content.trim().is_empty() && attachments.is_empty() {
            return;
        }

        // Send user message if we have an active session
        if let Some(gpui) = cx.try_global::<Gpui>() {
            // Check if agent is running by looking at activity state
            let current_activity_state =
                gpui.current_session_activity_state.lock().unwrap().clone();

            if code_assistant_core::persistence::layout::sub_agent_parent(session_id).is_some() {
                tracing::warn!("MainScreen: Cannot send message — {session_id} is a transcript");
                return;
            }
            if current_activity_state
                .as_ref()
                .is_some_and(|s| s.is_running_externally())
            {
                tracing::warn!(
                    "MainScreen: Cannot send message — session {} is running in another instance",
                    session_id
                );
                return;
            }

            let agent_is_running = if let Some(state) = current_activity_state {
                !state.is_terminal()
            } else {
                false
            };

            // Log editing info
            if editing.is_some() {
                tracing::info!(
                    "MainScreen: Sending edited message ({:?}) to session {}: {} (with {} attachments)",
                    editing,
                    session_id,
                    content,
                    attachments.len()
                );
            }

            if agent_is_running {
                // Queue the message for the running agent
                tracing::info!(
                    "MainScreen: Queuing user message for running agent in session {}: {} (with {} attachments)",
                    session_id,
                    content,
                    attachments.len()
                );
                gpui.cmd_queue_user_message(
                    session_id.to_string(),
                    content.clone(),
                    attachments.clone(),
                );
            } else {
                // Send message normally (agent is idle)
                tracing::info!(
                    "MainScreen: Sending user message to session {}: {} (with {} attachments, editing: {:?})",
                    session_id,
                    content,
                    attachments.len(),
                    editing
                );
                gpui.cmd_send_user_message(
                    session_id.to_string(),
                    content.clone(),
                    attachments.clone(),
                    editing.map(|edit| edit.node_id),
                );
            }
        }
    }

    /// Handle message edit ready event - load content into input area
    pub fn handle_message_edit_ready(
        &mut self,
        content: String,
        attachments: Vec<code_assistant_core::persistence::DraftAttachment>,
        edit: code_assistant_core::persistence::MessageEdit,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let editing = Some(edit);
        self.input_area.update(cx, |input_area, cx| {
            input_area.set_content_for_edit(
                content.clone(),
                attachments.clone(),
                editing,
                window,
                cx,
            );
        });
        // `set_content_for_edit` emits no change event, so the draft (with
        // its edit anchor) is saved here; otherwise switching sessions would
        // drop the edit until the user types.
        if let Some(session_id) = self.current_session_id.clone() {
            self.save_draft_for_session(&session_id, &content, &attachments, editing, cx);
        }
        cx.notify();
    }

    fn save_draft_for_session(
        &self,
        session_id: &str,
        content: &str,
        attachments: &[code_assistant_core::persistence::DraftAttachment],
        editing: Option<code_assistant_core::persistence::MessageEdit>,
        cx: &mut Context<Self>,
    ) {
        if let Some(gpui) = cx.try_global::<Gpui>() {
            gpui.save_draft_for_session(session_id, content, attachments, editing);
        }
    }

    fn on_cancel_agent(
        &mut self,
        _: &crate::CancelAgent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        // Request the agent of the current session to stop
        if let Some(session_id) = &self.current_session_id
            && let Some(gpui) = cx.try_global::<Gpui>()
        {
            gpui.cmd_request_stop(session_id.clone());
        }
        cx.notify();
    }

    /// Open the add-project flow: native folder picker, then name dialog.
    fn open_add_project_flow(&mut self, _window: &mut gpui_kit::Window, cx: &mut Context<Self>) {
        debug!("Opening add-project folder picker");

        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select project folder".into()),
        });

        cx.spawn(async move |this, cx| {
            match receiver.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.into_iter().next() {
                        debug!("Folder selected: {:?}", path);
                        // Store the path; the dialog will be created in the next render cycle
                        // (where we have window access).
                        let _ = this.update(cx, |this, cx| {
                            this.pending_project_path = Some(path);
                            cx.notify();
                        });
                    }
                }
                Ok(Ok(None)) => {
                    debug!("Folder picker cancelled");
                }
                Ok(Err(e)) => {
                    error!("Folder picker error: {}", e);
                }
                Err(e) => {
                    error!("Folder picker channel error: {}", e);
                }
            }
        })
        .detach();
    }

    /// Show the new project name dialog after a folder has been selected.
    /// Called from render() where we have window access.
    fn show_new_project_dialog(
        &mut self,
        path: std::path::PathBuf,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        // Load existing projects so the dialog can validate name clashes
        let existing_projects = code_assistant_core::config::load_projects()
            .unwrap_or_default()
            .into_iter()
            .map(|(name, project)| (name, project.path))
            .collect();

        let dialog = cx.new(|cx| NewProjectDialog::new(path, existing_projects, window, cx));
        let subscription = cx.subscribe_in(&dialog, window, Self::on_new_project_dialog_event);
        self.new_project_dialog = Some(dialog);
        self._new_project_dialog_subscription = Some(subscription);
    }

    /// Handle events from the NewProjectDialog.
    fn on_new_project_dialog_event(
        &mut self,
        _dialog: &Entity<NewProjectDialog>,
        event: &NewProjectDialogEvent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            NewProjectDialogEvent::Confirmed { name, path } => {
                debug!("New project confirmed: name='{}', path={:?}", name, path);
                let gpui = cx
                    .try_global::<Gpui>()
                    .expect("Failed to obtain Gpui global");
                gpui.cmd_add_project(name.clone(), path.clone());
                // Close dialog
                self.new_project_dialog = None;
                self._new_project_dialog_subscription = None;
                cx.notify();
            }
            NewProjectDialogEvent::Cancelled => {
                debug!("New project dialog cancelled");
                self.new_project_dialog = None;
                self._new_project_dialog_subscription = None;
                cx.notify();
            }
        }
    }

    /// Render the floating status popover if needed (currently: errors only).
    fn render_status_popover(&self, cx: &mut Context<Self>) -> Vec<gpui_kit::AnyElement> {
        status_popover::render_status_popover(self, cx)
    }

    /// Tell the core the user is typing in the session (throttled); it
    /// postpones preparing a handoff (four minutes idle).
    fn report_user_activity(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self
            .activity_reports
            .should_report(&session_id, std::time::Instant::now())
        {
            return;
        }
        if let Some(gpui) = cx.try_global::<Gpui>() {
            gpui.cmd_note_user_activity(session_id);
        }
    }

    #[cfg(test)]
    pub(crate) fn input_area(&self) -> &Entity<InputArea> {
        &self.input_area
    }

    /// Put a message the session gave back (see [`Gpui::return_draft`]) into
    /// the composer, in front of what the user has typed since.
    fn offer_returned_draft(&mut self, window: &mut gpui_kit::Window, cx: &mut Context<Self>) {
        let Some(session_id) = self.current_session_id.clone() else {
            return;
        };
        let Some((returned, mut attachments)) = cx
            .try_global::<Gpui>()
            .and_then(|gpui| gpui.take_returned_draft(&session_id))
        else {
            return;
        };
        let (typed, typed_attachments) = self.input_area.read(cx).get_content(cx);
        let editing = self.input_area.read(cx).editing();
        let text = crate::app::drafts::join_drafts(&returned, &typed);
        attachments.extend(typed_attachments);
        self.input_area.update(cx, |input_area, cx| {
            input_area.set_content(text.clone(), attachments.clone(), window, cx);
        });
        // `set_content` emits no change event, so the draft is saved here.
        self.save_draft_for_session(&session_id, &text, &attachments, editing, cx);
    }

    /// Put a handoff prepared while the session was idle into the composer,
    /// unless the user has started writing something else.
    fn offer_prepared_handoff(&mut self, window: &mut gpui_kit::Window, cx: &mut Context<Self>) {
        let Some(session_id) = self.current_session_id.clone() else {
            return;
        };
        let Some(text) = cx
            .try_global::<Gpui>()
            .and_then(|gpui| gpui.take_prepared_handoff(&session_id))
        else {
            return;
        };
        if !self.input_area.read(cx).is_blank(cx) {
            return;
        }
        self.input_area.update(cx, |input_area, cx| {
            input_area.set_content(text.clone(), Vec::new(), window, cx);
        });
        // `set_content` emits no change event, so the draft is saved here;
        // otherwise switching sessions would lose the offer.
        self.save_draft_for_session(&session_id, &text, &[], None, cx);
    }

    /// A small button of the prompts above the input area; the emphasized
    /// one is the primary action.
    fn prompt_button(
        id: String,
        label: SharedString,
        emphasized: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        div()
            .id(SharedString::from(id))
            .px_2()
            .py_0p5()
            .rounded_md()
            .cursor_pointer()
            .text_xs()
            .when(emphasized, |this| {
                this.bg(cx.theme().primary)
                    .text_color(cx.theme().primary_foreground)
                    .hover(|s| s.bg(cx.theme().primary.opacity(0.8)))
            })
            .when(!emphasized, |this| {
                this.border_1()
                    .border_color(cx.theme().border)
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().muted.opacity(0.5)))
            })
            .child(label)
    }

    /// Banner above the input area asking where the context opened by `/new`
    /// or `/handoff` continues.
    fn render_new_context_target_prompt(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let session_id = self.current_session_id.clone()?;
        let request = cx
            .try_global::<Gpui>()
            .and_then(|gpui| gpui.get_pending_new_context_target(&session_id))?;
        let rid = request.request_id.clone();

        Some(
            div()
                .flex_none()
                .border_t_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().primary.opacity(0.06))
                .p_2()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(cx.theme().foreground)
                        .child("Where should the new context continue?"),
                )
                .children(request.options.iter().enumerate().map(|(i, option)| {
                    let session_id = session_id.clone();
                    let request_id = rid.clone();
                    let target = option.target;
                    Self::prompt_button(
                        format!("new-context-{i}-{rid}"),
                        option.label.clone().into(),
                        i == 0,
                        cx,
                    )
                    .tooltip({
                        let description = option.description.clone();
                        move |window, cx| {
                            crate::shared::tooltip::wrapping_tooltip(
                                description.clone(),
                                window,
                                cx,
                            )
                        }
                    })
                    .on_click(move |_, _, cx| {
                        if let Some(gpui) = cx.try_global::<Gpui>() {
                            gpui.cmd_respond_new_context_target(
                                session_id.clone(),
                                request_id.clone(),
                                target,
                            );
                        }
                    })
                }))
                .into_any_element(),
        )
    }

    /// Keep the question form in step with the viewed session's oldest open
    /// `ask_question` request: create it (needs `window` for the comment
    /// inputs) when a new request shows up, drop it once settled.
    fn sync_question_prompt(&mut self, window: &mut gpui_kit::Window, cx: &mut Context<Self>) {
        let pending = self.current_session_id.clone().and_then(|session_id| {
            cx.try_global::<Gpui>()
                .and_then(|gpui| gpui.get_pending_user_question(&session_id))
                .map(|request| (session_id, request))
        });
        let Some((session_id, request)) = pending else {
            self.question_prompt = None;
            return;
        };
        let current = self
            .question_prompt
            .as_ref()
            .is_some_and(|prompt| prompt.read(cx).request_id() == request.request_id);
        if !current {
            self.question_prompt =
                Some(cx.new(|cx| {
                    question_prompt::QuestionPrompt::new(session_id, request, window, cx)
                }));
        }
    }

    /// Banner above the input area listing tool permission requests waiting
    /// for a decision, each with allow-once / always / deny buttons.
    /// A file or folder dragged from the Files tree onto the chat.
    fn on_drop_project_file(
        &mut self,
        dragged: &DraggedProjectFile,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let files = vec![(dragged.absolute(), dragged.path.clone())];
        self.input_area
            .update(cx, |input, cx| input.add_dropped_files(files, window, cx));
    }

    /// Files dragged from outside the app (Finder) onto the chat.
    fn on_drop_external_paths(
        &mut self,
        paths: &gpui_kit::ExternalPaths,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let files = paths
            .paths()
            .iter()
            .map(|path| (path.clone(), path.display().to_string()))
            .collect();
        self.input_area
            .update(cx, |input, cx| input.add_dropped_files(files, window, cx));
    }

    /// The outline over the chat while a file is dragged over it.
    fn render_file_drop_highlight(cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let border = cx.theme().drag_border;
        let highlight = move |style: gpui_kit::StyleRefinement| {
            style
                .visible()
                .border_color(border)
                .bg(border.opacity(0.08))
        };
        div()
            .invisible()
            .absolute()
            .inset_0()
            .border_2()
            .group_drag_over::<DraggedProjectFile>(CHAT_DROP_GROUP, highlight)
            .group_drag_over::<gpui_kit::ExternalPaths>(CHAT_DROP_GROUP, highlight)
            .into_any_element()
    }

    fn render_permission_prompts(&self, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        use tools_core::PermissionDecision;

        let session_id = self.current_session_id.clone()?;
        let requests = cx
            .try_global::<Gpui>()
            .map(|gpui| gpui.get_pending_permission_requests(&session_id))
            .unwrap_or_default();
        if requests.is_empty() {
            return None;
        }

        let respond = |session_id: &str, request_id: &str, decision: PermissionDecision| {
            let session_id = session_id.to_string();
            let request_id = request_id.to_string();
            move |_: &gpui_kit::ClickEvent, _: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
                if let Some(gpui) = cx.try_global::<Gpui>() {
                    gpui.cmd_respond_permission(session_id.clone(), request_id.clone(), decision);
                }
            }
        };

        Some(
            div()
                .flex_none()
                .border_t_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().warning.opacity(0.08))
                .p_2()
                .flex()
                .flex_col()
                .gap_2()
                .children(requests.into_iter().map(|request| {
                    let rid = request.request_id.clone();
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(cx.theme().foreground)
                                        .child(format!(
                                            "Permission required: {}",
                                            request.tool_name
                                        )),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .line_clamp(4)
                                        .text_ellipsis()
                                        .child(request.summary.clone()),
                                ),
                        )
                        // Render whatever choices the request carries; the
                        // first is the primary action. Frontends don't decide
                        // the options — the mediator does (permission_options_for).
                        .children(request.options.iter().enumerate().map(|(i, option)| {
                            Self::prompt_button(
                                format!("perm-{i}-{rid}"),
                                option.label.clone().into(),
                                i == 0,
                                cx,
                            )
                            .debug_selector(move || format!("permission-option-{i}"))
                            .on_click(respond(
                                &session_id,
                                &rid,
                                option.decision,
                            ))
                        }))
                }))
                .into_any_element(),
        )
    }

    // Handle session change: load new draft (no need to save current - already saved on every change)
    fn handle_session_change(
        &mut self,
        _previous_session_id: Option<String>,
        new_session_id: Option<String>,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(session_id) = new_session_id.as_ref() {
            // Prefer the in-memory value (set by a toggle in this run), fall
            // back to the persisted UI state file, and finally to false.
            self.plan_collapsed = self
                .plan_collapsed_sessions
                .get(session_id)
                .copied()
                .unwrap_or_else(|| {
                    ui_state::read(cx, |store| store.get_plan_collapsed(session_id))
                        .unwrap_or(false)
                });
        } else {
            self.plan_collapsed = false;
        }

        // Read everything we need from Gpui in a scoped borrow, then drop the ref
        let (input_value, attachments, editing, gpui_handle) = {
            let gpui = cx.try_global::<Gpui>();

            let (input_value, attachments, editing) = if let (Some(new_id), Some(gpui)) =
                (new_session_id.as_ref(), &gpui)
            {
                if let Some(draft) = gpui.load_draft_for_session(new_id) {
                    debug!(
                        "Loading draft for new session {}: {} characters, {} attachments, editing: {:?}",
                        new_id,
                        draft.message.len(),
                        draft.attachments.len(),
                        draft.editing
                    );
                    (draft.message, draft.attachments, draft.editing)
                } else {
                    debug!("No draft found for new session: {}", new_id);
                    ("".to_string(), Vec::new(), None)
                }
            } else {
                debug!("No new session, clearing text input and attachments");
                ("".to_string(), Vec::new(), None)
            };

            // Clear worktree + review data while we hold the ref
            let gpui_handle = if let Some(gpui) = &gpui {
                *gpui.current_worktree_data.lock().unwrap() = None;
                gpui.set_current_review_listing(None);
                Some((*gpui).clone())
            } else {
                None
            };

            (input_value, attachments, editing, gpui_handle)
            // `gpui` borrow of `cx` dropped here
        };

        // Update the input area with the new content. Using `set_content_for_edit`
        // restores the editing banner when the draft is in edit mode and clears
        // it otherwise — so switching to a different session never leaves a stale
        // banner behind. The truncated transcript itself is produced directly by
        // the (edit-aware) session load (`Gpui::cmd_load_session`).
        self.input_area.update(cx, |input_area, cx| {
            input_area.set_content_for_edit(input_value, attachments, editing, window, cx);
        });

        // Request fresh worktree listing for the new session
        if let (Some(session_id), Some(gpui)) = (new_session_id.as_ref(), &gpui_handle) {
            gpui.cmd_list_branches_and_worktrees(session_id.clone());
        }

        // Reset the worktree selector to "Local" while waiting for fresh data
        self.last_worktree_data = None;
        self.input_area.update(cx, |input_area, cx| {
            let selector = input_area.worktree_selector().clone();
            selector.update(cx, |sel, cx| {
                sel.set_local(window, cx);
            });
        });

        // Restore the right (review) sidebar's open state for the new session.
        let restored_open = new_session_id
            .as_ref()
            .and_then(|id| ui_state::read(cx, |store| store.get_right_panel_open(id)))
            .unwrap_or(false);

        // Animate to the restored state if it differs from the current one.
        if restored_open == self.right_sidebar_collapsed {
            // (collapsed == !open) — they differ, so kick the animation.
            self.right_animator.start(restored_open, cx);
            cx.notify();
        }
        self.right_sidebar_collapsed = !restored_open;

        // Point the panel at the new session when it is open (clears stale
        // data and requests fresh); a closed panel stays detached until opened.
        self.right_panel_session_id = new_session_id.clone();
        let panel_session_id = restored_open.then(|| new_session_id.clone()).flatten();
        self.right_panel.update(cx, |panel, cx| {
            panel.set_session(panel_session_id, cx);
        });
    }
}

impl Focusable for MainScreen {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MainScreen {
    fn render(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // Get current chat state from global Gpui. Whether the listing
        // arrived is read first: the listing is stored before the flag, so a
        // set flag vouches for the sessions read after it.
        let sessions_loaded = cx
            .try_global::<Gpui>()
            .is_some_and(|g| g.chat_sessions_loaded());
        let (
            sessions,
            session_lifecycles,
            current_session_id,
            current_activity_state,
            current_model,
            plan_state,
            current_sandbox_policy,
            current_permission_tier,
            current_worktree_data,
            current_last_usage,
            current_total_usage,
            current_mcp_servers,
            mcp_server_statuses,
            current_builtin_tools,
        ) = if let Some(gpui) = cx.try_global::<Gpui>() {
            (
                gpui.get_chat_sessions(),
                gpui.get_session_lifecycles(),
                gpui.get_current_session_id(),
                gpui.current_session_activity_state.lock().unwrap().clone(),
                gpui.get_current_model(),
                gpui.get_plan_state(),
                gpui.get_current_sandbox_policy(),
                gpui.get_current_permission_tier(),
                gpui.get_current_worktree_data(),
                gpui.get_current_session_last_usage(),
                gpui.get_current_session_total_usage(),
                gpui.get_current_mcp_servers(),
                gpui.get_mcp_server_statuses(),
                gpui.get_current_builtin_tools(),
            )
        } else {
            (
                Vec::new(),
                HashMap::new(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Vec::new(),
                Default::default(),
                Vec::new(),
            )
        };

        // Saving a project changes no session; the sidebar ignores an
        // unchanged set.
        let persisted_projects = cx
            .try_global::<Gpui>()
            .map(|g| g.persisted_projects.lock().unwrap().clone())
            .unwrap_or_default();
        self.project_sidebar.update(cx, |sidebar, cx| {
            sidebar.set_persisted_projects(persisted_projects, cx);
        });

        // Update project sidebar if needed
        if self.sessions != sessions
            || self.session_lifecycles != session_lifecycles
            || self.current_session_id != current_session_id
            || (sessions_loaded && !self.sidebar_sessions_synced)
        {
            self.sidebar_sessions_synced = sessions_loaded;
            let previous_session_id = self.current_session_id.clone();
            self.sessions = sessions.clone();
            self.session_lifecycles = session_lifecycles.clone();
            self.current_session_id = current_session_id.clone();

            self.project_sidebar.update(cx, |sidebar, cx| {
                sidebar.update_sessions(sessions.clone(), session_lifecycles, sessions_loaded, cx);
                sidebar.set_selected_session(current_session_id.clone(), cx);
            });

            // Handle session change: load draft for new session
            if previous_session_id != current_session_id {
                self.handle_session_change(
                    previous_session_id,
                    current_session_id.clone(),
                    window,
                    cx,
                );
            }
        }

        let session_name = current_session_id
            .as_ref()
            .and_then(|id| self.sessions.iter().find(|session| &session.id == id))
            .map(|session| SharedString::from(session.name.clone()))
            .unwrap_or_default();
        self.session_title.update(cx, |title, cx| {
            title.set_session(current_session_id.clone(), session_name, cx)
        });

        self.offer_returned_draft(window, cx);
        self.offer_prepared_handoff(window, cx);

        // Check for pending edit (message editing)
        if let Some(gpui) = cx.try_global::<Gpui>()
            && let Some(pending_edit) = gpui.take_pending_edit()
        {
            self.handle_message_edit_ready(
                pending_edit.content,
                pending_edit.attachments,
                pending_edit.edit,
                window,
                cx,
            );
        }

        // Ensure InputArea stays in sync with the current model
        let selected_model = self.input_area.read(cx).current_model();
        if selected_model != current_model {
            debug!(
                "Current model changed from {:?} to {:?}",
                selected_model, current_model
            );
            let model_to_set = current_model.clone();
            self.input_area.update(cx, |input_area, cx| {
                input_area.set_current_model(model_to_set, window, cx);
            });
        }

        // Ensure context token limit cache is populated for the current model.
        // We check the cached model name against current_model so the (cheap) file
        // I/O only happens once per model change, not every frame.
        let cache_model = self.context_limit_cache.as_ref().map(|(m, _)| m.as_str());
        let needs_refresh = match (&current_model, cache_model) {
            (Some(model), Some(cached)) => model.as_str() != cached,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if needs_refresh {
            self.context_limit_cache = current_model.as_ref().and_then(|model_name| {
                llm::provider_config::ConfigurationSystem::load()
                    .ok()
                    .and_then(|config| {
                        config
                            .context_limit(model_name)
                            .map(|limit| (model_name.clone(), limit))
                    })
            });
        }

        if let Some(policy) = current_sandbox_policy
            && self.input_area.read(cx).current_sandbox_policy() != policy
        {
            self.input_area.update(cx, |input_area, cx| {
                input_area.set_current_sandbox_policy(policy.clone(), window, cx);
            });
        }

        let current_effort = cx
            .try_global::<Gpui>()
            .map(|gpui| gpui.get_current_effort())
            .unwrap_or_default();
        if self.input_area.read(cx).effort_choice(cx) != &current_effort {
            self.input_area.update(cx, |input_area, cx| {
                input_area.set_effort_choice(current_effort, window, cx);
            });
        }

        if let Some(tier) = current_permission_tier
            && self.input_area.read(cx).current_permission_tier() != tier
        {
            self.input_area.update(cx, |input_area, cx| {
                input_area.set_current_permission_tier(tier, window, cx);
            });
        }

        // Sync the MCP servers and built-in tool groups to the input-bar
        // toggle menu (the setters no-op when unchanged).
        self.input_area.update(cx, |input_area, cx| {
            input_area.set_mcp_servers(current_mcp_servers, mcp_server_statuses, cx);
            input_area.set_builtin_tools(current_builtin_tools, cx);
        });

        // Sync worktree data to the WorktreeSelector (only when changed)
        if current_worktree_data != self.last_worktree_data {
            self.last_worktree_data = current_worktree_data.clone();
            if let Some(wt_data) = current_worktree_data {
                self.input_area.update(cx, |input_area, cx| {
                    let selector = input_area.worktree_selector().clone();
                    selector.update(cx, |sel, cx| {
                        sel.set_worktrees(
                            &wt_data.worktrees,
                            wt_data.current_worktree_path.as_ref(),
                            wt_data.is_git_repo,
                            window,
                            cx,
                        );
                    });
                });
            }
        }

        // Update InputArea with current agent state
        let externally_locked = current_activity_state
            .as_ref()
            .is_some_and(|s| s.is_running_externally());

        let agent_is_running = if let Some(state) = &current_activity_state {
            !state.is_terminal()
        } else {
            false
        };

        // Determine whether the current session can be "resumed" (e.g. the
        // last message is a user message or an assistant tool-call) AND no
        // agent loop is currently running. This drives the floating Resume
        // button overlay on top of the MessagesView.
        let session_is_resumable = current_session_id
            .as_ref()
            .and_then(|id| self.sessions.iter().find(|m| &m.id == id))
            .map(|m| m.is_resumable)
            .unwrap_or(false);
        let show_resume = session_is_resumable && !agent_is_running && !externally_locked;
        self.messages_view.read(cx).set_is_resumable(show_resume);

        let cancel_enabled = if agent_is_running && !externally_locked {
            if let (Some(gpui), Some(session_id)) = (cx.try_global::<Gpui>(), &current_session_id) {
                !gpui
                    .session_stop_requests
                    .lock()
                    .unwrap()
                    .contains(session_id)
            } else {
                true
            }
        } else {
            false
        };

        // Build the context usage breakdown from the current session's
        // last_usage (stored in Gpui global, immune to sessions overwrites)
        // combined with the cached model context limit.
        let context_usage = self
            .context_limit_cache
            .as_ref()
            .and_then(|(_model, limit)| {
                if *limit == 0 {
                    return None;
                }
                let usage = current_last_usage.as_ref()?;
                if usage.input_tokens == 0
                    && usage.output_tokens == 0
                    && usage.cache_read_input_tokens == 0
                    && usage.cache_creation_input_tokens == 0
                {
                    return None;
                }
                Some(crate::shared::context_breakdown::ContextUsage {
                    input_tokens: usage.input_tokens,
                    cache_write_tokens: usage.cache_creation_input_tokens,
                    cache_read_tokens: usage.cache_read_input_tokens,
                    output_tokens: usage.output_tokens,
                    limit: *limit,
                })
            });

        // Session total: usage summed across the active node path. Shown as a
        // proportional (full-width) bar, so the context limit is not required.
        let context_total_usage = current_total_usage.as_ref().and_then(|usage| {
            if usage.input_tokens == 0
                && usage.output_tokens == 0
                && usage.cache_read_input_tokens == 0
                && usage.cache_creation_input_tokens == 0
            {
                return None;
            }
            let limit = self
                .context_limit_cache
                .as_ref()
                .map(|(_model, limit)| *limit)
                .unwrap_or(0);
            Some(crate::shared::context_breakdown::ContextUsage {
                input_tokens: usage.input_tokens,
                cache_write_tokens: usage.cache_creation_input_tokens,
                cache_read_tokens: usage.cache_read_input_tokens,
                output_tokens: usage.output_tokens,
                limit,
            })
        });

        let sub_agent_transcript = current_session_id.as_deref().and_then(|id| {
            code_assistant_core::persistence::layout::sub_agent_parent(id)
                .map(|(parent, agent_id)| (parent.to_string(), agent_id))
        });
        self.input_area.update(cx, |input_area, _cx| {
            input_area.set_agent_state(agent_is_running, cancel_enabled, externally_locked);
            input_area.set_sub_agent_transcript(sub_agent_transcript);
            input_area.set_context_usage(context_usage);
            input_area.set_context_total_usage(context_total_usage);
        });

        let plan_for_banner = plan_state.clone().filter(|plan| !plan.entries.is_empty());
        let plan_visible = plan_for_banner.is_some();
        let plan_for_update = plan_for_banner.clone();
        self.plan_banner.update(cx, |banner, cx| {
            banner.set_plan(plan_for_update, self.plan_collapsed, cx);
        });

        // If a folder was selected from the picker, create the dialog now (we have window access)
        if let Some(path) = self.pending_project_path.take() {
            self.show_new_project_dialog(path, window, cx);
        }

        let new_project_dialog = self.new_project_dialog.clone();
        let about_dialog = self.about_dialog.clone();
        self.tick_sidebar_animations(window, cx);
        let sidebar_scale = self.sidebar_animation_scale();
        let right_sidebar_scale = self.right_sidebar_animation_scale();
        let permission_prompts = self.render_permission_prompts(cx);
        self.sync_question_prompt(window, cx);
        let question_prompt = self.question_prompt.clone();
        let new_context_prompt = self.render_new_context_target_prompt(cx);
        let mcp_login_prompt = self.render_mcp_login_prompt(cx);

        // Main container with titlebar and content
        div()
            .on_action(|_: &CloseWindow, window, _| {
                window.remove_window();
            })
            .on_action(cx.listener(Self::on_cancel_agent))
            .capture_action(|_: &gpui_kit::base::input::Copy, window, cx| {
                selection_guard::copy_tidied(window, cx)
            })
            .bg(cx.theme().background)
            .track_focus(&self.focus_handle(cx))
            .relative()
            .flex()
            .flex_col() // Main container as column layout
            .size_full() // Constrain to window size
            // Custom titlebar
            .child(
                div()
                    .id("custom-titlebar")
                    // Empty space moves the window; see `titlebar_drag`.
                    .on_mouse_down(gpui_kit::MouseButton::Left, {
                        let press = self.titlebar_press.clone();
                        move |event, window, _| titlebar_drag::on_press(&press, event, window)
                    })
                    .child({
                        let press = self.titlebar_press.clone();
                        gpui_kit::canvas(
                            |_, _, _| {},
                            move |_, _, window, _| titlebar_drag::track(press.clone(), window),
                        )
                        .absolute()
                        .size_0()
                    })
                    .flex_none()
                    .h(px(48.))
                    .w_full()
                    .bg(cx.theme().title_bar)
                    .border_b_1()
                    .border_color(cx.theme().title_bar_border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    // Left padding for macOS traffic lights (doubled for more space)
                    .pl(px(86.))
                    .pr(px(16.))
                    // Left side - controls, then the session's name
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            // Project sidebar toggle button
                            .child(
                                div()
                                    .id("toggle-sidebar-btn")
                                    .size(px(28.))
                                    .rounded_sm()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(cx.theme().muted))
                                    .child(
                                        Icon::default()
                                            .path(SharedString::from(if self.sidebar_collapsed {
                                                "icons/panel_left_open.svg"
                                            } else {
                                                "icons/panel_left_close.svg"
                                            }))
                                            .with_size(Size::Small)
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .on_click(cx.listener(Self::on_toggle_project_sidebar)),
                            )
                            // Theme toggle button
                            .child(
                                div()
                                    .id("toggle-theme-btn")
                                    .size(px(28.))
                                    .rounded_sm()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(cx.theme().muted))
                                    .child(
                                        Icon::default()
                                            .path(SharedString::from(if cx.theme().is_dark() {
                                                "icons/theme_light.svg"
                                            } else {
                                                "icons/theme_dark.svg"
                                            }))
                                            .with_size(Size::Small)
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .on_click(cx.listener(Self::on_toggle_theme)),
                            )
                            // Zoom out button
                            .child(
                                div()
                                    .id("zoom-out-btn")
                                    .size(px(28.))
                                    .rounded_sm()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(cx.theme().muted))
                                    .child(
                                        Icon::default()
                                            .path(SharedString::from("icons/zoom_out.svg"))
                                            .with_size(Size::Small)
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .on_click(cx.listener(Self::on_zoom_out)),
                            )
                            // Zoom level indicator
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(SharedString::from(format!(
                                        "{}%",
                                        (self.ui_scale * 100.0).round() as u32
                                    ))),
                            )
                            // Zoom in button
                            .child(
                                div()
                                    .id("zoom-in-btn")
                                    .size(px(28.))
                                    .rounded_sm()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(cx.theme().muted))
                                    .child(
                                        Icon::default()
                                            .path(SharedString::from("icons/zoom_in.svg"))
                                            .with_size(Size::Small)
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .on_click(cx.listener(Self::on_zoom_in)),
                            )
                            .child(
                                div()
                                    .ml_4()
                                    .min_w_0()
                                    .flex()
                                    .child(self.session_title.clone()),
                            ),
                    )
                    // Right side - about + settings buttons
                    .child(
                        div()
                            .flex_none()
                            .ml_4()
                            .flex()
                            .items_center()
                            .gap_1()
                            // Right panel views: a click opens the panel on
                            // a view or switches to it; clicking the shown
                            // one closes the panel.
                            .child({
                                let shown = (!self.right_sidebar_collapsed)
                                    .then(|| self.right_panel.read(cx).active_view());
                                let screen = cx.entity().downgrade();
                                div().mr_1().child(
                                    crate::shared::segmented_switch::segmented_toggle(
                                        "right-panel-view",
                                        right_panel::RightPanelView::ALL,
                                        shown,
                                        move |view, _, cx| {
                                            screen
                                                .update(cx, |screen, cx| {
                                                    screen.on_right_panel_view_clicked(view, cx)
                                                })
                                                .ok();
                                        },
                                        window,
                                        cx,
                                    ),
                                )
                            })
                            // A newer release, when there is one
                            .children(self.render_update_control(cx))
                            // Voice mode, next to the right panel views
                            .children(self.render_voice_controls(cx))
                            .child(
                                div()
                                    .id("about-btn")
                                    .size(px(28.))
                                    .rounded_sm()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(cx.theme().muted))
                                    .child(
                                        Icon::default()
                                            .path(SharedString::from("icons/info.svg"))
                                            .with_size(Size::Small)
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .on_click(cx.listener(Self::on_open_about)),
                            )
                            // Settings button
                            .child(
                                div()
                                    .id("settings-btn")
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(cx.theme().muted))
                                    .child(
                                        Icon::default()
                                            .path(SharedString::from("icons/settings.svg"))
                                            .with_size(Size::Small)
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Settings"),
                                    )
                                    .on_click(cx.listener(Self::on_open_settings)),
                            ),
                    ),
            )
            // Main content area with project sidebar and messages+input (2-column layout)
            .child(
                div()
                    .size_full()
                    .min_h_0()
                    .flex()
                    .flex_row() // 2-column layout: chat | messages+input
                    // Left sidebar: Chat sessions (animated width). The clip
                    // animates; the sidebar keeps its full width inside.
                    .when(sidebar_scale > 0.0, {
                        let sidebar = self.project_sidebar.clone();
                        let width =
                            animated_width(crate::sidebar::sidebar_width(cx), sidebar_scale);
                        move |el| {
                            el.child(div().flex_none().overflow_hidden().w(width).child(
                                frame_profile::timed("region.sidebar", sidebar.into_any_element()),
                            ))
                        }
                    })
                    .child(
                        // Messages and input (content area) with floating popover
                        div()
                            .bg(cx.theme().popover)
                            .flex()
                            .flex_col()
                            .flex_grow(1.0) // Grow to take available space
                            .flex_shrink(1.0) // Allow shrinking if needed
                            .overflow_hidden() // Prevent overflow
                            .child(
                                // Scroll area wrapper: relative container for popover overlay
                                div()
                                    .relative()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_h_0()
                                    .child(
                                        // Messages display area - virtualized list
                                        frame_profile::timed(
                                            "region.messages",
                                            self.messages_view.clone().into_any_element(),
                                        ),
                                    )
                                    // Status popover - overlaid at bottom of scroll area
                                    .children(self.render_status_popover(cx)),
                            )
                            // Session plan banner (if available)
                            .when(plan_visible, |s| s.child(self.plan_banner.clone()))
                            // Pending tool permission prompts (if any)
                            .children(permission_prompts)
                            .children(question_prompt)
                            .children(new_context_prompt)
                            // An expired MCP login asks before the browser opens
                            .children(mcp_login_prompt)
                            // Input area sits at the bottom
                            .child(
                                div()
                                    .flex_none()
                                    .bg(cx.theme().background)
                                    .border_t_1()
                                    .border_color(cx.theme().border)
                                    // The running monitors and agents,
                                    // above the input and outside the
                                    // scrolling conversation.
                                    .child(self.monitors_panel.clone())
                                    .child(self.agents_panel.clone())
                                    .child(frame_profile::timed(
                                        "region.input",
                                        self.input_area.clone().into_any_element(),
                                    )),
                            )
                            // Files dropped on the chat go to the input;
                            // a layer above it shows where they land.
                            .relative()
                            .group(CHAT_DROP_GROUP)
                            .on_drop(cx.listener(Self::on_drop_project_file))
                            .on_drop(cx.listener(Self::on_drop_external_paths))
                            .child(Self::render_file_drop_highlight(cx)),
                    )
                    // Right sidebar: Review panel (animated width, resizable)
                    .when(right_sidebar_scale > 0.0, {
                        let right_panel = self.right_panel.clone();
                        let border = cx.theme().border;
                        let handle_color = if self.right_sidebar_resizing {
                            cx.theme().drag_border
                        } else {
                            cx.theme().border
                        };
                        // The clip animates; the content keeps its full width and
                        // slides in, so text does not re-wrap on every frame.
                        let content_width = self.right_sidebar_width;
                        let sidebar_width = animated_width(content_width, right_sidebar_scale);
                        let resizing = self.right_sidebar_resizing;
                        let selection_drag = self.selection_drag.clone();
                        let handle_mouse_down =
                            cx.listener(|this, ev: &gpui_kit::MouseDownEvent, _window, cx| {
                                this.right_sidebar_resizing = true;
                                this.resize_start_x = f32::from(ev.position.x);
                                this.resize_start_width = f32::from(this.right_sidebar_width);
                                cx.notify();
                            });
                        move |el| {
                            el.child(
                                div()
                                    .relative()
                                    .flex_none()
                                    .h_full()
                                    .overflow_hidden()
                                    .w(sidebar_width)
                                    .child(
                                        div()
                                            .h_full()
                                            .w(content_width)
                                            .border_l_1()
                                            .border_color(border)
                                            .child(frame_profile::timed(
                                                "region.review",
                                                right_panel.into_any_element(),
                                            )),
                                    )
                                    // Left-edge drag handle to resize the sidebar.
                                    .child(
                                        div()
                                            .id("right-sidebar-resize-handle")
                                            .absolute()
                                            .top_0()
                                            .left_0()
                                            .h_full()
                                            .w(px(6.))
                                            .cursor_col_resize()
                                            .bg(handle_color)
                                            .opacity(if resizing { 1.0 } else { 0.0 })
                                            .hover(|s| s.opacity(1.0))
                                            .on_mouse_down(
                                                gpui_kit::MouseButton::Left,
                                                handle_mouse_down,
                                            ),
                                    )
                                    // Selection drags stay on their side.
                                    .child(selection_guard::fence(selection_drag, px(6.))),
                            )
                        }
                    }),
            )
            // Voice transcript popover below the title bar
            .children(self.render_voice_transcript(cx))
            // Restart-to-update confirmation below the title bar
            .children(self.render_update_confirm(cx))
            // Modal dialog overlay for new project creation
            .when_some(new_project_dialog, |el, dialog| el.child(dialog))
            // Modal "About" dialog overlay
            .when_some(about_dialog, |el, dialog| el.child(dialog))
            // While resizing the sidebar, a transparent full-window overlay
            // captures pointer motion so the drag tracks even over child views.
            .when(self.right_sidebar_resizing, |el| {
                el.child(
                    div()
                        .absolute()
                        .inset_0()
                        .cursor_col_resize()
                        .on_mouse_move(cx.listener(
                            |this, ev: &gpui_kit::MouseMoveEvent, _window, cx| {
                                if !this.right_sidebar_resizing {
                                    return;
                                }
                                // Dragging the left edge leftward widens the sidebar.
                                let delta = f32::from(ev.position.x) - this.resize_start_x;
                                let new_width =
                                    (this.resize_start_width - delta).clamp(320.0, 1800.0);
                                this.right_sidebar_width = px(new_width.round());
                                cx.notify();
                            },
                        ))
                        .on_mouse_up(
                            gpui_kit::MouseButton::Left,
                            cx.listener(|this, _ev: &gpui_kit::MouseUpEvent, _window, cx| {
                                if !this.right_sidebar_resizing {
                                    return;
                                }
                                this.right_sidebar_resizing = false;
                                let width = f32::from(this.right_sidebar_width);
                                crate::update_ui_settings(cx, |s| {
                                    s.right_sidebar_width = Some(width);
                                });
                                cx.notify();
                            }),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod goal_command_tests {
    use super::goal_command_args;

    #[test]
    fn extracts_goal_arguments_without_matching_lookalikes() {
        assert_eq!(
            goal_command_args("/goal all tests pass"),
            Some("all tests pass")
        );
        assert_eq!(goal_command_args("  /GOAL cancel  "), Some("cancel"));
        assert_eq!(goal_command_args("/goal"), Some(""));
        assert_eq!(goal_command_args("/goals nope"), None);
        assert_eq!(goal_command_args("ordinary message"), None);
    }
}
