//! 共通プルダウンメニュー（トリガーボタン + ルート直下オーバーレイ描画）。
//!
//! スクロールコンテナ（`.overflow_y_scroll()`）によるクリップを回避するため、
//! トリガーのみ各カード・ツールバー内へ配置し、展開パネルは `ShellView::render` ルート直下へ
//! 画面端クランプ付き `.absolute()` で描画する。

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    canvas, div, prelude::*, px, AnyElement, App, ClickEvent, FocusHandle, IntoElement,
    MouseButton, ScrollHandle, SharedString, Window,
};

use crate::components::button::is_activate_key;
use crate::components::tooltip::text_tooltip;
use crate::logic::context_menu::{context_menu_max_height, context_menu_pos_with_size};
use crate::theme::Theme;

/// プルダウン選択肢クリック時のコールバック型。
pub type DropdownSelectCb = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
/// プルダウンキーボード操作（強調移動・項目確定）のコールバック型。
pub type DropdownIndexCb = Rc<dyn Fn(usize, &mut Window, &mut App) + 'static>;
type BoundsCell = Rc<Cell<Option<(f32, f32, f32, f32)>>>;

/// プルダウンメニューの 1 選択肢。
pub struct DropdownOption {
    pub label: SharedString,
    pub selected: bool,
    pub on_select: DropdownSelectCb,
}

/// プルダウンオーバーレイのキーボード操作（矢印・Home/End・Enter/Space）配線。
pub struct DropdownKeyNav<'a> {
    pub focus_handle: &'a FocusHandle,
    pub scroll_handle: Option<&'a ScrollHandle>,
    pub highlighted: Option<usize>,
    pub on_move: DropdownIndexCb,
    pub on_activate: DropdownIndexCb,
}

/// プルダウン一覧のスクロール位置を強調項目インデックスへ追従させる。
pub fn sync_dropdown_scroll_to_index(scroll_handle: &ScrollHandle, index: usize) {
    scroll_handle.scroll_to_item(index);
}

/// トリガー要素の測定済み境界 `(left, top, right, bottom)` から展開アンカー座標を算出する。
pub fn dropdown_anchor_from_bounds(
    bounds: Option<(f32, f32, f32, f32)>,
    click_x: f32,
    click_y: f32,
) -> (f32, f32) {
    match bounds {
        Some((left, _top, _right, bottom)) => (left, bottom + 2.0),
        None => (click_x, click_y + 14.0),
    }
}

/// プルダウン項目のキーボード移動先インデックスを算出する。
pub fn move_dropdown_index(current: Option<usize>, len: usize, key: &str) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match key {
        "down" | "ArrowDown" => Some(current.map_or(0, |i| (i + 1) % len)),
        "up" | "ArrowUp" => Some(current.map_or(len - 1, |i| if i == 0 { len - 1 } else { i - 1 })),
        "home" | "Home" => Some(0),
        "end" | "End" => Some(len - 1),
        _ => None,
    }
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
    dropdown_trigger_button_focusable(id, label, open, max_label_width, theme, None, on_toggle)
}

/// Opt-in `Tab` フォーカスとトリガー境界基準配置 `(left, bottom + 2.0)` を備えたトリガーボタン。
pub fn dropdown_trigger_button_focusable(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    open: bool,
    max_label_width: Option<f32>,
    theme: Theme,
    focus_handle: Option<&FocusHandle>,
    on_toggle: impl Fn(f32, f32, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let border = if open { theme.accent } else { theme.border };
    let bg = if open {
        theme.bg_selected
    } else {
        theme.bg_button
    };
    let fg = if open { theme.accent_bright } else { theme.fg };

    let label_shared: SharedString = label.into();
    let tooltip_label = label_shared.clone();
    let mut label_el = div().child(label_shared);
    if let Some(max_w) = max_label_width {
        label_el = label_el.max_w(px(max_w)).truncate();
    }

    let bounds_cell: BoundsCell = Rc::new(Cell::new(None));
    let bounds_for_probe = Rc::clone(&bounds_cell);
    let bounds_probe = canvas(
        move |bounds, _, _| {
            let left = f32::from(bounds.left());
            let top = f32::from(bounds.top());
            let right = f32::from(bounds.right());
            let bottom = f32::from(bounds.bottom());
            bounds_for_probe.set(Some((left, top, right, bottom)));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0();

    let on_toggle = Rc::new(on_toggle);
    let on_toggle_click = Rc::clone(&on_toggle);
    let bounds_for_click = Rc::clone(&bounds_cell);

    let btn = div()
        .id(id.into())
        .relative()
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
            let (x, y) = dropdown_anchor_from_bounds(
                bounds_for_click.get(),
                f32::from(ev.position.x),
                f32::from(ev.position.y),
            );
            on_toggle_click(x, y, win, cx);
        })
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .when(max_label_width.is_some(), |el| {
            el.tooltip(text_tooltip(tooltip_label, theme))
        })
        .flex()
        .items_center()
        .gap_1()
        .child(bounds_probe)
        .child(label_el)
        .child("▾");

    if let Some(fh) = focus_handle {
        let on_toggle_key = Rc::clone(&on_toggle);
        btn.track_focus(fh)
            .focus(move |s| s.border_color(theme.accent_bright))
            .on_key_down(move |ev, win, cx| {
                let key = ev.keystroke.key.as_str();
                if is_activate_key(key) || matches!(key, "down" | "ArrowDown") {
                    cx.stop_propagation();
                    let (x, y) = dropdown_anchor_from_bounds(bounds_cell.get(), 0.0, 0.0);
                    on_toggle_key(x, y, win, cx);
                }
            })
    } else {
        btn
    }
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
    render_dropdown_overlay_with_nav(
        id_prefix,
        anchor_x,
        anchor_y,
        width,
        viewport_width,
        viewport_height,
        options,
        theme,
        None,
    )
}

/// キーボード矢印移動・省略ツールチップ対応の共通プルダウンオーバーレイを描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_dropdown_overlay_with_nav(
    id_prefix: impl Into<SharedString>,
    anchor_x: f32,
    anchor_y: f32,
    width: f32,
    viewport_width: f32,
    viewport_height: f32,
    options: Vec<DropdownOption>,
    theme: Theme,
    nav: Option<DropdownKeyNav<'_>>,
) -> AnyElement {
    let id_prefix: SharedString = id_prefix.into();
    let option_count = options.len();
    let est_height = ((option_count.max(1) as f32) * 28.0 + 12.0).min(260.0);
    let pos = context_menu_pos_with_size(
        anchor_x,
        anchor_y,
        viewport_width,
        viewport_height,
        width,
        est_height,
    );
    let max_h = context_menu_max_height(pos.y, viewport_height).min(280.0);
    let highlighted = nav.as_ref().and_then(|n| n.highlighted);
    let scroll_handle = nav.as_ref().and_then(|n| n.scroll_handle);

    let mut list = div()
        .id((id_prefix.clone(), 0usize))
        .flex()
        .flex_col()
        .gap_0p5()
        .max_h(px(max_h))
        .overflow_y_scroll()
        .when_some(scroll_handle, |el, sh| el.track_scroll(sh));

    for (idx, opt) in options.into_iter().enumerate() {
        let selected = opt.selected;
        let is_highlighted = highlighted == Some(idx);
        let on_select = opt.on_select;
        let tip_label = opt.label.clone();
        list = list.child(
            div()
                .id((id_prefix.clone(), idx + 1))
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .bg(if selected {
                    theme.bg_selected
                } else if is_highlighted {
                    theme.bg_hover
                } else {
                    theme.bg_panel
                })
                .text_color(if selected {
                    theme.accent_bright
                } else {
                    theme.fg
                })
                .tooltip(text_tooltip(tip_label, theme))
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

    let panel = div()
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
        .child(list);

    if let Some(nav) = nav {
        let on_move = Rc::clone(&nav.on_move);
        let on_activate = Rc::clone(&nav.on_activate);
        let cur = nav.highlighted;
        panel
            .track_focus(nav.focus_handle)
            .on_key_down(move |ev, win, cx| {
                let key = ev.keystroke.key.as_str();
                if let Some(next) = move_dropdown_index(cur, option_count, key) {
                    cx.stop_propagation();
                    on_move(next, win, cx);
                } else if is_activate_key(key) {
                    if let Some(idx) = cur.filter(|&i| i < option_count) {
                        cx.stop_propagation();
                        on_activate(idx, win, cx);
                    }
                }
            })
            .into_any_element()
    } else {
        panel.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DD-POS-01: トリガー境界 `(left, bottom + 2.0)` 基準配置とフォールバック、矢印キー循環移動を検証する。
    #[test]
    fn dd_pos_01_bounds_anchor_and_keyboard_navigation() {
        assert_eq!(
            dropdown_anchor_from_bounds(Some((120.0, 40.0, 260.0, 68.0)), 190.0, 52.0),
            (120.0, 70.0)
        );
        assert_eq!(
            dropdown_anchor_from_bounds(None, 190.0, 52.0),
            (190.0, 66.0)
        );

        assert_eq!(move_dropdown_index(None, 0, "ArrowDown"), None);
        assert_eq!(move_dropdown_index(None, 3, "ArrowDown"), Some(0));
        assert_eq!(move_dropdown_index(Some(0), 3, "down"), Some(1));
        assert_eq!(move_dropdown_index(Some(2), 3, "ArrowDown"), Some(0));
        assert_eq!(move_dropdown_index(None, 3, "ArrowUp"), Some(2));
        assert_eq!(move_dropdown_index(Some(0), 3, "up"), Some(2));
        assert_eq!(move_dropdown_index(Some(2), 3, "ArrowUp"), Some(1));
        assert_eq!(move_dropdown_index(Some(2), 3, "Home"), Some(0));
        assert_eq!(move_dropdown_index(Some(0), 3, "End"), Some(2));
        assert_eq!(move_dropdown_index(Some(1), 3, "x"), None);

        // 長い一覧で強調先へ ScrollHandle が追従要求できること（境界インデックス含めパニックなし）
        let scroll = ScrollHandle::new();
        sync_dropdown_scroll_to_index(&scroll, 25);
        sync_dropdown_scroll_to_index(&scroll, 0);
    }
}
