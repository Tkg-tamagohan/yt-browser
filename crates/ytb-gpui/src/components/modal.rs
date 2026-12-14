//! 最小自社モーダルコンポーネント（フォーカストラップ・ESC 閉鎖・背景暗転）。

use gpui::{
    actions, div, prelude::*, px, AnyElement, App, ClickEvent, FocusHandle, IntoElement,
    KeyBinding, MouseButton, SharedString, Window,
};

use crate::theme::Theme;

actions!(ytb_modal, [DismissModal, TrapTab, TrapShiftTab]);

/// モーダル用のキーバインド（ESC 閉鎖・Tab フォーカストラップ）を登録する。
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", DismissModal, Some("YtbModal")),
        KeyBinding::new("tab", TrapTab, Some("YtbModal")),
        KeyBinding::new("shift-tab", TrapShiftTab, Some("YtbModal")),
    ]);
}

/// フォーカストラップと ESC 閉鎖を備えたモーダルオーバーレイ要素を生成する。
#[allow(clippy::too_many_arguments)]
pub fn modal_overlay(
    focus_handle: &FocusHandle,
    title: impl Into<SharedString>,
    close_label: impl Into<SharedString>,
    body: AnyElement,
    theme: Theme,
    on_dismiss_action: impl Fn(&DismissModal, &mut Window, &mut App) + 'static,
    on_close_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    modal_overlay_closable(
        focus_handle,
        title,
        close_label,
        true,
        body,
        theme,
        on_dismiss_action,
        on_close_click,
    )
}

/// 右上の閉じるボタン表示有無を切り替えられるモーダルオーバーレイ要素を生成する。
///
/// 更新適用中など途中閉鎖を抑止したいモーダルでは `closable = false` を渡す。
#[allow(clippy::too_many_arguments)]
pub fn modal_overlay_closable(
    focus_handle: &FocusHandle,
    title: impl Into<SharedString>,
    close_label: impl Into<SharedString>,
    closable: bool,
    body: AnyElement,
    theme: Theme,
    on_dismiss_action: impl Fn(&DismissModal, &mut Window, &mut App) + 'static,
    on_close_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let focus_for_trap = focus_handle.clone();
    let focus_for_shift_trap = focus_handle.clone();

    let mut header = div().flex().items_center().justify_between().child(
        div()
            .text_base()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(theme.fg_strong)
            .child(title.into()),
    );
    if closable {
        header = header.child(
            div()
                .id("ytb-modal-close-btn")
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(theme.bg_button)
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.fg)
                .hover(move |s| s.bg(theme.bg_hover))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(on_close_click)
                .child(close_label.into()),
        );
    }

    div()
        .id("ytb-modal-backdrop")
        .absolute()
        .inset_0()
        .bg(theme.overlay)
        .flex()
        .items_center()
        .justify_center()
        .key_context("YtbModal")
        .track_focus(focus_handle)
        .on_action(on_dismiss_action)
        .on_action(move |_: &TrapTab, window, cx| {
            // フォーカスがモーダル外へ抜けないようモーダル内へ留める
            window.focus(&focus_for_trap, cx);
        })
        .on_action(move |_: &TrapShiftTab, window, cx| {
            window.focus(&focus_for_shift_trap, cx);
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            div()
                .id("ytb-modal-dialog")
                .w(px(440.0))
                .max_w(px(540.0))
                .rounded_lg()
                .bg(theme.bg_panel)
                .border_1()
                .border_color(theme.border)
                .shadow_lg()
                .p_4()
                .flex()
                .flex_col()
                .gap_3()
                .child(header)
                .child(body),
        )
}
