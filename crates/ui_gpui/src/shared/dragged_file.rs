//! A file or folder dragged out of the Files tree. The tree moves it when it
//! is dropped on another folder; the chat attaches or mentions it.

use gpui_kit::component::ActiveTheme;
use gpui_kit::{Context, IntoElement, ParentElement, Render, SharedString, Styled, Window, div};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct DraggedProjectFile {
    /// The project root the path is relative to.
    pub root: PathBuf,
    /// `/`-separated path relative to `root`.
    pub path: String,
}

impl DraggedProjectFile {
    /// The absolute path, joined per component so it uses the platform's
    /// separators.
    pub fn absolute(&self) -> PathBuf {
        self.path
            .split('/')
            .fold(self.root.clone(), |file, part| file.join(part))
    }

    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// What follows the pointer while a file is dragged.
pub struct DraggedFileView {
    name: SharedString,
}

impl DraggedFileView {
    pub fn new(dragged: &DraggedProjectFile) -> Self {
        Self {
            name: dragged.name().to_owned().into(),
        }
    }
}

impl Render for DraggedFileView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_sm()
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().drag_border)
            .text_xs()
            .text_color(cx.theme().foreground)
            .child(self.name.clone())
    }
}
