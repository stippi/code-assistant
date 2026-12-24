//! Settings screen — full-screen view for configuring providers, models, and general preferences.

mod costs_section;
mod general_section;
mod mcp_section;
mod models_section;
pub(crate) mod provider_forms;
pub(crate) mod provider_suggestions;
mod providers_section;
mod skills_section;
mod tools_section;
mod voice_section;

use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, Icon, Sizable, Size};
use gpui_kit::{
    App, ClickEvent, Context, Entity, FocusHandle, Focusable, SharedString, div, prelude::*, px,
};
use tracing::debug;

/// Which section is currently displayed in the settings screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsSection {
    General,
    Providers,
    Models,
    Skills,
    Tools,
    McpServers,
    Voice,
    Costs,
}

/// Events emitted by the settings screen.
#[derive(Clone, Debug)]
pub enum SettingsScreenEvent {
    /// User wants to go back to the main chat screen.
    Close,
}

impl gpui_kit::EventEmitter<SettingsScreenEvent> for SettingsScreen {}

pub struct SettingsScreen {
    focus_handle: FocusHandle,
    active_section: SettingsSection,

    providers_section: Entity<providers_section::ProvidersSection>,
    models_section: Entity<models_section::ModelsSection>,
    general_section: Entity<general_section::GeneralSection>,
    skills_section: Entity<skills_section::SkillsSection>,
    tools_section: Entity<tools_section::ToolsSection>,
    mcp_section: Entity<mcp_section::McpSection>,
    voice_section: Entity<voice_section::VoiceSection>,
    costs_section: Entity<costs_section::CostsSection>,
    _costs_subscription: gpui_kit::Subscription,
}

impl SettingsScreen {
    pub fn new(window: &mut gpui_kit::Window, cx: &mut Context<Self>) -> Self {
        let providers_section = cx.new(|cx| providers_section::ProvidersSection::new(window, cx));
        let models_section = cx.new(|cx| models_section::ModelsSection::new(window, cx));

        let general_section = cx.new(|cx| general_section::GeneralSection::new(window, cx));
        let skills_section = cx.new(|cx| skills_section::SkillsSection::new(window, cx));
        let tools_section = cx.new(|cx| tools_section::ToolsSection::new(window, cx));
        let mcp_section = cx.new(|cx| mcp_section::McpSection::new(window, cx));
        let voice_section = cx.new(|cx| voice_section::VoiceSection::new(window, cx));
        let costs_section = cx.new(|cx| costs_section::CostsSection::new(window, cx));
        let costs_subscription = cx.subscribe(&costs_section, |_, _, event, cx| match event {
            costs_section::CostsSectionEvent::OpenSession(session_id) => {
                if let Some(gpui) = cx.try_global::<crate::Gpui>() {
                    gpui.cmd_load_session(session_id.clone(), None);
                }
                cx.emit(SettingsScreenEvent::Close);
            }
        });

        Self {
            focus_handle: cx.focus_handle(),
            active_section: SettingsSection::Providers,
            providers_section,
            models_section,
            general_section,
            skills_section,
            tools_section,
            mcp_section,
            voice_section,
            costs_section,
            _costs_subscription: costs_subscription,
        }
    }

    fn on_back_clicked(
        &mut self,
        _: &ClickEvent,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        cx.emit(SettingsScreenEvent::Close);
    }

    fn on_section_clicked(
        &mut self,
        section: SettingsSection,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        self.active_section = section;
        debug!("Settings: switched to {:?}", section);

        // Reload section data from disk when switching to it
        match section {
            SettingsSection::Providers => {
                self.providers_section.update(cx, |s, _cx| s.reload());
            }
            SettingsSection::Models => {
                self.models_section.update(cx, |s, cx| s.reload(window, cx));
            }
            SettingsSection::Skills => {
                self.skills_section.update(cx, |s, _cx| s.reload());
            }
            SettingsSection::Tools => {
                self.tools_section.update(cx, |s, _cx| s.reload());
            }
            SettingsSection::McpServers => {
                self.mcp_section.update(cx, |s, _cx| s.reload());
            }
            SettingsSection::Voice => {
                self.voice_section.update(cx, |s, _cx| s.reload());
            }
            SettingsSection::General => {
                self.general_section
                    .update(cx, |s, cx| s.reload(window, cx));
            }
            SettingsSection::Costs => {
                self.costs_section.update(cx, |s, cx| s.reload(cx));
            }
        }

        cx.notify();
    }

    fn render_nav_item(
        &self,
        section: SettingsSection,
        label: &str,
        icon_path: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active = self.active_section == section;
        div()
            .id(SharedString::from(format!("nav-{:?}", section)))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .cursor_pointer()
            .when(is_active, |s| s.bg(cx.theme().muted))
            .hover(|s| s.bg(cx.theme().muted))
            .child(
                Icon::default()
                    .path(SharedString::from(icon_path.to_string()))
                    .with_size(Size::Small)
                    .text_color(if is_active {
                        cx.theme().foreground
                    } else {
                        cx.theme().muted_foreground
                    }),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(if is_active {
                        cx.theme().foreground
                    } else {
                        cx.theme().muted_foreground
                    })
                    .child(SharedString::from(label.to_string())),
            )
            .on_click(cx.listener(move |this, _event, window, cx| {
                this.on_section_clicked(section, window, cx);
            }))
    }
}

impl Focusable for SettingsScreen {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SettingsScreen {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .track_focus(&self.focus_handle(cx))
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            // Titlebar
            .child(
                div()
                    .id("settings-titlebar")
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
                    // Left padding for macOS traffic lights
                    .pl(px(86.))
                    .pr(px(16.))
                    // Left side - title
                    .child(
                        div().flex().items_center().gap_2().child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(cx.theme().foreground)
                                .child("Settings"),
                        ),
                    )
                    // Right side - Done button
                    .child(
                        div()
                            .id("settings-done-btn")
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(cx.theme().primary)
                            .hover(|s| s.bg(cx.theme().primary.opacity(0.8)))
                            .child(
                                Icon::default()
                                    .path(SharedString::from("icons/check.svg"))
                                    .with_size(Size::Small)
                                    .text_color(cx.theme().primary_foreground),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().primary_foreground)
                                    .child("Done"),
                            )
                            .on_click(cx.listener(Self::on_back_clicked)),
                    ),
            )
            // Main content: sidebar + content area
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    // Left navigation sidebar
                    .child(
                        div()
                            .flex_none()
                            .w(px(220.))
                            .h_full()
                            .border_r_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().background)
                            .flex()
                            .flex_col()
                            .child(
                                // Nav items
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .p_3()
                                    .child(self.render_nav_item(
                                        SettingsSection::General,
                                        "General",
                                        "icons/settings_alt.svg",
                                        cx,
                                    ))
                                    .child(self.render_nav_item(
                                        SettingsSection::Providers,
                                        "Providers",
                                        "icons/ai_anthropic.svg",
                                        cx,
                                    ))
                                    .child(self.render_nav_item(
                                        SettingsSection::Models,
                                        "Models",
                                        "icons/brain.svg",
                                        cx,
                                    ))
                                    .child(self.render_nav_item(
                                        SettingsSection::Skills,
                                        "Skills",
                                        "icons/library.svg",
                                        cx,
                                    ))
                                    .child(self.render_nav_item(
                                        SettingsSection::Tools,
                                        "Tools",
                                        "icons/code.svg",
                                        cx,
                                    ))
                                    .child(self.render_nav_item(
                                        SettingsSection::McpServers,
                                        "MCP Servers",
                                        "icons/braces.svg",
                                        cx,
                                    ))
                                    .child(self.render_nav_item(
                                        SettingsSection::Voice,
                                        "Voice",
                                        "icons/mic.svg",
                                        cx,
                                    ))
                                    .child(self.render_nav_item(
                                        SettingsSection::Costs,
                                        "Costs",
                                        "icons/tag.svg",
                                        cx,
                                    )),
                            ),
                    )
                    // Right content area (scrollable)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_y_scrollbar()
                            .p_6()
                            .child(match self.active_section {
                                SettingsSection::General => {
                                    self.general_section.clone().into_any_element()
                                }
                                SettingsSection::Providers => {
                                    self.providers_section.clone().into_any_element()
                                }

                                SettingsSection::Models => {
                                    self.models_section.clone().into_any_element()
                                }
                                SettingsSection::Skills => {
                                    self.skills_section.clone().into_any_element()
                                }
                                SettingsSection::Tools => {
                                    self.tools_section.clone().into_any_element()
                                }
                                SettingsSection::McpServers => {
                                    self.mcp_section.clone().into_any_element()
                                }
                                SettingsSection::Voice => {
                                    self.voice_section.clone().into_any_element()
                                }
                                SettingsSection::Costs => {
                                    self.costs_section.clone().into_any_element()
                                }
                            }),
                    ),
            )
    }
}
