//! Theme and zoom controls shared by the main window and settings.

use super::{settings::ThemeModeSetting, theme};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::theme::Theme;
use gpui_kit::component::{ActiveTheme, Icon, Sizable};
use gpui_kit::{App, IntoElement, px};

const ZOOM_LEVELS: &[u32] = &[
    60, 70, 80, 85, 90, 95, 98, 100, 102, 105, 110, 120, 130, 150, 175, 200,
];

fn set_zoom(percent: u32, cx: &mut App) {
    let scale = percent as f32 / 100.;
    cx.global_mut::<Theme>().font_size = px(16. * scale);
    Theme::sync_base(cx);
    crate::update_ui_settings(cx, |s| s.ui_scale = scale);
    cx.refresh_windows();
}

pub(crate) fn menu() -> impl IntoElement {
    Button::new("appearance")
        .ghost()
        .small()
        .label("View")
        .icon(Icon::default().path("icons/chevron_down.svg"))
        .tooltip("Theme and zoom")
        .dropdown_menu(move |menu, _, cx| {
            let dark = cx.theme().is_dark();
            let percent = (cx.theme().font_size / px(16.) * 100.).round() as u32;
            let mut menu = menu
                .item(
                    PopupMenuItem::new(if dark {
                        "Use light theme"
                    } else {
                        "Use dark theme"
                    })
                    .icon(Icon::default().path(if dark {
                        "icons/theme_light.svg"
                    } else {
                        "icons/theme_dark.svg"
                    }))
                    .on_click(|_, window, cx| {
                        let mode = theme::toggle_theme(Some(window), cx);
                        crate::update_ui_settings(cx, |s| {
                            s.theme_mode = if mode.is_dark() {
                                ThemeModeSetting::Dark
                            } else {
                                ThemeModeSetting::Light
                            }
                        });
                        cx.refresh_windows();
                    }),
                )
                .separator()
                .label(format!("Zoom  {percent}%"));
            for (label, level) in [
                (
                    "Zoom in",
                    ZOOM_LEVELS.iter().copied().find(|&n| n > percent),
                ),
                (
                    "Zoom out",
                    ZOOM_LEVELS.iter().copied().rev().find(|&n| n < percent),
                ),
                ("Actual size", Some(100)),
            ] {
                if let Some(level) = level {
                    menu = menu.item(
                        PopupMenuItem::new(label).on_click(move |_, _, cx| set_zoom(level, cx)),
                    );
                }
            }
            menu
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{TestAppContext, component::theme::ThemeMode};

    #[gpui_kit::test]
    fn changing_theme_preserves_zoom(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            theme::init_themes(cx, Some(ThemeMode::Dark));
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(cx.theme().primary, theme::custom_dark_theme().primary);
            set_zoom(120, cx);
            theme::toggle_theme(None, cx);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(cx.theme().font_size, px(16. * 1.2));
            assert_eq!(cx.theme().primary, theme::custom_light_theme().primary);
        });
    }
}
