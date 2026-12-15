pub mod attachment;
mod comments;
pub mod effort_selector;
pub mod mcp_selector;
pub mod model_selector;
pub mod permission_selector;
pub mod sandbox_selector;
mod selector_row;
pub mod skill_completion;
pub mod worktree_selector;

use super::shared::context_breakdown::ContextUsage;
use super::shared::dismiss::TriggerBounds;
use super::shared::file_icons;
use attachment::{AttachmentEvent, AttachmentView};
use base64::Engine;
use code_assistant_core::persistence::{DraftAttachment, MessageEdit};
use code_assistant_core::session::effort::EffortChoice;
use code_assistant_core::ui::ui_events::{BuiltinToolToggle, McpServerHealth, McpServerToggle};
use code_assistant_core::utils::dropped_files::{self, DroppedFile};
use effort_selector::{EffortSelector, EffortSelectorEvent};
use gpui_kit::component::input::{
    Enter, Escape, IndentInline, InputEvent, MoveDown, MoveUp, Paste, Textarea, TextareaState,
};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::{ActiveTheme, Icon, ThemeStyled};
use gpui_kit::{
    Anchor, AnyElement, ClickEvent, ClipboardEntry, Context, CursorStyle, Edges, Entity,
    EventEmitter, FocusHandle, Focusable, Pixels, Render, SharedString, Subscription, Window,
    anchored, deferred, div, prelude::*, px,
};
use llm::capabilities::Effort;
use mcp_selector::{McpSelector, McpSelectorEvent};
use model_selector::{ModelSelector, ModelSelectorEvent};
use permission_selector::{PermissionSelector, PermissionSelectorEvent};
use sandbox::SandboxPolicy;
use sandbox_selector::{SandboxSelector, SandboxSelectorEvent};
use selector_row::DEFAULT_SECONDARY_SELECTORS_WIDTH;
use skill_completion::SlashMenuItem;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use tools_core::permissions::PermissionTier;
use worktree_selector::{WorktreeSelector, WorktreeSelectorEvent};

/// Events emitted by the InputArea component
#[derive(Clone, Debug)]
pub enum InputAreaEvent {
    /// Message submitted with content and attachments
    MessageSubmitted {
        content: String,
        attachments: Vec<DraftAttachment>,
        /// If set, this message is an edit of an earlier one
        editing: Option<MessageEdit>,
    },
    /// Content changed (for draft saving)
    ContentChanged {
        content: String,
        attachments: Vec<DraftAttachment>,
    },
    /// Focus requested on the input
    FocusRequested,
    /// Cancel/stop requested (for agent cancellation)
    CancelRequested,
    /// Cancel edit mode requested (restore original messages)
    CancelEditRequested,
    /// Clear draft requested (before clearing input)
    ClearDraftRequested,

    /// Model selection changed
    ModelChanged { model_name: String },
    /// Reasoning effort changed
    EffortChanged { effort: Effort },
    /// Sandbox mode changed
    SandboxChanged { policy: SandboxPolicy },
    /// Permission tier changed
    PermissionTierChanged { tier: PermissionTier },
    /// An MCP server was toggled on/off for the session.
    McpServerToggled { name: String, enabled: bool },
    /// The user asked to restart an MCP server.
    McpServerRestartRequested { name: String },
    /// The user asked to log an MCP server in (OAuth, through the browser).
    McpServerLoginRequested { name: String },
    /// The MCP menu opened and wants fresh server states.
    McpStatusesRequested,
    /// A built-in tool group was toggled on/off for the session.
    BuiltinToolToggled { id: String, enabled: bool },
    /// User wants to switch to local (no worktree)
    WorktreeSwitchedToLocal,
    /// User selected an existing worktree
    WorktreeSwitched {
        worktree_path: std::path::PathBuf,
        branch: String,
    },
    /// User wants to create a new worktree
    WorktreeCreateRequested,
    /// Worktree selector opened — request fresh data from backend
    WorktreeRefreshRequested,
    /// The draft's line comments changed (added, edited, removed, sent or
    /// loaded with a draft).
    CommentsChanged {
        comments: Vec<code_assistant_core::line_comments::LineComment>,
    },
    /// The user picked a comment in the chip's list: show its place.
    RevealComment {
        comment: code_assistant_core::line_comments::LineComment,
    },
}

/// The composer's slash menu (see [`skill_completion`]).
struct SlashMenu {
    items: Vec<SlashMenuItem>,
    selected: usize,
}

/// Self-contained input area component that handles text input and attachments
pub struct InputArea {
    text_input: Entity<TextareaState>,
    /// Shown while the input is a `/<query>` with at least one match.
    slash_menu: Option<SlashMenu>,
    /// Escape hid the menu; it stays hidden until the text changes.
    slash_menu_dismissed: bool,
    model_selector: Entity<ModelSelector>,
    effort_selector: Entity<EffortSelector>,
    sandbox_selector: Entity<SandboxSelector>,
    permission_selector: Entity<PermissionSelector>,
    worktree_selector: Entity<WorktreeSelector>,
    mcp_selector: Entity<McpSelector>,
    current_model: Option<String>,
    current_sandbox_policy: SandboxPolicy,
    current_permission_tier: PermissionTier,
    attachments: Vec<DraftAttachment>,
    attachment_views: Vec<Entity<AttachmentView>>,
    /// The line comments chip shows its list.
    comments_popover_open: bool,
    comments_chip_trigger: TriggerBounds,
    /// Natural width of the secondary selectors, measured while they are inline.
    secondary_selectors_width: Rc<Cell<Pixels>>,
    /// The secondary selectors don't fit and live behind the "⋯" button.
    selectors_collapsed: bool,
    /// The "⋯" button shows the collapsed selectors.
    selectors_menu_open: bool,
    selectors_menu_trigger: TriggerBounds,
    focus_handle: FocusHandle,

    // Agent state for button rendering
    agent_is_running: bool,
    cancel_enabled: bool,
    externally_locked: bool,
    /// The parent session and sub-agent id when the viewed session is a
    /// sub-agent's transcript, which is read-only.
    sub_agent_transcript: Option<(String, u64)>,

    // Context usage of the last API request (drives the ring + breakdown tooltip)
    context_usage: Option<ContextUsage>,
    // Context usage summed across the active node path of the session
    context_total_usage: Option<ContextUsage>,

    /// The message being edited, if any
    editing: Option<MessageEdit>,

    // Subscriptions
    _input_subscription: Subscription,
    _model_selector_subscription: Subscription,
    _effort_selector_subscription: Subscription,
    _sandbox_selector_subscription: Subscription,
    _permission_selector_subscription: Subscription,
    _worktree_selector_subscription: Subscription,
    _mcp_selector_subscription: Subscription,
}

impl InputArea {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        // Create the text input
        let text_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .placeholder("Type your message...")
        });

        // Subscribe to text input events
        let input_subscription = cx.subscribe_in(&text_input, window, Self::on_input_event);

        // Create the model selector
        let model_selector = cx.new(|cx| ModelSelector::new(window, cx));
        let effort_selector = cx.new(|cx| EffortSelector::new(window, cx));
        let sandbox_selector = cx.new(|cx| SandboxSelector::new(window, cx));
        let permission_selector = cx.new(|cx| PermissionSelector::new(window, cx));
        let worktree_selector = cx.new(|cx| WorktreeSelector::new(window, cx));
        let mcp_selector = cx.new(|cx| McpSelector::new(window, cx));

        // Subscribe to model selector events
        let model_selector_subscription =
            cx.subscribe_in(&model_selector, window, Self::on_model_selector_event);
        let effort_selector_subscription =
            cx.subscribe_in(&effort_selector, window, Self::on_effort_selector_event);
        let sandbox_selector_subscription =
            cx.subscribe_in(&sandbox_selector, window, Self::on_sandbox_selector_event);
        let permission_selector_subscription = cx.subscribe_in(
            &permission_selector,
            window,
            Self::on_permission_selector_event,
        );
        let worktree_selector_subscription =
            cx.subscribe_in(&worktree_selector, window, Self::on_worktree_selector_event);
        let mcp_selector_subscription =
            cx.subscribe_in(&mcp_selector, window, Self::on_mcp_selector_event);

        Self {
            text_input,
            slash_menu: None,
            slash_menu_dismissed: false,
            model_selector,
            effort_selector,
            sandbox_selector,
            permission_selector,
            worktree_selector,
            mcp_selector,
            current_model: None,
            current_sandbox_policy: SandboxPolicy::DangerFullAccess,
            current_permission_tier: PermissionTier::default(),
            attachments: Vec::new(),
            attachment_views: Vec::new(),
            comments_popover_open: false,
            comments_chip_trigger: TriggerBounds::default(),
            secondary_selectors_width: Rc::new(Cell::new(DEFAULT_SECONDARY_SELECTORS_WIDTH)),
            selectors_collapsed: false,
            selectors_menu_open: false,
            selectors_menu_trigger: TriggerBounds::default(),
            focus_handle: cx.focus_handle(),

            agent_is_running: false,
            cancel_enabled: false,
            externally_locked: false,
            sub_agent_transcript: None,
            context_usage: None,
            context_total_usage: None,

            editing: None,

            _input_subscription: input_subscription,
            _model_selector_subscription: model_selector_subscription,
            _effort_selector_subscription: effort_selector_subscription,
            _sandbox_selector_subscription: sandbox_selector_subscription,
            _permission_selector_subscription: permission_selector_subscription,
            _worktree_selector_subscription: worktree_selector_subscription,
            _mcp_selector_subscription: mcp_selector_subscription,
        }
    }

    /// Set the input value and attachments (for loading drafts)
    pub fn set_content(
        &mut self,
        text: String,
        attachments: Vec<DraftAttachment>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Update text input
        self.text_input.update(cx, |text_input, cx| {
            text_input.set_value(text, window, cx);
        });
        self.refresh_slash_menu(cx);

        // Update attachments
        self.attachments = attachments;
        self.comments_popover_open = false;
        self.rebuild_attachment_views(cx);
        cx.emit(InputAreaEvent::CommentsChanged {
            comments: self.comments().to_vec(),
        });
    }

    /// Set content for editing a message.
    ///
    /// `editing` doubles as the edit-mode flag: `Some(_)` shows the
    /// editing banner, `None` clears edit mode. Like `set_content`, this emits
    /// no change event: callers that need the draft saved save it themselves.
    pub fn set_content_for_edit(
        &mut self,
        text: String,
        attachments: Vec<DraftAttachment>,
        editing: Option<MessageEdit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing = editing;
        self.set_content(text, attachments, window, cx);
        cx.notify();
    }

    /// The message being edited, if any.
    /// `Some(_)` indicates the input is currently in edit mode.
    pub fn editing(&self) -> Option<MessageEdit> {
        self.editing
    }

    /// Clear the edit mode state
    fn clear_edit_mode(&mut self) {
        self.editing = None;
    }

    /// Put the keyboard focus into the text field.
    pub(crate) fn focus_text(&self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = self.text_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    /// Check if we're currently in edit mode (editing an existing message)
    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    /// Cancel edit mode - clears input and emits event to restore original messages
    pub fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            self.editing = None;
            self.clear(window, cx);
            cx.emit(InputAreaEvent::CancelEditRequested);
        }
    }

    /// Sync the dropdown with the current model selection
    pub fn set_current_model(
        &mut self,
        model_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.current_model = model_name.clone();
        self.model_selector.update(cx, |selector, cx| {
            selector.set_current_model(model_name, window, cx)
        });
    }

    /// Read the currently selected model name
    pub fn current_model(&self) -> Option<String> {
        self.current_model.clone()
    }

    /// Sync the effort selector with the session's model and effort
    pub fn set_effort_choice(
        &mut self,
        choice: EffortChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.effort_selector
            .update(cx, |selector, cx| selector.set_choice(choice, window, cx));
    }

    pub fn effort_choice<'a>(&self, cx: &'a gpui_kit::App) -> &'a EffortChoice {
        self.effort_selector.read(cx).choice()
    }

    pub fn set_current_sandbox_policy(
        &mut self,
        policy: SandboxPolicy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.current_sandbox_policy = policy.clone();
        self.sandbox_selector.update(cx, |selector, cx| {
            selector.set_policy(policy, window, cx);
        });
    }

    pub fn current_sandbox_policy(&self) -> SandboxPolicy {
        self.current_sandbox_policy.clone()
    }

    pub fn set_current_permission_tier(
        &mut self,
        tier: PermissionTier,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.current_permission_tier = tier;
        self.permission_selector.update(cx, |selector, cx| {
            selector.set_tier(tier, window, cx);
        });
    }

    pub fn current_permission_tier(&self) -> PermissionTier {
        self.current_permission_tier
    }

    /// Ensure the model list stays up to date
    #[allow(dead_code)]
    pub fn refresh_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model_selector
            .update(cx, |selector, cx| selector.refresh_models(window, cx));
    }

    /// Clear the input content
    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Clear text input
        self.text_input.update(cx, |text_input, cx| {
            text_input.set_value("", window, cx);
        });
        self.refresh_slash_menu(cx);

        // Clear attachments
        let had_comments = !self.comments().is_empty();
        self.attachments.clear();
        self.attachment_views.clear();
        self.comments_popover_open = false;
        if had_comments {
            cx.emit(InputAreaEvent::CommentsChanged {
                comments: Vec::new(),
            });
        }

        // Clear edit mode
        self.clear_edit_mode();
    }

    /// Get current content (text and attachments)
    #[allow(dead_code)]
    pub fn get_content(&self, cx: &gpui_kit::App) -> (String, Vec<DraftAttachment>) {
        let text = self.text_input.read(cx).value().to_string();
        (text, self.attachments.clone())
    }

    /// Whether the composer holds nothing: no text, no attachments, and no
    /// message being edited.
    pub fn is_blank(&self, cx: &gpui_kit::App) -> bool {
        self.text_input.read(cx).value().trim().is_empty()
            && self.attachments.is_empty()
            && self.editing.is_none()
    }

    /// Whether there is something to send: text, or attachments such as
    /// images or review comments.
    fn has_sendable_content(&self, cx: &gpui_kit::App) -> bool {
        !self.text_input.read(cx).value().trim().is_empty() || !self.attachments.is_empty()
    }

    /// Whether the composer's content may be sent now: there is something to
    /// send, the session takes input, and no other instance runs it. The send
    /// button and Enter both follow this.
    fn can_send(&self, cx: &gpui_kit::App) -> bool {
        self.has_sendable_content(cx) && !self.externally_locked && !self.is_read_only()
    }

    /// Update agent state for button rendering
    pub fn set_agent_state(
        &mut self,
        agent_is_running: bool,
        cancel_enabled: bool,
        externally_locked: bool,
    ) {
        self.agent_is_running = agent_is_running;
        self.cancel_enabled = cancel_enabled;
        self.externally_locked = externally_locked;
    }

    #[cfg(test)]
    pub(crate) fn sub_agent_transcript(&self) -> Option<&(String, u64)> {
        self.sub_agent_transcript.as_ref()
    }

    /// Mark the viewed session as a sub-agent's transcript (or not).
    pub fn set_sub_agent_transcript(&mut self, transcript: Option<(String, u64)>) {
        self.sub_agent_transcript = transcript;
    }

    /// Whether the viewed session takes no input: a sub-agent's transcript
    /// can be read, not written to, and its selectors change nothing.
    fn is_read_only(&self) -> bool {
        self.sub_agent_transcript.is_some()
    }

    /// Update the context usage of the last API request (drives the ring and
    /// its breakdown tooltip).
    pub fn set_context_usage(&mut self, usage: Option<ContextUsage>) {
        self.context_usage = usage;
    }

    /// Update the session-total context usage (summed across the active node
    /// path), shown as a second section in the breakdown tooltip.
    pub fn set_context_total_usage(&mut self, usage: Option<ContextUsage>) {
        self.context_total_usage = usage;
    }
    /// Handle the Enter action in the capture phase.
    ///
    /// For plain Enter (no modifiers), we intercept the action *before* it
    /// reaches the inner `Input` component.  This prevents `InputState::enter()`
    /// from inserting a newline character into the text buffer.  We submit the
    /// message directly and stop propagation.
    ///
    /// For secondary Enter (Shift+Enter), we let the action propagate so the
    /// `Input` component inserts a line break as usual.
    fn on_enter(&mut self, action: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_read_only() {
            cx.stop_propagation();
            return;
        }
        if !action.secondary {
            let current_text = self.text_input.read(cx).value().to_string();

            // While the slash menu offers entries for a `/<query>`, Enter
            // accepts the highlighted one (inserting `/<name> `); do not
            // submit or insert a newline. With the menu dismissed, the `/...`
            // is an ordinary message.
            let skills = Self::skills(cx);
            if skill_completion::enter_accepts_menu_item(&current_text, &skills)
                && self.accept_slash_item(window, cx)
            {
                cx.stop_propagation();
                return;
            }

            // Submit only what the send button would send; otherwise keep
            // the text as it is
            if !self.can_send(cx) {
                // Stop propagation so InputState::enter() doesn't insert a newline
                cx.stop_propagation();
                return;
            }

            // Capture editing before clearing
            let editing = self.editing;

            // Clear draft before doing anything else
            cx.emit(InputAreaEvent::ClearDraftRequested);

            // Emit event for RootView to handle
            cx.emit(InputAreaEvent::MessageSubmitted {
                content: current_text,
                attachments: self.attachments.clone(),
                editing,
            });

            // Clear the input and attachments
            self.clear(window, cx);

            // Stop propagation so InputState::enter() doesn't insert a newline
            cx.stop_propagation();
        }
        // For secondary (Shift+Enter), let it propagate to Input for newline insertion
    }

    /// Handle paste events (for images).
    ///
    /// Registered via `capture_action` so it fires during the capture phase
    /// (top-down), *before* the inner `Input` component sees the `Paste`
    /// action.  GPUI stops action propagation by default during the bubble
    /// phase, so a regular `on_action` would never reach us — the `Input`
    /// handles it first and the action stops there.  Using capture avoids
    /// this problem and the event still propagates to the `Input` for normal
    /// text pasting.
    fn on_paste(&mut self, _: &Paste, _window: &mut Window, cx: &mut Context<Self>) {
        if self.is_read_only() {
            return;
        }
        if let Some(clipboard_item) = cx.read_from_clipboard() {
            let prev_count = self.attachments.len();

            for entry in clipboard_item.into_entries() {
                if let ClipboardEntry::Image(image) = entry {
                    let attachment = DraftAttachment::Image {
                        content: base64::engine::general_purpose::STANDARD.encode(&image.bytes),
                        mime_type: image.format.mime_type().to_string(),
                        width: None,
                        height: None,
                    };

                    self.attachments.push(attachment);
                }
            }

            if self.attachments.len() > prev_count {
                self.rebuild_attachment_views(cx);
                self.emit_content_changed(cx);
                cx.notify();
            }
        }
    }

    /// Add an attachment to the draft (context handed over from elsewhere).
    pub fn add_attachment(&mut self, attachment: DraftAttachment, cx: &mut Context<Self>) {
        if self.is_read_only() {
            return;
        }
        self.attachments.push(attachment);
        self.rebuild_attachment_views(cx);
        self.emit_content_changed(cx);
        cx.notify();
    }

    /// Files dropped on the chat, each with the path that names it for the
    /// model. Small text files and images are attached; anything else is
    /// mentioned by its path in the text. The files are read off the UI
    /// thread.
    pub fn add_dropped_files(
        &mut self,
        files: Vec<(std::path::PathBuf, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_read_only() || files.is_empty() {
            return;
        }
        let prepared = cx.background_spawn(async move {
            files
                .iter()
                .map(|(path, label)| dropped_files::prepare_dropped_file(path, label))
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let prepared = prepared.await;
            this.update_in(cx, |this, window, cx| {
                this.apply_dropped_files(prepared, window, cx)
            })
            .ok();
        })
        .detach();
    }

    fn apply_dropped_files(
        &mut self,
        prepared: Vec<DroppedFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_read_only() {
            return;
        }
        let mut references = Vec::new();
        let attached_before = self.attachments.len();
        for file in prepared {
            match file {
                DroppedFile::Attachment(attachment) => self.attachments.push(attachment),
                DroppedFile::Reference(label) => references.push(label),
            }
        }
        if !references.is_empty() {
            self.text_input.update(cx, |input, cx| {
                let value = input.value();
                let gap = if value.is_empty() || value.ends_with(char::is_whitespace) {
                    ""
                } else {
                    " "
                };
                let text = format!("{gap}{} ", dropped_files::mention(&references));
                input.insert(&text, window, cx);
            });
        }
        if self.attachments.len() > attached_before {
            self.rebuild_attachment_views(cx);
        }
        self.focus_text(window, cx);
        self.emit_content_changed(cx);
        cx.notify();
    }

    /// Remove an attachment by index
    fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.attachments.len() {
            self.attachments.remove(index);

            // Rebuild attachment views with updated indices
            self.rebuild_attachment_views(cx);

            // Emit content changed event
            self.emit_content_changed(cx);

            cx.notify();
        }
    }

    /// Rebuild attachment views when attachments change
    fn rebuild_attachment_views(&mut self, cx: &mut Context<Self>) {
        self.attachment_views.clear();

        for (index, attachment) in self.attachments.iter().enumerate() {
            // Comments show as one chip, not as a tile.
            if matches!(attachment, DraftAttachment::LineComments { .. }) {
                continue;
            }
            let attachment_view = cx.new(|cx| AttachmentView::new(attachment.clone(), index, cx));

            // Subscribe to attachment events
            cx.subscribe(
                &attachment_view,
                |view, _attachment_view, event: &AttachmentEvent, cx| match event {
                    AttachmentEvent::Remove(index) => {
                        view.remove_attachment(*index, cx);
                    }
                },
            )
            .detach();

            self.attachment_views.push(attachment_view);
        }
    }

    /// The session's skills, none before the app registered its global.
    fn skills(cx: &gpui_kit::App) -> Vec<code_assistant_core::session::service::SkillCatalogEntry> {
        cx.try_global::<crate::Gpui>()
            .map(|gpui| gpui.skills())
            .unwrap_or_default()
    }

    /// Recompute the slash menu from the input text.
    fn refresh_slash_menu(&mut self, cx: &mut Context<Self>) {
        let text = self.text_input.read(cx).value().to_string();
        let skills = Self::skills(cx);
        let items = skill_completion::slash_menu_items(&text, &skills);
        self.slash_menu = if items.is_empty() || self.slash_menu_dismissed {
            None
        } else {
            // Keep the highlighted entry across keystrokes while it is listed.
            let selected = self
                .slash_menu
                .as_ref()
                .and_then(|menu| menu.items.get(menu.selected))
                .and_then(|prev| items.iter().position(|item| item.label == prev.label))
                .unwrap_or(0);
            Some(SlashMenu { items, selected })
        };
        cx.notify();
    }

    /// Replace the input with the highlighted slash-menu entry. Returns false
    /// when no menu is open.
    fn accept_slash_item(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(selected) = self.slash_menu.as_ref().map(|menu| menu.selected) else {
            return false;
        };
        self.accept_slash_item_at(selected, window, cx);
        true
    }

    fn accept_slash_item_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(insert) = self
            .slash_menu
            .as_ref()
            .and_then(|menu| menu.items.get(ix))
            .map(|item| item.insert.clone())
        else {
            return;
        };
        // Replace the typed `/...` and leave the caret after the insertion,
        // as accepting a completion does. `replace` emits `Change`, which
        // refreshes the menu.
        self.text_input.update(cx, |state, cx| {
            state.select_all(window, cx);
            state.replace(insert, window, cx);
        });
    }

    /// Up/Down/Tab/Escape move through, accept or hide the slash menu while it is open;
    /// otherwise they reach the textarea as usual. Registered in the capture
    /// phase, see [`Self::on_enter`].
    fn on_slash_menu_up(&mut self, _: &MoveUp, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.slash_menu {
            menu.selected = menu.selected.saturating_sub(1);
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn on_slash_menu_down(&mut self, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.slash_menu {
            menu.selected = (menu.selected + 1).min(menu.items.len().saturating_sub(1));
            cx.stop_propagation();
            cx.notify();
        }
    }

    /// Tab accepts the highlighted entry like Enter does, but never submits:
    /// on a complete name (`/review`) it still completes to `/review `.
    fn on_slash_menu_tab(&mut self, _: &IndentInline, window: &mut Window, cx: &mut Context<Self>) {
        if self.accept_slash_item(window, cx) {
            cx.stop_propagation();
        }
    }

    fn on_slash_menu_escape(&mut self, _: &Escape, _: &mut Window, cx: &mut Context<Self>) {
        if self.slash_menu.take().is_some() {
            self.slash_menu_dismissed = true;
            cx.stop_propagation();
            cx.notify();
        }
    }

    /// The slash menu, anchored above the input box.
    fn render_slash_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.slash_menu.as_ref()?;
        let selected = menu.selected;
        let items: Vec<_> = menu
            .items
            .iter()
            .enumerate()
            .map(|(ix, item)| {
                ListItem::new(ix)
                    .selected(ix == selected)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.accept_slash_item_at(ix, window, cx)
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_baseline()
                            .gap_2()
                            .text_sm()
                            .child(div().flex_none().child(item.label.clone()))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(item.detail.clone()),
                            ),
                    )
            })
            .collect();
        Some(
            deferred(
                anchored()
                    .anchor(Anchor::BottomLeft)
                    .snap_to_window_with_margin(Edges::all(px(8.)))
                    .child(
                        div()
                            .id("slash-menu")
                            .occlude()
                            .popover_style(cx)
                            .shadow_md()
                            .p_1()
                            .mb_1()
                            .min_w(px(240.))
                            .max_w(px(480.))
                            .max_h(px(240.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .children(items),
                    ),
            )
            .into_any_element(),
        )
    }

    /// Emit content changed event
    fn emit_content_changed(&mut self, cx: &mut Context<Self>) {
        let text = self.text_input.read(cx).value().to_string();
        cx.emit(InputAreaEvent::ContentChanged {
            content: text,
            attachments: self.attachments.clone(),
        });
    }

    /// Handle text input events
    fn on_input_event(
        &mut self,
        _input: &Entity<TextareaState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                self.slash_menu_dismissed = false;
                self.refresh_slash_menu(cx);
                // Emit content changed event for draft saving
                self.emit_content_changed(cx);
            }
            InputEvent::Focus => {
                cx.emit(InputAreaEvent::FocusRequested);
            }
            InputEvent::Blur => {}

            InputEvent::PressEnter { .. } => {
                // Plain Enter is handled by the capture_action handler (on_enter)
                // which intercepts the Enter action before InputState::enter() runs.
                // This event will only fire for secondary Enter (Shift+Enter), which
                // is handled by the Input component inserting a newline directly.
            }
        }
    }

    /// Handle model selector events
    fn on_model_selector_event(
        &mut self,
        _model_selector: &Entity<ModelSelector>,
        event: &ModelSelectorEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ModelSelectorEvent::ModelChanged { model_name } => {
                self.current_model = Some(model_name.clone());
                cx.emit(InputAreaEvent::ModelChanged {
                    model_name: model_name.clone(),
                });
            }
        }
    }

    fn on_effort_selector_event(
        &mut self,
        _selector: &Entity<EffortSelector>,
        event: &EffortSelectorEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EffortSelectorEvent::EffortChanged { effort } => {
                cx.emit(InputAreaEvent::EffortChanged { effort: *effort });
            }
        }
    }

    fn on_sandbox_selector_event(
        &mut self,
        _selector: &Entity<SandboxSelector>,
        event: &SandboxSelectorEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SandboxSelectorEvent::PolicyChanged { policy } => {
                self.current_sandbox_policy = policy.clone();
                self.selectors_menu_open = false;
                cx.emit(InputAreaEvent::SandboxChanged {
                    policy: policy.clone(),
                });
            }
        }
    }

    fn on_permission_selector_event(
        &mut self,
        _selector: &Entity<PermissionSelector>,
        event: &PermissionSelectorEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            PermissionSelectorEvent::TierChanged { tier } => {
                self.current_permission_tier = *tier;
                self.selectors_menu_open = false;
                cx.emit(InputAreaEvent::PermissionTierChanged { tier: *tier });
            }
        }
    }

    fn on_mcp_selector_event(
        &mut self,
        _selector: &Entity<McpSelector>,
        event: &McpSelectorEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            McpSelectorEvent::ServerToggled { name, enabled } => {
                cx.emit(InputAreaEvent::McpServerToggled {
                    name: name.clone(),
                    enabled: *enabled,
                });
            }
            McpSelectorEvent::RestartRequested { name } => {
                cx.emit(InputAreaEvent::McpServerRestartRequested { name: name.clone() });
            }
            McpSelectorEvent::LoginRequested { name } => {
                cx.emit(InputAreaEvent::McpServerLoginRequested { name: name.clone() });
            }
            McpSelectorEvent::Opened => cx.emit(InputAreaEvent::McpStatusesRequested),
            McpSelectorEvent::BuiltinToolToggled { id, enabled } => {
                cx.emit(InputAreaEvent::BuiltinToolToggled {
                    id: id.clone(),
                    enabled: *enabled,
                });
            }
        }
    }

    /// Set the MCP servers shown in the input-bar toggle menu, with the
    /// connection state of each.
    pub fn set_mcp_servers(
        &mut self,
        servers: Vec<McpServerToggle>,
        statuses: BTreeMap<String, McpServerHealth>,
        cx: &mut Context<Self>,
    ) {
        self.mcp_selector.update(cx, |selector, cx| {
            selector.set_servers(servers, cx);
            selector.set_statuses(statuses, cx);
        });
    }

    /// Set the built-in tool groups shown in the same menu.
    pub fn set_builtin_tools(&mut self, groups: Vec<BuiltinToolToggle>, cx: &mut Context<Self>) {
        self.mcp_selector
            .update(cx, |selector, cx| selector.set_builtin_tools(groups, cx));
    }

    fn on_worktree_selector_event(
        &mut self,
        _selector: &Entity<WorktreeSelector>,
        event: &WorktreeSelectorEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(event, WorktreeSelectorEvent::RefreshRequested) {
            self.selectors_menu_open = false;
        }
        match event {
            WorktreeSelectorEvent::SwitchedToLocal => {
                cx.emit(InputAreaEvent::WorktreeSwitchedToLocal);
            }
            WorktreeSelectorEvent::SwitchedToWorktree {
                worktree_path,
                branch,
            } => {
                cx.emit(InputAreaEvent::WorktreeSwitched {
                    worktree_path: worktree_path.clone(),
                    branch: branch.clone(),
                });
            }
            WorktreeSelectorEvent::CreateNewWorktreeRequested => {
                cx.emit(InputAreaEvent::WorktreeCreateRequested);
            }
            WorktreeSelectorEvent::RefreshRequested => {
                cx.emit(InputAreaEvent::WorktreeRefreshRequested);
            }
        }
    }

    /// Get the worktree selector entity for external updates.
    pub fn worktree_selector(&self) -> &Entity<WorktreeSelector> {
        &self.worktree_selector
    }

    /// Handle submit button click
    fn on_submit_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let content = self.text_input.read(cx).value().to_string();

        if self.can_send(cx) {
            // Capture editing before clearing
            let editing = self.editing;

            // FIRST: Clear draft before doing anything else
            cx.emit(InputAreaEvent::ClearDraftRequested);

            // Emit event for RootView to handle
            cx.emit(InputAreaEvent::MessageSubmitted {
                content: content.clone(),
                attachments: self.attachments.clone(),
                editing,
            });

            // Clear the input and attachments
            self.clear(window, cx);
        }
    }

    /// Handle cancel button click
    fn on_cancel_click(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputAreaEvent::CancelRequested);
    }

    /// Render the input area
    fn render_input_area(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let text_input_handle = self.text_input.read(cx).focus_handle(cx);
        let is_focused = text_input_handle.is_focused(window);
        let send_enabled = self.can_send(cx);
        let read_only = self.is_read_only();
        let cancel_enabled = self.cancel_enabled && !read_only;
        let slash_menu = self.render_slash_menu(cx);

        div()
            .id("input-area")
            .flex_none() // Important: don't grow or shrink
            .flex()
            .flex_col() // Column to accommodate attachments area
            .gap_0()
            // Edit mode banner - shows when editing an existing message
            .when(self.is_editing(), |parent| {
                parent.child(
                    div()
                        .px_3()
                        .py_2()
                        .bg(cx.theme().warning.opacity(0.1))
                        .border_b_1()
                        .border_color(cx.theme().warning.opacity(0.3))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    Icon::default()
                                        .path(SharedString::from("icons/pencil.svg"))
                                        .text_color(cx.theme().warning)
                                        .size(px(14.)),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(cx.theme().warning)
                                        .child(edit_banner_text(self.editing)),
                                ),
                        )
                        .child(
                            div()
                                .id("cancel-edit-btn")
                                .p_1()
                                .rounded_sm()
                                .cursor(CursorStyle::PointingHand)
                                .hover(|s| s.bg(cx.theme().warning.opacity(0.15)))
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.cancel_edit(window, cx);
                                }))
                                .child(
                                    Icon::default()
                                        .path(SharedString::from("icons/close.svg"))
                                        .text_color(cx.theme().warning)
                                        .size(px(14.)),
                                ),
                        ),
                )
            })
            // Sub-agent transcript banner
            .when_some(
                self.sub_agent_transcript.clone(),
                |parent, (parent_id, agent_id)| {
                    parent.child(
                        div()
                            .px_3()
                            .py_2()
                            .bg(cx.theme().muted)
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::default()
                                    .path(SharedString::from("icons/lock.svg"))
                                    .text_color(cx.theme().muted_foreground)
                                    .size(px(14.)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "Transcript of sub-agent #{agent_id} (read-only)"
                                    )),
                            )
                            .child(
                                div()
                                    .id("back-to-parent-session")
                                    .px_2()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .text_sm()
                                    .text_color(cx.theme().foreground)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(cx.theme().accent.opacity(0.25)))
                                    .on_click(move |_event, _window, cx| {
                                        if let Some(gpui) = cx.try_global::<crate::Gpui>() {
                                            gpui.cmd_load_session(parent_id.clone(), None);
                                        }
                                    })
                                    .child("Back to parent"),
                            ),
                    )
                },
            )
            // Externally locked banner
            .when(self.externally_locked, |parent| {
                parent.child(
                    div()
                        .px_3()
                        .py_2()
                        .bg(cx.theme().warning.opacity(0.1))
                        .border_b_1()
                        .border_color(cx.theme().warning.opacity(0.3))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::default()
                                .path(SharedString::from("icons/lock.svg"))
                                .text_color(cx.theme().warning)
                                .size(px(14.)),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().warning)
                                .child("Session is active in another instance"),
                        ),
                )
            })
            // Attachments area - show image previews when available
            .when(!self.attachments.is_empty(), |parent| {
                let comments_chip = self.render_comments_chip(window, cx);
                parent.child(
                    div()
                        .p_2()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .flex()
                        .flex_row()
                        .items_end()
                        .gap_2()
                        .flex_wrap()
                        .children(self.attachment_views.iter().cloned())
                        .children(comments_chip),
                )
            })
            // Main input row: [text field + selectors] [buttons]
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .p_2()
                    .gap_2()
                    .when(self.externally_locked || read_only, |el| el.opacity(0.45))
                    // A transcript's selectors and buttons take no clicks.
                    .when(read_only, |el| {
                        el.relative().child(
                            div()
                                .id("read-only-input")
                                .debug_selector(|| "read-only-input".into())
                                .absolute()
                                .size_full()
                                .top_0()
                                .left_0()
                                .occlude()
                                .cursor(CursorStyle::OperationNotAllowed),
                        )
                    })
                    // Left column: text field + selector row (share same width).
                    // `min_w_0` lets it shrink below its content so the buttons
                    // on the right always stay visible.
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child({
                                div()
                                    .bg(cx.theme().popover)
                                    .border(if is_focused { px(2.) } else { px(1.) })
                                    .p(if is_focused { px(0.) } else { px(1.) })
                                    .border_color(if is_focused {
                                        cx.theme().primary
                                    } else {
                                        cx.theme().sidebar_border
                                    })
                                    .rounded_md()
                                    .track_focus(&text_input_handle)
                                    .children(slash_menu)
                                    .child(
                                        Textarea::new(&self.text_input)
                                            .appearance(false)
                                            .disabled(read_only),
                                    )
                            })
                            .child(self.render_selector_row(window, cx)),
                    )
                    // Right column: buttons (vertically centered next to text field)
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .children({
                                let mut buttons = Vec::new();

                                let mut send_button = div()
                                    .id("send-btn")
                                    .size(px(40.))
                                    .rounded_sm()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor(if send_enabled {
                                        CursorStyle::PointingHand
                                    } else {
                                        CursorStyle::OperationNotAllowed
                                    })
                                    .child(file_icons::render_icon(
                                        &file_icons::get().get_type_icon(file_icons::SEND),
                                        22.0,
                                        if send_enabled {
                                            cx.theme().primary
                                        } else {
                                            cx.theme().muted_foreground
                                        },
                                        ">",
                                    ));

                                if send_enabled {
                                    send_button = send_button
                                        .hover(|s| s.bg(cx.theme().muted))
                                        .on_click(cx.listener(Self::on_submit_click));
                                }
                                buttons.push(send_button);

                                // Cancel button
                                let mut cancel_button = div()
                                    .id("cancel-btn")
                                    .size(px(40.))
                                    .rounded_sm()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor(if cancel_enabled {
                                        CursorStyle::PointingHand
                                    } else {
                                        CursorStyle::OperationNotAllowed
                                    })
                                    .child(file_icons::render_icon(
                                        &file_icons::get().get_type_icon(file_icons::STOP),
                                        22.0,
                                        if cancel_enabled {
                                            cx.theme().danger
                                        } else {
                                            cx.theme().muted_foreground
                                        },
                                        "⬜",
                                    ));

                                if cancel_enabled {
                                    cancel_button = cancel_button
                                        .hover(|s| s.bg(cx.theme().muted))
                                        .on_click(cx.listener(Self::on_cancel_click));
                                }

                                buttons.push(cancel_button);

                                buttons
                            }),
                    ),
            )
    }
}

impl Focusable for InputArea {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<InputAreaEvent> for InputArea {}
impl Render for InputArea {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .capture_action(cx.listener(Self::on_enter))
            .capture_action(cx.listener(Self::on_paste))
            .capture_action(cx.listener(Self::on_slash_menu_up))
            .capture_action(cx.listener(Self::on_slash_menu_down))
            .capture_action(cx.listener(Self::on_slash_menu_escape))
            .capture_action(cx.listener(Self::on_slash_menu_tab))
            .on_action({
                let text_input_handle = self.text_input.clone();
                move |_: &crate::InsertLineBreak, window, cx| {
                    // Insert a line break at the current cursor position
                    text_input_handle.update(cx, |input_state, cx| {
                        input_state.insert("\n", window, cx);
                    });
                }
            })
            .track_focus(&self.focus_handle(cx))
            .child(self.render_input_area(window, cx))
    }
}

/// What sending the edited message will do.
fn edit_banner_text(editing: Option<MessageEdit>) -> &'static str {
    match editing {
        Some(MessageEdit { in_place: true, .. }) => "Editing message — this will replace it",
        _ => "Editing message — this will create a new branch",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use code_assistant_core::session::service::SkillCatalogEntry;
    use gpui_kit::{Modifiers, TestAppContext, VisualTestContext};

    fn skill(name: &str) -> SkillCatalogEntry {
        SkillCatalogEntry {
            name: name.to_string(),
            description: "desc".to_string(),
            scope_label: "project".to_string(),
        }
    }

    fn input_area(cx: &mut TestAppContext) -> (Entity<InputArea>, &mut VisualTestContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::shared::file_icons::init(cx);
            let gpui = crate::Gpui::new(crate::test_support::MockStores::default().stores());
            gpui.set_skills(vec![skill("pdf-extraction"), skill("review")]);
            cx.set_global(gpui);
        });
        cx.add_window_view(InputArea::new)
    }

    /// Types `text` at the caret, as keystrokes would (emits `Change`).
    fn type_text(area: &Entity<InputArea>, cx: &mut VisualTestContext, text: &str) {
        area.update_in(cx, |area, window, cx| {
            area.text_input
                .update(cx, |state, cx| state.insert(text, window, cx));
        });
    }

    fn text(area: &Entity<InputArea>, cx: &mut VisualTestContext) -> String {
        area.read_with(cx, |area, cx| area.text_input.read(cx).value().to_string())
    }

    fn menu(area: &Entity<InputArea>, cx: &mut VisualTestContext) -> Option<(Vec<String>, usize)> {
        area.read_with(cx, |area, _| {
            area.slash_menu.as_ref().map(|menu| {
                let labels = menu.items.iter().map(|item| item.label.clone()).collect();
                (labels, menu.selected)
            })
        })
    }

    fn enter(area: &Entity<InputArea>, cx: &mut VisualTestContext) {
        let action = Enter {
            secondary: false,
            shift: false,
        };
        area.update_in(cx, |area, window, cx| area.on_enter(&action, window, cx));
    }

    #[gpui_kit::test]
    fn slash_menu_follows_the_typed_query(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        assert_eq!(menu(&area, cx), None);

        type_text(&area, cx, "/");
        assert_eq!(
            menu(&area, cx),
            Some((
                vec![
                    "goal".into(),
                    "new".into(),
                    "handoff".into(),
                    "compact".into(),
                    "pdf-extraction".into(),
                    "review".into()
                ],
                0
            ))
        );

        type_text(&area, cx, "re");
        assert_eq!(menu(&area, cx), Some((vec!["review".into()], 0)));

        type_text(&area, cx, " now");
        assert_eq!(
            menu(&area, cx),
            None,
            "a slash line with a space is a message"
        );
    }

    #[gpui_kit::test]
    fn arrows_move_the_highlight_and_enter_accepts_it(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        type_text(&area, cx, "/");
        area.update_in(cx, |area, window, cx| {
            for _ in 0..6 {
                area.on_slash_menu_down(&MoveDown, window, cx);
            }
        });
        assert_eq!(
            menu(&area, cx).map(|m| m.1),
            Some(5),
            "clamped at the last entry"
        );
        area.update_in(cx, |area, window, cx| {
            area.on_slash_menu_up(&MoveUp, window, cx)
        });
        assert_eq!(menu(&area, cx).map(|m| m.1), Some(4));

        enter(&area, cx);
        // The accepted skill waits for the request to go with it.
        assert_eq!(text(&area, cx), "/pdf-extraction ");
        assert_eq!(menu(&area, cx), None);
        let caret = area.read_with(cx, |area, cx| area.text_input.read(cx).cursor());
        assert_eq!(caret, "/pdf-extraction ".len(), "caret after the insertion");
    }

    /// Records the content of every submitted message.
    fn submissions(
        area: &Entity<InputArea>,
        cx: &mut VisualTestContext,
    ) -> std::rc::Rc<std::cell::RefCell<Vec<String>>> {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = log.clone();
        cx.update(|_, cx| {
            cx.subscribe(area, move |_, event: &InputAreaEvent, _| {
                if let InputAreaEvent::MessageSubmitted { content, .. } = event {
                    sink.borrow_mut().push(content.clone());
                }
            })
            .detach();
        });
        log
    }

    #[gpui_kit::test]
    fn dropped_files_are_attached_or_mentioned(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        type_text(&area, cx, "Look at");
        let attachment = DraftAttachment::File {
            content: "fn main() {}\n".into(),
            filename: "src/main.rs".into(),
            mime_type: "text/plain".into(),
        };
        area.update_in(cx, |area, window, cx| {
            area.apply_dropped_files(
                vec![
                    DroppedFile::Attachment(attachment.clone()),
                    DroppedFile::Reference("docs/spec.pdf".into()),
                    DroppedFile::Reference("/tmp/a b.zip".into()),
                ],
                window,
                cx,
            )
        });
        assert_eq!(text(&area, cx), "Look at `docs/spec.pdf` `/tmp/a b.zip` ");
        area.read_with(cx, |area, _| {
            assert_eq!(area.attachments, vec![attachment]);
            assert_eq!(area.attachment_views.len(), 1);
        });
    }

    #[gpui_kit::test]
    fn comments_alone_can_be_sent(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        let submitted = submissions(&area, cx);
        let sendable = |area: &Entity<InputArea>, cx: &mut VisualTestContext| {
            area.read_with(cx, |area, cx| area.has_sendable_content(cx))
        };
        assert!(!sendable(&area, cx));

        area.update_in(cx, |area, _, cx| {
            area.upsert_comment(
                code_assistant_core::line_comments::LineComment {
                    id: 0,
                    file: "src/main.rs".into(),
                    start_line: 1,
                    end_line: 1,
                    old_side: false,
                    in_diff: false,
                    on_message: false,
                    on_file: false,
                    excerpt: "fn main() {}".into(),
                    text: "rename this".into(),
                },
                cx,
            )
        });
        assert!(sendable(&area, cx), "a comment is enough to send");

        enter(&area, cx);
        assert_eq!(*submitted.borrow(), [""]);
        assert!(!sendable(&area, cx), "the composer is cleared");
    }

    #[gpui_kit::test]
    fn enter_keeps_the_text_while_another_instance_runs_the_session(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        let submitted = submissions(&area, cx);
        area.update_in(cx, |area, _, _| area.set_agent_state(false, false, true));
        type_text(&area, cx, "keep me");
        assert!(!area.read_with(cx, |area, cx| area.can_send(cx)));

        enter(&area, cx);
        assert!(submitted.borrow().is_empty(), "nothing is submitted");
        assert_eq!(text(&area, cx), "keep me");

        area.update_in(cx, |area, _, _| area.set_agent_state(false, false, false));
        assert!(area.read_with(cx, |area, cx| area.can_send(cx)));
        enter(&area, cx);
        assert_eq!(*submitted.borrow(), ["keep me"]);
    }

    #[gpui_kit::test]
    fn skill_with_a_request_is_submitted_as_typed(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        let submitted = submissions(&area, cx);
        type_text(&area, cx, "/review focus on auth");
        enter(&area, cx);
        assert_eq!(*submitted.borrow(), ["/review focus on auth"]);
        assert_eq!(text(&area, cx), "");
    }

    #[gpui_kit::test]
    fn complete_skill_name_is_submitted_not_completed(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        let submitted = submissions(&area, cx);
        type_text(&area, cx, "/review");
        assert!(menu(&area, cx).is_some());
        enter(&area, cx);
        assert_eq!(*submitted.borrow(), ["/review"]);
    }

    fn tab(area: &Entity<InputArea>, cx: &mut VisualTestContext) {
        area.update_in(cx, |area, window, cx| {
            area.on_slash_menu_tab(&IndentInline, window, cx)
        });
    }

    #[gpui_kit::test]
    fn tab_completes_the_highlighted_command(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        let submitted = submissions(&area, cx);
        type_text(&area, cx, "/hand");
        let (labels, selected) = menu(&area, cx).expect("menu open");
        assert_eq!(labels[selected], "handoff");
        tab(&area, cx);
        assert_eq!(text(&area, cx), "/handoff ");
        assert_eq!(menu(&area, cx), None);

        // A complete skill name is completed too, not submitted.
        area.update_in(cx, |area, window, cx| {
            area.text_input
                .update(cx, |state, cx| state.set_value("", window, cx))
        });
        type_text(&area, cx, "/review");
        tab(&area, cx);
        assert_eq!(text(&area, cx), "/review ");
        assert!(submitted.borrow().is_empty());
    }

    #[gpui_kit::test]
    fn goal_expands_to_its_template(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        type_text(&area, cx, "/go");
        assert_eq!(menu(&area, cx), Some((vec!["goal".into()], 0)));
        enter(&area, cx);
        assert_eq!(text(&area, cx), "/goal ");
        assert_eq!(menu(&area, cx), None);
    }

    #[gpui_kit::test]
    fn escape_hides_the_menu_until_the_text_changes(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        type_text(&area, cx, "/");
        area.update_in(cx, |area, window, cx| {
            area.on_slash_menu_escape(&Escape, window, cx)
        });
        assert_eq!(menu(&area, cx), None);
        type_text(&area, cx, "pd");
        assert_eq!(menu(&area, cx), Some((vec!["pdf-extraction".into()], 0)));

        // With the menu dismissed, Enter submits the `/...` as a message.
        area.update_in(cx, |area, window, cx| {
            area.on_slash_menu_escape(&Escape, window, cx)
        });
        enter(&area, cx);
        assert_eq!(text(&area, cx), "", "submitted and cleared");
        assert_eq!(menu(&area, cx), None);
    }

    #[gpui_kit::test]
    fn clearing_the_input_closes_the_menu(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        type_text(&area, cx, "/");
        assert!(menu(&area, cx).is_some());
        area.update_in(cx, |area, window, cx| area.clear(window, cx));
        assert_eq!(menu(&area, cx), None);
    }

    fn resize(area: &Entity<InputArea>, cx: &mut VisualTestContext, width: f32) -> bool {
        cx.simulate_resize(gpui_kit::size(px(width), px(400.)));
        cx.run_until_parked();
        // A changed fit takes effect on the frame after it was measured.
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        area.read_with(cx, |area, _| area.selectors_collapsed)
    }

    #[gpui_kit::test]
    fn secondary_selectors_collapse_when_the_row_is_narrow(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        assert!(!resize(&area, cx, 1400.), "wide row keeps them inline");
        assert!(resize(&area, cx, 500.), "narrow row collapses them");
        assert!(!resize(&area, cx, 1400.), "widening brings them back");
    }

    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    fn click_outside(cx: &mut VisualTestContext) {
        cx.simulate_click(gpui_kit::point(px(5.), px(5.)), Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn tools_popover_closes_on_a_click_outside(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        resize(&area, cx, 1400.);
        area.update(cx, |area, cx| {
            area.set_builtin_tools(
                vec![BuiltinToolToggle {
                    id: "web".into(),
                    label: "Web".into(),
                    enabled: true,
                }],
                cx,
            )
        });
        cx.run_until_parked();
        let open = |cx: &mut VisualTestContext| cx.debug_bounds("mcp-selector-panel").is_some();

        click("mcp-selector-trigger", cx);
        assert!(open(cx));
        click("mcp-selector-panel", cx);
        assert!(open(cx), "a click inside keeps it open");
        click_outside(cx);
        assert!(!open(cx), "a click outside closes it");

        click("mcp-selector-trigger", cx);
        click("mcp-selector-trigger", cx);
        assert!(!open(cx), "the trigger toggles it closed");
    }

    #[gpui_kit::test]
    fn comments_popover_closes_on_a_click_outside(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        area.update_in(cx, |area, _, cx| {
            area.upsert_comment(
                code_assistant_core::line_comments::LineComment {
                    id: 0,
                    file: "src/main.rs".into(),
                    start_line: 1,
                    end_line: 1,
                    old_side: false,
                    in_diff: false,
                    on_message: false,
                    on_file: false,
                    excerpt: "fn main() {}".into(),
                    text: "rename this".into(),
                },
                cx,
            )
        });
        resize(&area, cx, 1400.);
        let open = |cx: &mut VisualTestContext| cx.debug_bounds("comments-popover").is_some();

        click("comments-chip", cx);
        assert!(open(cx));
        click_outside(cx);
        assert!(!open(cx), "a click outside closes it");

        click("comments-chip", cx);
        click("comments-chip", cx);
        assert!(!open(cx), "the chip toggles it closed");
    }

    #[gpui_kit::test]
    fn selectors_menu_closes_on_a_click_outside(cx: &mut TestAppContext) {
        let (area, cx) = input_area(cx);
        assert!(resize(&area, cx, 500.));
        let open = |cx: &mut VisualTestContext| cx.debug_bounds("selectors-menu").is_some();

        click("selectors-menu-btn", cx);
        assert!(open(cx));
        // On the panel's padding, between the selectors.
        let panel = cx.debug_bounds("selectors-menu").unwrap();
        cx.simulate_click(
            panel.origin + gpui_kit::point(px(3.), px(3.)),
            Modifiers::none(),
        );
        cx.run_until_parked();
        assert!(open(cx), "a click inside keeps it open");
        click_outside(cx);
        assert!(!open(cx), "a click outside closes it");

        // A selector's dropdown opened from the menu closes first.
        click("selectors-menu-btn", cx);
        click("selectors-menu", cx);
        click_outside(cx);
        assert!(open(cx), "the first click closes the dropdown");
        click_outside(cx);
        assert!(!open(cx), "the next one the menu");

        click("selectors-menu-btn", cx);
        click("selectors-menu-btn", cx);
        assert!(!open(cx), "the trigger toggles it closed");
    }
}
