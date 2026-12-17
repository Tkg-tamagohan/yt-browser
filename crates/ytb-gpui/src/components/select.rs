//! 最小自社セレクト（選択肢切替）コンポーネント。

use gpui::{div, prelude::*, px, App, ClickEvent, IntoElement, SharedString, Window};

use crate::theme::Theme;

/// セレクトの 1 選択肢。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectOption {
    pub value: SharedString,
    pub label: SharedString,
}

impl SelectOption {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

/// セグメント式のインライン選択肢コンポーネント（クリックで即時切替）。
pub fn select_group(
    id_prefix: impl Into<SharedString>,
    label: impl Into<SharedString>,
    options: &[SelectOption],
    selected_value: &str,
    theme: Theme,
    on_select: impl Fn(SharedString, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
) -> impl IntoElement {
    let id_prefix: SharedString = id_prefix.into();
    let mut row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .p(px(2.0))
        .rounded_md()
        .bg(theme.bg_deep)
        .border_1()
        .border_color(theme.border);

    for (idx, opt) in options.iter().enumerate() {
        let active = opt.value.as_ref() == selected_value;
        let value = opt.value.clone();
        let cb = on_select.clone();
        let item = div()
            .id((id_prefix.clone(), idx))
            .px_2p5()
            .py_1()
            .rounded_sm()
            .text_xs()
            .bg(if active {
                theme.bg_selected
            } else {
                theme.bg_deep
            })
            .text_color(if active {
                theme.accent_bright
            } else {
                theme.fg_dim
            })
            .hover(move |s| s.bg(theme.bg_hover))
            .active(move |s| s.bg(theme.bg_active))
            .on_click(move |ev, win, cx| cb(value.clone(), ev, win, cx))
            .child(opt.label.clone());
        row = row.child(item);
    }

    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(label.into()),
        )
        .child(row)
}
