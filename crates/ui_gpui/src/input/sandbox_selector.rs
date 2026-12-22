use gpui_kit::component::{
    ActiveTheme, Icon, Sizable, Size,
    select::{Select, SelectEvent, SelectItem, SelectState},
    tooltip::Tooltip,
};
use gpui_kit::{Context, Entity, EventEmitter, Focusable, Render, Window, div, prelude::*, px};
use sandbox::SandboxPolicy;

#[derive(Clone, Debug)]
pub enum SandboxSelectorEvent {
    PolicyChanged { policy: SandboxPolicy },
}

#[derive(Clone, Debug)]
struct SandboxOption {
    label: &'static str,
    policy: SandboxPolicy,
}

impl SandboxOption {
    fn new(label: &'static str, policy: SandboxPolicy) -> Self {
        Self { label, policy }
    }
}

impl SelectItem for SandboxOption {
    type Value = SandboxPolicy;

    fn title(&self) -> gpui_kit::SharedString {
        self.label.into()
    }

    fn display_title(&self) -> Option<gpui_kit::AnyElement> {
        None
    }

    fn value(&self) -> &Self::Value {
        &self.policy
    }
}

pub struct SandboxSelector {
    dropdown_state: Entity<SelectState<Vec<SandboxOption>>>,
    _subscription: gpui_kit::Subscription,
}

impl EventEmitter<SandboxSelectorEvent> for SandboxSelector {}

impl SandboxSelector {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let options = Self::options();
        let default_policy = SandboxPolicy::DangerFullAccess;
        let dropdown_state =
            cx.new(|cx| SelectState::new(Vec::<SandboxOption>::new(), None, window, cx));

        dropdown_state.update(cx, |state, cx| {
            state.set_items(options, window, cx);
            state.set_selected_value(&default_policy, window, cx);
        });

        let subscription = cx.subscribe_in(&dropdown_state, window, Self::on_dropdown_event);

        Self {
            dropdown_state,
            _subscription: subscription,
        }
    }

    fn options() -> Vec<SandboxOption> {
        vec![
            SandboxOption::new("Full Access", SandboxPolicy::DangerFullAccess),
            SandboxOption::new("Read Only", SandboxPolicy::ReadOnly),
            SandboxOption::new(
                "Workspace Write",
                SandboxPolicy::WorkspaceWrite {
                    writable_roots: Vec::new(),
                    network_access: false,
                    exclude_tmpdir_env_var: false,
                    exclude_slash_tmp: false,
                },
            ),
        ]
    }

    fn on_dropdown_event(
        &mut self,
        _: &Entity<SelectState<Vec<SandboxOption>>>,
        event: &SelectEvent<Vec<SandboxOption>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let SelectEvent::Confirm(Some(policy)) = event {
            cx.emit(SandboxSelectorEvent::PolicyChanged {
                policy: policy.clone(),
            });
        }
    }

    pub fn set_policy(
        &mut self,
        policy: SandboxPolicy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dropdown_state.update(cx, |state, cx| {
            state.set_selected_value(&policy, window, cx);
        });
    }
}

impl Focusable for SandboxSelector {
    fn focus_handle(&self, cx: &gpui_kit::App) -> gpui_kit::FocusHandle {
        self.dropdown_state.focus_handle(cx)
    }
}

/// What the selector governs: the commands the agent runs, not MCP servers.
const SANDBOX_TOOLTIP: &str = "Sandbox for the commands the agent runs; MCP servers are not \
     sandboxed. Full Access: no sandbox, and nothing asks to leave the project.";

impl Render for SandboxSelector {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("sandbox-selector")
            .w_full()
            .text_color(cx.theme().muted_foreground)
            .tooltip(|window, cx| Tooltip::new(SANDBOX_TOOLTIP).build(window, cx))
            .child(
                Select::new(&self.dropdown_state)
                    .placeholder("Sandbox Mode")
                    .with_size(Size::XSmall)
                    .appearance(false)
                    .icon(
                        Icon::default()
                            .path("icons/chevron_up_down.svg")
                            .with_size(Size::XSmall)
                            .text_color(cx.theme().muted_foreground),
                    )
                    .w_full()
                    .min_w(px(130.)),
            )
    }
}
