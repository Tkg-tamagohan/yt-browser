//! 行アクション共有コンポーネント（`VideoActions.svelte`・`QueueButtons.svelte`・`LiveWaitButton.svelte` 準拠）。
//!
//! お気に入り（`★`/`☆`）・プレイリスト追加メニュー（`+`）・あとで見る（`後`/`WL`）・
//! キュー追加（`Q+`）・次に再生（`Q▶`）・配信を待機（`待`/`Wait`）を提供する。

use gpui::{
    div, prelude::*, px, App, ClickEvent, Div, ElementId, IntoElement, MouseButton, SharedString,
    Stateful, Window,
};

use crate::components::tooltip::text_tooltip;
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
) -> Stateful<Div> {
    let (bg, border, fg) = if active {
        (theme.bg_selected, theme.accent, theme.accent_bright)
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
            .hover(move |s| s.bg(theme.bg_hover))
            .active(move |s| s.bg(theme.bg_active))
            .on_click(on_click);
    }
    chip
}

/// 小型行アクションボタンの共通スタイルを構築する。
fn action_chip(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    theme: Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    compact_action_chip(id, label, active, false, false, theme, on_click)
}

/// 「あとで見る」短縮チップの表示文字列を返す。
fn watch_later_chip_label(lang: Language) -> &'static str {
    t(lang, "videoActions.watchLater.short")
}

/// 「配信待機」チップの表示文字列を返す。
fn live_wait_chip_label(lang: Language, waiting: bool) -> &'static str {
    if waiting {
        t(lang, "livewait.waiting")
    } else {
        t(lang, "videoActions.liveWait.short")
    }
}

/// 共有行アクション群を構築する（既存画面向け後方互換ラッパ）。
pub fn video_actions(
    props: VideoActionsProps,
    callbacks: VideoActionsCallbacks,
) -> impl IntoElement {
    video_actions_with_uid(props, None, callbacks)
}

/// 共有行アクション群を構築する（`row_uid` 指定時は `("va-fav", row_uid)` 等の 0-alloc `ElementId` を採用）。
pub fn video_actions_with_uid(
    props: VideoActionsProps,
    row_uid: Option<u64>,
    callbacks: VideoActionsCallbacks,
) -> impl IntoElement {
    let theme = props.theme;
    let lang = props.lang;
    let prefix = props.id_prefix;
    let make_id = |static_name: &'static str, suffix: &str| -> ElementId {
        match row_uid {
            Some(uid) => (static_name, uid).into(),
            None => SharedString::from(format!("{prefix}-{suffix}")).into(),
        }
    };

    let fav_cb = callbacks.on_toggle_fav;
    let menu_cb = callbacks.on_toggle_playlist_menu;
    let wl_cb = callbacks.on_toggle_watch_later;
    let q_add_cb = callbacks.on_queue_add;
    let q_next_cb = callbacks.on_queue_play_next;

    // プレイリスト「+」ボタンはクリック座標（左クリック位置）をメニュー配置アンカーとして渡す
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
        theme.bg_selected
    } else {
        theme.bg_button
    };

    let plus_btn = div()
        .id(make_id("va-pl", "pl"))
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(menu_border)
        .bg(menu_bg)
        .text_xs()
        .line_height(px(16.0))
        .text_color(menu_fg)
        .hover(move |s| s.bg(theme.bg_hover))
        .active(move |s| s.bg(theme.bg_active))
        .tooltip(text_tooltip(
            SharedString::new_static(t(lang, "library.playlist.addTo")),
            theme,
        ))
        .on_mouse_down(MouseButton::Left, move |ev, win, cx| {
            cx.stop_propagation();
            menu_cb(
                f32::from(ev.position.x),
                f32::from(ev.position.y) + 12.0,
                win,
                cx,
            );
        })
        .child("+");

    let fav_tooltip = if props.faved {
        SharedString::new_static(t(lang, "library.favorite.remove"))
    } else {
        SharedString::new_static(t(lang, "library.favorite.add"))
    };
    let wl_tooltip = if props.watch_later {
        SharedString::new_static(t(lang, "library.watchLater.remove"))
    } else {
        SharedString::new_static(t(lang, "library.watchLater.add"))
    };

    let mut row = div()
        .max_w_full()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(
            action_chip(
                make_id("va-fav", "fav"),
                SharedString::new_static(if props.faved { "★" } else { "☆" }),
                props.faved,
                theme,
                move |ev, win, cx| fav_cb(ev, win, cx),
            )
            .tooltip(text_tooltip(fav_tooltip, theme)),
        )
        .child(plus_btn)
        .child(
            action_chip(
                make_id("va-wl", "wl"),
                SharedString::new_static(watch_later_chip_label(lang)),
                props.watch_later,
                theme,
                move |ev, win, cx| wl_cb(ev, win, cx),
            )
            .tooltip(text_tooltip(wl_tooltip, theme)),
        )
        .child(
            action_chip(
                make_id("va-qadd", "qadd"),
                SharedString::new_static("Q+"),
                false,
                theme,
                move |ev, win, cx| q_add_cb(ev, win, cx),
            )
            .tooltip(text_tooltip(
                SharedString::new_static(t(lang, "videoActions.queueAdd.tooltip")),
                theme,
            )),
        )
        .child(
            action_chip(
                make_id("va-qnext", "qnext"),
                SharedString::new_static("Q▶"),
                false,
                theme,
                move |ev, win, cx| q_next_cb(ev, win, cx),
            )
            .tooltip(text_tooltip(
                SharedString::new_static(t(lang, "queue.playNext")),
                theme,
            )),
        );

    if props.livewait {
        if let Some(lw_cb) = callbacks.on_toggle_live_wait {
            let label = SharedString::new_static(live_wait_chip_label(lang, props.waiting));
            let lw_tooltip = if props.waiting {
                SharedString::new_static(t(lang, "livewait.remove"))
            } else {
                SharedString::new_static(t(lang, "livewait.add"))
            };
            row = row.child(
                action_chip(
                    make_id("va-lw", "lw"),
                    label,
                    props.waiting,
                    theme,
                    move |ev, win, cx| lw_cb(ev, win, cx),
                )
                .tooltip(text_tooltip(lw_tooltip, theme)),
            );
        }
    }

    row
}

#[cfg(test)]
mod tests {
    use super::{live_wait_chip_label, watch_later_chip_label};
    use crate::i18n::Language;

    fn contains_japanese_char(s: &str) -> bool {
        s.chars().any(|c| {
            matches!(
                c as u32,
                0x3040..=0x309F | 0x30A0..=0x30FF | 0x4E00..=0x9FFF | 0x3400..=0x4DBF
            )
        })
    }

    /// VA-01: 「あとで見る」短縮チップが Ja / En 仕様どおりで英語時に日本語文字を含まないこと。
    #[test]
    fn va_01_watch_later_chip_label_localized() {
        assert_eq!(watch_later_chip_label(Language::Ja), "後");
        let en = watch_later_chip_label(Language::En);
        assert_eq!(en, "WL");
        assert!(
            !contains_japanese_char(en),
            "English watch-later chip must not contain Japanese chars: {en}"
        );
    }

    /// VA-02: 「配信待機」チップが Ja / En および待機中フラグの仕様どおりで英語時に日本語文字を含まないこと。
    #[test]
    fn va_02_live_wait_chip_label_localized() {
        assert_eq!(live_wait_chip_label(Language::Ja, false), "待");
        assert_eq!(live_wait_chip_label(Language::Ja, true), "待機中");

        let en_idle = live_wait_chip_label(Language::En, false);
        let en_waiting = live_wait_chip_label(Language::En, true);
        assert_eq!(en_idle, "Wait");
        assert_eq!(en_waiting, "Waiting");
        assert!(
            !contains_japanese_char(en_idle),
            "English live-wait idle chip must not contain Japanese chars: {en_idle}"
        );
        assert!(
            !contains_japanese_char(en_waiting),
            "English live-wait waiting chip must not contain Japanese chars: {en_waiting}"
        );
    }
}
