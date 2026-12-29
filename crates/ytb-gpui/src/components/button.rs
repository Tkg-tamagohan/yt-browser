//! 最小自社ボタンコンポーネント（`Default` / `Primary` / `Selected` / `Danger` / `Ghost`、disabled 対応）。

use gpui::{
    div, prelude::*, px, App, ClickEvent, Div, ElementId, FocusHandle, MouseButton, SharedString,
    Stateful, Window,
};

use crate::theme::{Theme, DISABLED_OPACITY};

/// フォーカス可能コントロールを起動する確定キー（Enter / Space）か判定する。
pub fn is_activate_key(key: &str) -> bool {
    matches!(key, "enter" | "Enter" | "space" | " ")
}

/// ボタンの視覚バリアント。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonVariant {
    #[default]
    Default,
    Primary,
    Selected,
    Danger,
    Ghost,
}

/// テーマ連動ボタン要素を生成する。
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    disabled: bool,
    theme: Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let (bg, hover_bg, active_bg, fg, border) = match variant {
        ButtonVariant::Default => (
            theme.bg_button,
            theme.bg_hover,
            theme.bg_active,
            theme.fg,
            theme.border,
        ),
        ButtonVariant::Primary => (
            theme.accent_strong,
            theme.accent,
            theme.accent_active,
            theme.on_accent,
            theme.accent_strong,
        ),
        ButtonVariant::Selected => (
            theme.bg_selected,
            theme.bg_hover,
            theme.bg_active,
            theme.accent_bright,
            theme.accent,
        ),
        ButtonVariant::Danger => (
            theme.bg_button,
            theme.bg_hover,
            theme.bg_active,
            theme.danger,
            theme.danger_border,
        ),
        ButtonVariant::Ghost => (
            theme.bg_panel,
            theme.bg_hover,
            theme.bg_active,
            theme.fg_dim,
            theme.border_row,
        ),
    };

    let base = div()
        .id(id)
        .px_3()
        .py_1p5()
        .rounded_md()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .text_sm()
        .line_height(px(18.0))
        .flex()
        .items_center()
        .justify_center()
        .child(label.into());

    if disabled {
        base.opacity(DISABLED_OPACITY)
    } else {
        base.hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .on_click(on_click)
    }
}

/// Opt-in で `Tab` フォーカス・可視フォーカス枠・Enter/Space 確定に対応したボタン要素を生成する。
///
/// フォーカス保持要素として `MouseButton::Left` / `Right` 双方の `on_mouse_down` で
/// `cx.stop_propagation()` を呼び、ルートの外側クリック閉鎖ハンドラへの伝播を防ぐ。
#[allow(dead_code)]
pub fn button_focusable(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    disabled: bool,
    theme: Theme,
    focus_handle: Option<&FocusHandle>,
    on_activate: impl Fn(&mut Window, &mut App) + Clone + 'static,
) -> Stateful<Div> {
    let on_click_cb = on_activate.clone();
    let el = button(id, label, variant, disabled, theme, move |_, win, cx| {
        on_click_cb(win, cx);
    });
    if disabled {
        return el;
    }
    if let Some(fh) = focus_handle {
        el.track_focus(fh)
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
        el
    }
}
