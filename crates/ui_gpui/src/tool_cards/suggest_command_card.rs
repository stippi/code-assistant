//! Card for `suggest_command`: a command the agent wants the user to run in
//! their own terminal.
//!
//! The card shows the command (and why) with a *Run in terminal* button: it
//! opens the terminal in the right panel with the command in the prompt
//! ([`crate::shared::run_in_terminal`]); the user presses Enter. Once the
//! command finished, the card says how it went (the agent gets the output
//! as a `[terminal]` message).

use super::{CardRenderContext, ToolBlockRenderer, ToolBlockStyle};
use crate::blocks::{BlockView, ToolUseBlock};
use crate::shared::run_in_terminal::{RunInTerminalRequest, request};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Disableable, Icon, Sizable, Size};
use gpui_kit::{
    AnyElement, ClipboardItem, Context, FontWeight, SharedString, Window, div, prelude::*, px, rems,
};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Exit codes of suggested commands that finished in this run of the app,
/// by tool id (`UiEvent::SuggestedCommandFinished`).
fn results() -> &'static Mutex<HashMap<String, Option<i32>>> {
    static RESULTS: OnceLock<Mutex<HashMap<String, Option<i32>>>> = OnceLock::new();
    RESULTS.get_or_init(Default::default)
}

/// Remember that the command of tool call `tool_id` finished.
pub fn record_result(tool_id: &str, exit_code: Option<i32>) {
    results()
        .lock()
        .unwrap()
        .insert(tool_id.to_string(), exit_code);
}

fn result(tool_id: &str) -> Option<Option<i32>> {
    results().lock().unwrap().get(tool_id).copied()
}

pub struct SuggestCommandRenderer;

impl ToolBlockRenderer for SuggestCommandRenderer {
    fn supported_tools(&self) -> Vec<String> {
        vec!["suggest_command".to_string()]
    }

    fn style(&self) -> ToolBlockStyle {
        ToolBlockStyle::Card
    }

    fn describe(&self, tool: &ToolUseBlock) -> String {
        match param(tool, "command") {
            Some(command) => format!("Suggest `{}`", command.lines().next().unwrap_or_default()),
            None => "Suggest a command".to_string(),
        }
    }

    fn render(
        &self,
        tool: &ToolUseBlock,
        is_generating: bool,
        theme: &gpui_kit::component::theme::Theme,
        _card_ctx: Option<&CardRenderContext>,
        _window: &mut Window,
        _cx: &mut Context<BlockView>,
    ) -> Option<AnyElement> {
        let command = param(tool, "command").unwrap_or_default();
        let explanation = param(tool, "explanation");
        let ready = !is_generating && !command.trim().is_empty();

        let status = result(&tool.id).map(|exit_code| match exit_code {
            Some(0) => ("Ran · exit 0".to_string(), theme.success),
            Some(code) => (format!("Ran · exit {code}"), theme.danger),
            None => ("Ran".to_string(), theme.muted_foreground),
        });

        let header =
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .pt_2()
                .child(
                    Icon::default()
                        .path(SharedString::from("icons/terminal.svg"))
                        .with_size(Size::Small)
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child("Command for you to run"),
                )
                .children(status.map(|(label, color)| {
                    div().flex_none().text_xs().text_color(color).child(label)
                }));

        let command_block = div()
            .mx_3()
            .px_3()
            .py_2()
            .rounded(px(4.))
            .bg(theme.secondary)
            .font_family("Menlo")
            .text_size(rems(0.8125))
            .line_height(rems(0.8125 * 1.4))
            .text_color(theme.foreground)
            .overflow_hidden()
            .child(if command.is_empty() {
                "…".to_string()
            } else {
                command.clone()
            });

        let run_request = RunInTerminalRequest {
            tool_id: tool.id.clone(),
            command: command.clone(),
        };
        let footer = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .pb_2()
            .child(
                Button::new(SharedString::from(format!("suggest-run-{}", tool.id)))
                    .label("Run in terminal")
                    .small()
                    .primary()
                    .disabled(!ready)
                    .on_click(move |_, _, cx| request(run_request.clone(), cx)),
            )
            .child(
                Button::new(SharedString::from(format!("suggest-copy-{}", tool.id)))
                    .label("Copy")
                    .small()
                    .ghost()
                    .disabled(!ready)
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(command.clone()))
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("You press Enter; the agent sees the result."),
            );

        Some(
            div()
                .w_full()
                .my_1()
                .flex()
                .flex_col()
                .gap_2()
                .rounded(px(6.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .overflow_hidden()
                .child(header)
                .children(explanation.map(|text| {
                    div()
                        .px_3()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(text)
                }))
                .child(command_block)
                .child(footer)
                .into_any_element(),
        )
    }
}

fn param(tool: &ToolUseBlock, name: &str) -> Option<String> {
    tool.parameters
        .iter()
        .find(|p| p.name == name)
        .map(|p| p.value.clone())
        .filter(|v| !v.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_cards::tests::make_tool;

    #[test]
    fn describes_the_command() {
        let tool = make_tool("suggest_command", &[("command", "sudo make install\nls")]);
        assert_eq!(
            SuggestCommandRenderer.describe(&tool),
            "Suggest `sudo make install`"
        );
        let bare = make_tool("suggest_command", &[]);
        assert_eq!(SuggestCommandRenderer.describe(&bare), "Suggest a command");
    }

    #[test]
    fn remembers_results_by_tool_id() {
        record_result("suggest-test-1", Some(2));
        assert_eq!(result("suggest-test-1"), Some(Some(2)));
        assert_eq!(result("suggest-test-unknown"), None);
    }
}
