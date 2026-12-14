//! 共通プルダウンメニュー（トリガーボタン + ルート直下オーバーレイ描画）。
//!
//! スクロールコンテナ（`.overflow_y_scroll()`）によるクリップを回避するため、
//! トリガーのみ各カード・ツールバー内へ配置し、展開パネルは `ShellView::render` ルート直下へ
//! 画面端クランプ付き `.absolute()` で描画する。

use gpui::{
    div, prelude::*, px, AnyElement, App, ClickEvent, IntoElement, MouseButton, SharedString,
    Window,
};

use crate::logic::context_menu::{context_menu_max_height, context_menu_pos_with_size};
use crate::theme::Theme;

/// プルダウン選択肢クリック時のコールバック型。
pub type DropdownSelectCb = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// プルダウンメニューの 1 選択肢。
pub struct DropdownOption {
    pub label: SharedString,
    pub selected: bool,
    pub on_select: DropdownSelectCb,
}

/// プルダウントリガーボタンを構築する。
///
/// `MouseButton::Left` / `Right` 双方の `on_mouse_down` で `cx.stop_propagation()` を呼び、
/// ルートの外側クリック閉鎖ハンドラへの伝播を防ぐ。
pub fn dropdown_trigger_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    open: bool,
    max_label_width: Option<f32>,
    theme: Theme,
    on_toggle: impl Fn(f32, f32, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let border = if open { theme.accent } else { theme.border };
    let bg = if open {
        theme.bg_selected
    } else {
        theme.bg_button
    };
    let fg = if open { theme.accent_bright } else { theme.fg };

    let mut label_el = div().child(label.into());
    if let Some(max_w) = max_label_width {
        label_el = label_el.max_w(px(max_w)).truncate();
    }

    div()
        .id(id.into())
        .px_2()
        .py_1()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_xs()
        .text_color(fg)
        .hover(move |s| s.bg(theme.bg_hover))
        .active(move |s| s.bg(theme.bg_active))
        .on_mouse_down(MouseButton::Left, move |ev, win, cx| {
            cx.stop_propagation();
            on_toggle(
                f32::from(ev.position.x),
                f32::from(ev.position.y) + 14.0,
                win,
                cx,
            );
        })
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .flex()
        .items_center()
        .gap_1()
        .child(label_el)
        .child("▾")
}

/// ルート直下へ `.absolute()` 配置する共通プルダウンオーバーレイを描画する。
///
/// `MouseButton::Left` / `Right` 双方の `on_mouse_down` で `cx.stop_propagation()` を呼び、
/// オーバーレイ内操作でルート側の閉鎖ハンドラが発火しないようにする。
#[allow(clippy::too_many_arguments)]
pub fn render_dropdown_overlay(
    id_prefix: impl Into<SharedString>,
    anchor_x: f32,
    anchor_y: f32,
    width: f32,
    viewport_width: f32,
    viewport_height: f32,
    options: Vec<DropdownOption>,
    theme: Theme,
) -> AnyElement {
    let id_prefix: SharedString = id_prefix.into();
    let est_height = ((options.len().max(1) as f32) * 28.0 + 12.0).min(260.0);
    let pos = context_menu_pos_with_size(
        anchor_x,
        anchor_y,
        viewport_width,
        viewport_height,
        width,
        est_height,
    );
    let max_h = context_menu_max_height(pos.y, viewport_height).min(280.0);

    let mut list = div()
        .id((id_prefix.clone(), 0usize))
        .flex()
        .flex_col()
        .gap_0p5()
        .max_h(px(max_h))
        .overflow_y_scroll();

    for (idx, opt) in options.into_iter().enumerate() {
        let selected = opt.selected;
        let on_select = opt.on_select;
        list = list.child(
            div()
                .id((id_prefix.clone(), idx + 1))
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .bg(if selected {
                    theme.bg_selected
                } else {
                    theme.bg_panel
                })
                .text_color(if selected {
                    theme.accent_bright
                } else {
                    theme.fg
                })
                .hover(move |s| s.bg(theme.bg_hover))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(on_select)
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .w(px(12.0))
                        .flex_shrink_0()
                        .child(if selected { "✓" } else { "" }),
                )
                .child(div().flex_1().min_w_0().truncate().child(opt.label)),
        );
    }

    div()
        .id(id_prefix)
        .absolute()
        .left(px(pos.x))
        .top(px(pos.y))
        .w(px(width))
        .p_1()
        .rounded_md()
        .bg(theme.bg_panel)
        .border_1()
        .border_color(theme.border)
        .shadow_lg()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(list)
        .into_any_element()
}
