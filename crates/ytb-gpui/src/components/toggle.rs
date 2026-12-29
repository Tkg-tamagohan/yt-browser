//! 最小自社トグルスイッチコンポーネント（有効/無効・テーマ対応）。

use gpui::{
    div, prelude::*, px, App, ClickEvent, ElementId, FocusHandle, IntoElement, MouseButton,
    SharedString, Window,
};

use crate::components::button::is_activate_key;
use crate::theme::{Theme, DISABLED_OPACITY};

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
        // 無効時の二重減光（fg_muted + opacity）を避け、通常文字色に共通不透明度のみ適用する
        .text_color(theme.fg)
        .child(track)
        .child(label.into());

    if disabled {
        row.opacity(DISABLED_OPACITY)
    } else {
        row.rounded_sm()
            .hover(move |s| s.bg(theme.bg_hover))
            .active(move |s| s.bg(theme.bg_active))
            .on_click(on_toggle)
    }
}

/// Opt-in で `Tab` フォーカス・可視フォーカス枠・Enter/Space 切替に対応したトグルスイッチを生成する。
#[allow(dead_code)]
pub fn toggle_focusable(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    checked: bool,
    disabled: bool,
    theme: Theme,
    focus_handle: Option<&FocusHandle>,
    on_activate: impl Fn(&mut Window, &mut App) + Clone + 'static,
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
        .rounded_sm()
        .border_1()
        .border_color(gpui::transparent_black())
        .text_sm()
        .text_color(theme.fg)
        .child(track)
        .child(label.into());

    if disabled {
        return row.opacity(DISABLED_OPACITY);
    }
    let on_click_cb = on_activate.clone();
    let row = row
        .hover(move |s| s.bg(theme.bg_hover))
        .active(move |s| s.bg(theme.bg_active))
        .on_click(move |_, win, cx| on_click_cb(win, cx));
    if let Some(fh) = focus_handle {
        row.track_focus(fh)
            .focus(move |s| s.border_color(theme.accent_bright))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down(MouseButton::Right, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_key_down(move |ev, win, cx| {
                if is_activate_key(ev.keystroke.key.as_str()) {
                    cx.stop_propagation();
                    on_activate(win, cx);
                }
            })
    } else {
        row
    }
}
