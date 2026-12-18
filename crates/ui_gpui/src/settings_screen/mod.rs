//! Settings screen — full-screen view for configuring providers, models, and general preferences.

mod general_section;
mod mcp_section;
mod models_section;
pub(crate) mod provider_forms;
pub(crate) mod provider_suggestions;
mod providers_section;
mod skills_section;
mod tools_section;
mod voice_section;

use crate::shared::appearance;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, Icon, Sizable, Size};
use gpui_kit::{
    App, ClickEvent, Context, Entity, FocusHandle, Focusable, FontWeight, SharedString, div,
    prelude::*, px, rems,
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
}

impl SettingsSection {
    const GROUPS: &[(&str, &[Self])] = &[
        ("Application", &[Self::General, Self::Voice]),
        ("AI services", &[Self::Providers, Self::Models]),
        ("Agent", &[Self::Skills, Self::Tools, Self::McpServers]),
    ];

    fn nav(self) -> (&'static str, &'static str) {
        match self {
            Self::General => ("General", "icons/settings_alt.svg"),
            Self::Voice => ("Voice", "icons/mic.svg"),
            Self::Providers => ("Providers", "icons/layers.svg"),
            Self::Models => ("Models", "icons/brain.svg"),
            Self::Skills => ("Skills", "icons/library.svg"),
            Self::Tools => ("Tools", "icons/code.svg"),
            Self::McpServers => ("MCP Servers", "icons/braces.svg"),
        }
    }
}

const CONTENT_WIDTH: gpui_kit::Rems = rems(47.);

fn heading(label: &'static str, cx: &App) -> impl IntoElement + use<> {
    div()
        .text_color(cx.theme().foreground)
        .text_2xl()
        .font_weight(FontWeight::SEMIBOLD)
        .pb_1()
        .child(label)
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
        }

        cx.notify();
    }

    fn render_nav_item(
        &self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let active = self.active_section == section;
        let (label, icon) = section.nav();
        let color = if active {
            cx.theme().primary
        } else {
            cx.theme().muted_foreground
        };
        div()
            .id(SharedString::from(format!("nav-{section:?}")))
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .cursor_pointer()
            .text_sm()
            .text_color(color)
            .rounded_lg()
            .when(active, |row| {
                row.font_weight(FontWeight::SEMIBOLD)
                    .bg(color.opacity(0.13))
            })
            .hover(|row| row.bg(cx.theme().primary.opacity(0.08)))
            .child(
                Icon::default()
                    .path(icon)
                    .with_size(Size::Small)
                    .text_color(color),
            )
            .child(label)
            .on_click(cx.listener(move |this, _event, window, cx| {
                this.on_section_clicked(section, window, cx);
            }))
            .into_any_element()
    }

    fn navigation(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut nav = div()
            .id("settings-navigation")
            .flex_none()
            .flex()
            .gap_1()
            .h_full()
            .w(rems(14.))
            .flex_col()
            .p_3()
            .overflow_y_scroll()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border);
        for &(label, sections) in SettingsSection::GROUPS {
            nav = nav.child(
                div()
                    .flex_none()
                    .px_3()
                    .pt_4()
                    .pb_1()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            );
            for &section in sections {
                nav = nav.child(self.render_nav_item(section, cx));
            }
        }
        nav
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
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(appearance::menu())
                            .child(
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
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .bg(cx.theme().popover)
                    .child(self.navigation(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .p_6()
                            .pt_8()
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
                            }),
                    ),
            )
    }
}
