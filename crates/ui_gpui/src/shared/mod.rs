pub mod assets;
pub mod collapse_animation;
pub mod context_breakdown;
pub mod context_indicator;
pub mod copied_tables;
pub mod dismiss;
pub mod dragged_file;
pub mod file_icons;
pub mod frame_profile;
pub mod image;
pub mod open_file;
pub mod plan_banner;
pub mod review_cache;
pub mod review_draft_store;
pub mod reviewed_files_store;
pub mod segmented_switch;
pub mod settings;
pub mod spinner;
pub mod text;
pub mod theme;
pub mod tooltip;
pub mod ui_state;

/// Lists that measure all rows invalidate the whole cache whenever their
/// width changes. Keep the list at least as wide as the window, changing
/// only at coarse intervals. Its clipped rows use the actual pane width.
pub(crate) fn list_width(window: &gpui_kit::Window) -> gpui_kit::Pixels {
    let step = gpui_kit::px(256.);
    step * (window.viewport_size().width / step).ceil()
}
