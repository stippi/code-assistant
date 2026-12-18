use gpui_kit::component::highlighter::{HighlightTheme, HighlightThemeStyle};
use gpui_kit::component::theme::{Theme, ThemeColor, ThemeMode};
use gpui_kit::{App, Hsla, hsla, rgb};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

pub fn custom_dark_theme() -> ThemeColor {
    let mut colors = *ThemeColor::dark();
    colors.popover = rgb(0x1b1c22).into();
    colors.title_bar = rgb(0x18191f).into();
    colors.sidebar = rgb(0x15161b).into();
    colors.muted = rgb(0x262730).into();
    colors.border = rgb(0x363741).into();
    colors.foreground = rgb(0xf0f0f6).into();
    colors.muted_foreground = rgb(0xaaaebb).into();
    colors.primary = rgb(0xada5ff).into();
    colors.primary_foreground = rgb(0x111217).into();
    colors.success = rgb(0x68d6a0).into();
    colors.warning = rgb(0xf7ba67).into();
    colors.danger = rgb(0xff818e).into();
    colors.info_foreground = rgb(0x93b8ce).into();
    finish_palette(colors)
}

pub fn custom_light_theme() -> ThemeColor {
    let mut colors = *ThemeColor::light();
    colors.popover = rgb(0xffffff).into();
    colors.title_bar = rgb(0xfafafe).into();
    colors.sidebar = rgb(0xf4f5fa).into();
    colors.muted = rgb(0xeeeef7).into();
    colors.border = rgb(0xdedfe9).into();
    colors.foreground = rgb(0x212232).into();
    colors.muted_foreground = rgb(0x585c71).into();
    colors.primary = rgb(0x5847c9).into();
    colors.primary_foreground = rgb(0xffffff).into();
    colors.success = rgb(0x117449).into();
    colors.warning = rgb(0x955007).into();
    colors.danger = rgb(0xbf3043).into();
    colors.info_foreground = rgb(0x0060a0).into();
    finish_palette(colors)
}

fn finish_palette(mut colors: ThemeColor) -> ThemeColor {
    colors.background = colors.title_bar;
    colors.secondary = colors.muted;
    colors.accent = colors.muted;
    colors.input = colors.border;
    colors.sidebar_border = colors.border;
    colors.title_bar_border = colors.border;
    colors.secondary_foreground = colors.foreground;
    colors.popover_foreground = colors.foreground;
    colors.accent_foreground = colors.foreground;
    colors.primary_hover = colors.primary.opacity(0.88);
    colors.primary_active = colors.primary;
    colors.button_primary = colors.primary;
    colors.button_primary_hover = colors.primary_hover;
    colors.button_primary_active = colors.primary_active;
    colors.button_primary_foreground = colors.primary_foreground;
    colors.ring = colors.primary;
    colors.link = colors.primary;
    colors.link_hover = colors.primary;
    colors.info = colors.primary;
    colors
}

/// The violet GitHub and other tools use for merged work and branches; the
/// theme has no token for it.
pub fn merged_violet() -> Hsla {
    hsla(0.75, 0.55, 0.65, 1.)
}

/// Our syntax colors per mode: few hues (red keywords, blue functions, green
/// strings, after the GitBook/Shiki theme of the Slate docs), tuned for
/// contrast on the diff rows' red/green backgrounds (see the tests).
static SYNTAX_THEMES: LazyLock<HashMap<ThemeMode, Arc<HighlightTheme>>> = LazyLock::new(|| {
    let styles: HashMap<ThemeMode, HighlightThemeStyle> =
        serde_json::from_str(include_str!("syntax_theme.json"))
            .expect("syntax_theme.json is valid");
    styles
        .into_iter()
        .map(|(mode, style)| {
            // `HighlightTheme` is non-exhaustive: start from gpui-component's
            // theme of the mode and put our name and style in.
            let base = if mode.is_dark() {
                HighlightTheme::default_dark()
            } else {
                HighlightTheme::default_light()
            };
            let mut theme = HighlightTheme::clone(&base);
            theme.name = format!("code-assistant {}", mode.name());
            theme.appearance = mode;
            theme.style = style;
            (mode, Arc::new(theme))
        })
        .collect()
});

/// The highlight theme of a mode. Always the same `Arc` per mode, so style
/// caches keyed on the theme stay valid.
pub fn syntax_theme(mode: ThemeMode) -> Arc<HighlightTheme> {
    SYNTAX_THEMES[&mode].clone()
}

/// Put our colors and syntax theme over whatever gpui-component set up for
/// the current mode.
fn apply_custom_theme(cx: &mut App) {
    let theme = cx.global_mut::<Theme>();
    theme.colors = match theme.mode {
        ThemeMode::Dark => custom_dark_theme(),
        ThemeMode::Light => custom_light_theme(),
    };
    theme.tokens = (&theme.colors).into();
    theme.highlight_theme = syntax_theme(theme.mode);
    Theme::sync_base(cx);
}

/// Initialize the themes in the app, optionally restoring a saved mode.
pub fn init_themes(cx: &mut App, mode: Option<ThemeMode>) {
    // Component startup already installed the registry. Replacing it fires
    // the old registry observer, which resets the palette on the next frame.
    if !cx.has_global::<Theme>() {
        gpui_kit::component::theme::init(cx);
    }

    // If a saved mode was provided, apply it; otherwise use whatever default was set.
    if let Some(mode) = mode {
        Theme::change(mode, None, cx);
    }

    apply_custom_theme(cx);
}

/// Toggle between light and dark theme.
///
/// Returns the new [`ThemeMode`] so callers can persist it.
pub fn toggle_theme(window: Option<&mut gpui_kit::Window>, cx: &mut App) -> ThemeMode {
    // Capture the current font_size *before* Theme::change resets it.
    let current_font_size = cx.global::<Theme>().font_size;

    let new_mode = match cx.global::<Theme>().mode {
        ThemeMode::Dark => ThemeMode::Light,
        ThemeMode::Light => ThemeMode::Dark,
    };
    Theme::change(new_mode, window, cx);

    // Restore font_size that was clobbered by Theme::change → apply_config.
    cx.global_mut::<Theme>().font_size = current_font_size;
    apply_custom_theme(cx);

    new_mode
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::render::{
        added_row_colors, deleted_row_colors, diff_body_bg, word_emphasis_bg,
    };
    use gpui_kit::{Hsla, Rgba, TestAppContext};
    use similar::ChangeTag;

    const CAPTURES: &[&str] = &[
        "attribute",
        "boolean",
        "comment",
        "comment.doc",
        "constant",
        "constructor",
        "function",
        "keyword",
        "number",
        "operator",
        "property",
        "punctuation",
        "string",
        "string.escape",
        "string.special",
        "tag",
        "type",
        "variable",
        "variable.special",
    ];

    fn theme_for(mode: ThemeMode) -> Theme {
        let mut theme = Theme::from(&match mode {
            ThemeMode::Dark => custom_dark_theme(),
            ThemeMode::Light => custom_light_theme(),
        });
        theme.mode = mode;
        theme
    }

    fn over(top: Hsla, bottom: Rgba) -> Rgba {
        let top = Rgba::from(top);
        let mix = |t: f32, b: f32| t * top.a + b * (1.0 - top.a);
        Rgba {
            r: mix(top.r, bottom.r),
            g: mix(top.g, bottom.g),
            b: mix(top.b, bottom.b),
            a: 1.0,
        }
    }

    /// WCAG contrast ratio of two opaque colors.
    fn contrast(a: Rgba, b: Rgba) -> f32 {
        let luminance = |c: Rgba| {
            let channel = |v: f32| {
                if v <= 0.03928 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b)
        };
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn layout_text_and_controls_have_contrast_in_both_modes() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let theme = theme_for(mode);
            for bg in [theme.popover, theme.sidebar, theme.muted, theme.title_bar] {
                for fg in [theme.foreground, theme.muted_foreground, theme.primary] {
                    let ratio = contrast(fg.into(), bg.into());
                    assert!(ratio >= 4.5, "{mode:?} {fg:?} on {bg:?}: {ratio:.2}");
                }
            }
            assert!(contrast(theme.primary_foreground.into(), theme.primary.into()) >= 4.5);
        }
    }

    #[test]
    fn syntax_theme_styles_the_core_captures_in_both_modes() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let syntax = syntax_theme(mode);
            assert_eq!(syntax.appearance, mode);
            assert!(syntax.style.editor_foreground.is_some());
            for capture in ["keyword", "string", "comment", "function", "type"] {
                assert!(
                    syntax.style(capture).and_then(|s| s.color).is_some(),
                    "{mode:?} lacks a color for {capture}"
                );
            }
        }
    }

    #[test]
    fn syntax_colors_stay_readable_on_diff_rows() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let theme = theme_for(mode);
            let syntax = syntax_theme(mode);
            let body = Rgba::from(diff_body_bg(&theme));
            let added = over(added_row_colors(&theme).0.unwrap(), body);
            let deleted = over(deleted_row_colors(&theme).0.unwrap(), body);
            let added_word = over(word_emphasis_bg(ChangeTag::Insert, &theme), added);
            let deleted_word = over(word_emphasis_bg(ChangeTag::Delete, &theme), deleted);

            let colors = CAPTURES
                .iter()
                .filter_map(|name| Some((*name, syntax.style(name)?.color?)))
                .chain([("foreground", syntax.style.editor_foreground.unwrap())]);
            for (name, color) in colors {
                let color = Rgba::from(color);
                for (bg_name, bg, min) in [
                    ("body", body, 4.5),
                    ("added row", added, 4.5),
                    ("deleted row", deleted, 4.5),
                    ("added word", added_word, 3.0),
                    ("deleted word", deleted_word, 3.0),
                ] {
                    let ratio = contrast(color, bg);
                    assert!(
                        ratio >= min,
                        "{mode:?}: {name} on {bg_name} has contrast {ratio:.2}"
                    );
                }
            }
        }
    }

    #[gpui_kit::test]
    fn highlight_theme_follows_the_mode(cx: &mut TestAppContext) {
        cx.update(|cx| {
            init_themes(cx, Some(ThemeMode::Dark));
            assert_eq!(
                cx.global::<Theme>().highlight_theme,
                syntax_theme(ThemeMode::Dark)
            );

            assert_eq!(toggle_theme(None, cx), ThemeMode::Light);
            assert_eq!(
                cx.global::<Theme>().highlight_theme,
                syntax_theme(ThemeMode::Light)
            );
        });
    }
}
