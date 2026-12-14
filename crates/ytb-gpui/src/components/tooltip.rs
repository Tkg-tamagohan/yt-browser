//! GPUI 標準 `.tooltip(...)` 用の共通テキストツールチップ基盤。

use gpui::{div, prelude::*, px, AnyView, App, Context, SharedString, Window};

use crate::theme::Theme;

/// 折り返し対応の単色パネル型テキストツールチップビュー。
struct TextTooltip {
    text: SharedString,
    theme: Theme,
}

impl Render for TextTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        div()
            .px_2()
            .py_1()
            .max_w(px(280.0))
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .shadow_lg()
            .text_xs()
            .line_height(px(16.0))
            .text_color(theme.fg)
            .child(self.text.clone())
    }
}

/// GPUI 標準 `StatefulInteractiveElement::tooltip` へ渡すテキストツールチップビルダーを返す。
pub fn text_tooltip(
    text: impl Into<SharedString>,
    theme: Theme,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |_window: &mut Window, cx: &mut App| {
        let text = text.clone();
        cx.new(move |_| TextTooltip { text, theme }).into()
    }
}
