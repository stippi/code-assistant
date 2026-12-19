//! Vertex provider form: base_url + api_key + bearer_auth toggle.
//!
//! Identical to the default form but adds a `bearer_auth` checkbox. When
//! enabled, the backend sends the key as an `Authorization: Bearer <token>`
//! header instead of the default `?key=<api_key>` query parameter. This is
//! required for endpoints or proxies that expect the key in an Authorization
//! header.

use super::ProviderForm;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, checkbox::Checkbox};
use gpui_kit::{App, Context, Entity, SharedString, Window, div, prelude::*, px};
use serde_json::Value;

pub struct VertexProviderForm {
    pub base_url_input: Entity<InputState>,
    pub api_key_input: Entity<InputState>,
    /// Whether to send the key as an `Authorization: Bearer` header.
    pub bearer_auth: bool,
    /// Whether we're in edit mode (affects placeholder text for API key)
    pub is_editing: bool,
}

impl VertexProviderForm {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let base_url_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("https://api.example.com/v1"));
        let api_key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("sk-...")
                .masked(true)
        });

        Self {
            base_url_input,
            api_key_input,
            bearer_auth: false,
            is_editing: false,
        }
    }

    /// Render a form row with label on left, widget on right.
    fn form_row(
        &self,
        label: &str,
        widget: gpui_kit::AnyElement,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .w(px(80.))
                    .flex_none()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(label.to_string())),
            )
            .child(div().flex_1().min_w_0().child(widget))
    }
}

impl ProviderForm for VertexProviderForm {
    fn to_config_json(&self, cx: &App) -> serde_json::Map<String, Value> {
        let mut config = serde_json::Map::new();

        let base_url = self.base_url_input.read(cx).value().to_string();
        let api_key = self.api_key_input.read(cx).value().to_string();

        if !base_url.is_empty() {
            config.insert("base_url".to_string(), Value::String(base_url));
        }
        if !api_key.is_empty() {
            config.insert("api_key".to_string(), Value::String(api_key));
        }
        // Only persist when enabled to keep configs clean and backward-compatible.
        if self.bearer_auth {
            config.insert("bearer_auth".to_string(), Value::Bool(true));
        }

        config
    }

    fn load_config(
        &mut self,
        config: &serde_json::Map<String, Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_editing = true;

        if let Some(base_url) = config.get("base_url").and_then(|v| v.as_str()) {
            self.base_url_input.update(cx, |state, cx| {
                state.set_value(SharedString::from(base_url.to_string()), window, cx);
            });
        }
        self.bearer_auth = config
            .get("bearer_auth")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Don't populate API key for security
        self.api_key_input.update(cx, |state, cx| {
            state.set_value(SharedString::from(""), window, cx);
        });
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_editing = false;
        self.bearer_auth = false;
        self.base_url_input.update(cx, |state, cx| {
            state.set_value(SharedString::from(""), window, cx);
        });
        self.api_key_input.update(cx, |state, cx| {
            state.set_value(SharedString::from(""), window, cx);
        });
    }
}

impl Render for VertexProviderForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let api_key_label = if self.is_editing {
            "API Key *"
        } else {
            "API Key"
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.form_row(
                "Base URL",
                Input::new(&self.base_url_input).into_any_element(),
                cx,
            ))
            .child(
                self.form_row(
                    api_key_label,
                    Input::new(&self.api_key_input)
                        .mask_toggle()
                        .into_any_element(),
                    cx,
                ),
            )
            .child(
                self.form_row(
                    "Auth",
                    Checkbox::new("vertex-bearer-auth")
                        .label("Send key as Authorization: Bearer header")
                        .checked(self.bearer_auth)
                        .on_click(cx.listener(|this, checked: &bool, _window, cx| {
                            this.bearer_auth = *checked;
                            cx.notify();
                        }))
                        .into_any_element(),
                    cx,
                ),
            )
            .when(self.is_editing, |el| {
                el.child(
                    div()
                        .pl(px(83.))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("* Leave empty to keep current key"),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn the_api_key_is_masked(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (form, cx) = cx.add_window_view(VertexProviderForm::new);
        form.update_in(cx, |form, window, cx| {
            form.api_key_input.update(cx, |state, cx| {
                state.set_value(SharedString::from("sk-secret"), window, cx)
            });
        });
        form.read_with(cx, |form, cx| {
            let state = form.api_key_input.read(cx);
            assert!(state.presentation().is_masked());
            assert_eq!(state.value(), "sk-secret");
            assert!(!form.base_url_input.read(cx).presentation().is_masked());
        });
    }
}
