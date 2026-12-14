//! 最小自社ボタンコンポーネント（`Default` / `Primary` / `Selected` / `Danger` / `Ghost`、disabled 対応）。

use gpui::{div, prelude::*, px, App, ClickEvent, ElementId, IntoElement, SharedString, Window};

use crate::theme::Theme;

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
) -> impl IntoElement {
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
        base.opacity(0.55)
    } else {
        base.hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .on_click(on_click)
    }
}
