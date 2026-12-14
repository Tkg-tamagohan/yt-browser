//! 行アクション共有コンポーネント（`VideoActions.svelte`・`QueueButtons.svelte`・`LiveWaitButton.svelte` 準拠）。
//!
//! お気に入り（`★`/`☆`）・プレイリスト追加メニュー（`＋`）・あとで見る（`後`）・
//! キュー追加（`Q＋`）・次に再生（`Q▶`）・配信を待機（`待`/待機中）を提供する。

use gpui::{
    div, prelude::*, px, App, ClickEvent, ElementId, IntoElement, MouseButton, SharedString, Window,
};

use crate::i18n::{t, Language};
use crate::theme::Theme;

/// `video_actions` の表示状態。
pub struct VideoActionsProps {
    pub id_prefix: SharedString,
    pub faved: bool,
    pub watch_later: bool,
    pub livewait: bool,
    pub waiting: bool,
    pub menu_open_here: bool,
    pub theme: Theme,
    pub lang: Language,
}

/// 行アクションボタンのクリックコールバック型。
pub type ActionClickCallback = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
/// プレイリストメニュー開閉ボタンの座標付きコールバック型。
pub type PlaylistMenuToggleCallback = Box<dyn Fn(f32, f32, &mut Window, &mut App) + 'static>;

/// `video_actions` の操作コールバック群。
pub struct VideoActionsCallbacks {
    pub on_toggle_fav: ActionClickCallback,
    pub on_toggle_playlist_menu: PlaylistMenuToggleCallback,
    pub on_toggle_watch_later: ActionClickCallback,
    pub on_queue_add: ActionClickCallback,
    pub on_queue_play_next: ActionClickCallback,
    pub on_toggle_live_wait: Option<ActionClickCallback>,
}

/// `video_actions` と同じ高さ（22px）の小型行アクションチップを構築する。
pub fn compact_action_chip(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    danger: bool,
    disabled: bool,
    theme: Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (bg, border, fg) = if active {
        (theme.bg_highlight, theme.warn_soft, theme.warn_soft)
    } else if danger {
        (theme.bg_button, theme.danger_border, theme.danger)
    } else {
        (theme.bg_button, theme.border_row, theme.fg)
    };

    let mut chip = div()
        .id(id)
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_xs()
        .line_height(px(16.0))
        .text_color(fg)
        .child(label.into());

    if disabled {
        chip = chip.opacity(0.45);
    } else {
        chip = chip
            .hover(move |s| {
                if danger && !active {
                    s.bg(theme.bg_hover)
                } else {
                    s.bg(theme.bg_hover).text_color(theme.warn_soft)
                }
            })
            .active(move |s| s.bg(theme.bg_active))
            .on_click(on_click);
    }
    chip
}

/// 小型行アクションボタンの共通スタイルを構築する。
fn action_chip(
    id: SharedString,
    label: impl Into<SharedString>,
    active: bool,
    theme: Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    compact_action_chip(id, label, active, false, false, theme, on_click)
}

/// 共有行アクション群を構築する。
pub fn video_actions(
    props: VideoActionsProps,
    callbacks: VideoActionsCallbacks,
) -> impl IntoElement {
    let theme = props.theme;
    let lang = props.lang;
    let prefix = props.id_prefix;

    let fav_cb = callbacks.on_toggle_fav;
    let menu_cb = callbacks.on_toggle_playlist_menu;
    let wl_cb = callbacks.on_toggle_watch_later;
    let q_add_cb = callbacks.on_queue_add;
    let q_next_cb = callbacks.on_queue_play_next;

    // プレイリスト「＋」ボタンはクリック座標（左クリック位置）をメニュー配置アンカーとして渡す
    let menu_fg = if props.menu_open_here {
        theme.accent_bright
    } else {
        theme.fg
    };
    let menu_border = if props.menu_open_here {
        theme.accent
    } else {
        theme.border_row
    };
    let menu_bg = if props.menu_open_here {
        theme.bg_highlight
    } else {
        theme.bg_button
    };

    let plus_btn = div()
        .id(SharedString::from(format!("{prefix}-pl")))
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(menu_border)
        .bg(menu_bg)
        .text_xs()
        .line_height(px(16.0))
        .text_color(menu_fg)
        .hover(move |s| s.bg(theme.bg_hover).text_color(theme.warn_soft))
        .active(move |s| s.bg(theme.bg_active))
        .on_mouse_down(MouseButton::Left, move |ev, win, cx| {
            cx.stop_propagation();
            menu_cb(
                f32::from(ev.position.x),
                f32::from(ev.position.y) + 12.0,
                win,
                cx,
            );
        })
        .child("＋");

    let mut row = div()
        .max_w_full()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(action_chip(
            SharedString::from(format!("{prefix}-fav")),
            if props.faved { "★" } else { "☆" },
            props.faved,
            theme,
            move |ev, win, cx| fav_cb(ev, win, cx),
        ))
        .child(plus_btn)
        .child(action_chip(
            SharedString::from(format!("{prefix}-wl")),
            "後",
            props.watch_later,
            theme,
            move |ev, win, cx| wl_cb(ev, win, cx),
        ))
        .child(action_chip(
            SharedString::from(format!("{prefix}-qadd")),
            "Q＋",
            false,
            theme,
            move |ev, win, cx| q_add_cb(ev, win, cx),
        ))
        .child(action_chip(
            SharedString::from(format!("{prefix}-qnext")),
            "Q▶",
            false,
            theme,
            move |ev, win, cx| q_next_cb(ev, win, cx),
        ));

    if props.livewait {
        if let Some(lw_cb) = callbacks.on_toggle_live_wait {
            let label = if props.waiting {
                t(lang, "livewait.waiting")
            } else {
                "待"
            };
            row = row.child(action_chip(
                SharedString::from(format!("{prefix}-lw")),
                label,
                props.waiting,
                theme,
                move |ev, win, cx| lw_cb(ev, win, cx),
            ));
        }
    }

    row
}
