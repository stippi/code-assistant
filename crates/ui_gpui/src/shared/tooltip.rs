//! Tooltips for long text, such as error messages.

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{AnyView, App, Div, SharedString, Window, div, prelude::*, px};

/// How wide a wrapping tooltip gets before it breaks its lines.
const MAX_WIDTH: f32 = 420.;

/// A tooltip that wraps `text` at a readable width. [`Tooltip::new`] keeps
/// text on one line, so a long error message runs off the screen.
pub fn wrapping_tooltip(
    text: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) -> AnyView {
    let text = text.into();
    Tooltip::element(move |_window, _cx| wrapped(text.clone())).build(window, cx)
}

/// The tooltip's content: `text`, broken into lines at [`MAX_WIDTH`].
fn wrapped(text: SharedString) -> Div {
    div()
        .debug_selector(|| "wrapping-tooltip".into())
        .max_w(px(MAX_WIDTH))
        .child(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Context, TestAppContext, VisualTestContext};

    struct Long;

    impl Render for Long {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().child(wrapped(
                "Voice mode failed: the realtime session was closed by the server \
                 with an error that is far too long to read on a single line, \
                 because it names the model, the endpoint and what went wrong"
                    .into(),
            ))
        }
    }

    #[gpui_kit::test]
    fn long_text_wraps_at_the_maximum_width(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Long);
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();

        let bounds = cx.debug_bounds("wrapping-tooltip").unwrap();
        assert!(bounds.size.width <= px(MAX_WIDTH), "{bounds:?}");
        let line_height = cx.update(|window, _| window.line_height());
        assert!(bounds.size.height > line_height * 1.5, "{bounds:?}");
    }
}
