//! 最小自社トグルスイッチコンポーネント（有効/無効・テーマ対応）。

use gpui::{div, prelude::*, px, App, ClickEvent, ElementId, IntoElement, SharedString, Window};

use crate::theme::Theme;

/// ラベル付きトグルスイッチを生成する。
pub fn toggle(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    checked: bool,
    disabled: bool,
    theme: Theme,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let track_bg = if checked {
        theme.accent_strong
    } else {
        theme.bg_subtle
    };
    let thumb_bg = if checked { theme.on_accent } else { theme.fg };

    let track = div()
        .w(px(36.0))
        .h(px(20.0))
        .rounded(px(10.0))
        .bg(track_bg)
        .border_1()
        .border_color(theme.border)
        .p(px(2.0))
        .flex()
        .items_center()
        .when(checked, |d| d.justify_end())
        .when(!checked, |d| d.justify_start())
        .child(div().w(px(14.0)).h(px(14.0)).rounded(px(7.0)).bg(thumb_bg));

    let row = div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .text_sm()
        .text_color(if disabled { theme.fg_muted } else { theme.fg })
        .child(track)
        .child(label.into());

    if disabled {
        row.opacity(0.45)
    } else {
        row.rounded_sm()
            .hover(move |s| s.bg(theme.bg_hover))
            .active(move |s| s.bg(theme.bg_active))
            .on_click(on_toggle)
    }
}
