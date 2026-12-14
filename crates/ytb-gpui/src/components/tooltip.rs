//! GPUI 標準 `.tooltip(...)` 用の共通テキストツールチップ基盤。

use gpui::{div, prelude::*, px, AnyView, App, Context, SharedString, Window};

use crate::theme::{Theme, UiFontGlobal};

/// 折り返し対応の単色パネル型テキストツールチップビュー。
struct TextTooltip {
    text: SharedString,
    theme: Theme,
}

/// `UiFontGlobal` の有無からツールチップへ適用するフォントファミリ名を解決する。
fn resolve_tooltip_font_family(global: Option<UiFontGlobal>) -> Option<&'static str> {
    global.map(|g| g.0).unwrap_or_default().gpui_font_family()
}

impl Render for TextTooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let font_family = resolve_tooltip_font_family(cx.try_global::<UiFontGlobal>().copied());
        div()
            .when_some(font_family, |el, f| el.font_family(f))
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

#[cfg(test)]
mod tests {
    use super::resolve_tooltip_font_family;
    use crate::theme::{UiFontFamily, UiFontGlobal};

    /// TT-01: `UiFontGlobal` の設定値および未設定時のフォールバックが仕様どおり解決されること。
    #[test]
    fn tt_01_resolve_tooltip_font_family_inherits_global_setting() {
        assert_eq!(
            resolve_tooltip_font_family(None),
            UiFontFamily::default().gpui_font_family()
        );
        assert_eq!(
            resolve_tooltip_font_family(Some(UiFontGlobal(UiFontFamily::MeiryoUi))),
            Some("Meiryo UI")
        );
        assert_eq!(
            resolve_tooltip_font_family(Some(UiFontGlobal(UiFontFamily::BizUdpGothic))),
            Some("BIZ UDPGothic")
        );
        assert_eq!(
            resolve_tooltip_font_family(Some(UiFontGlobal(UiFontFamily::System))),
            None
        );
    }
}
