//! チャットメッセージ一覧の共有描画コンポーネント（`src/lib/ChatList.svelte` 準拠）。
//!
//! 埋め込みパネル（`show_author = true`, `show_badges = true`, `fill_height = false`［最大高 320px］）と
//! 独立ポップアップ窓（`show_author` は設定連動, `show_badges = false`, `fill_height = true`）で共用する。

use gpui::{div, prelude::*, px, App, Entity, FontWeight, IntoElement, ScrollHandle, SharedString};
use ytb_core::model::ChatKind;

use crate::components::scrollbar::{
    wrap_scroll_fit, wrap_scroll_flex1, AutoScrollBind, ScrollablePane, ScrollbarSource,
    VerticalScrollbarView,
};

use crate::i18n::{t, Language};
use crate::logic::chat::ChatItem;
use crate::theme::Theme;

/// `render_chat_list` の表示オプション。
#[derive(Clone, Debug)]
pub struct ChatListOptions {
    pub id: SharedString,
    /// 投稿者名を表示するか（埋め込みは `true`、ポップアップは `chat.popup_show_author` 連動）。
    pub show_author: bool,
    /// スパチャ金額・メンバーシップバッジを表示するか（`show_author` が `true` のときのみ有効）。
    pub show_badges: bool,
    /// `true` なら flex コンテナの残り高いっぱい（ポップアップ窓）、`false` なら最大 320px（埋め込みパネル）。
    pub fill_height: bool,
    /// 本文基準フォントサイズ（px）。埋め込みパネルは 14px、ポップアップ窓は `chat.popup_font_size` 連動。
    pub font_size_px: f32,
    /// ローカルタイムゾーンオフセット（分）。
    pub tz_offset_minutes: i32,
}

/// 共有チャット一覧要素を構築する。
#[allow(clippy::too_many_arguments)]
pub fn render_chat_list(
    items: &[ChatItem],
    scroll_handle: &ScrollHandle,
    scrollbar: Entity<VerticalScrollbarView>,
    pane: Entity<ScrollablePane>,
    autoscroll: Option<AutoScrollBind>,
    opts: ChatListOptions,
    theme: Theme,
    lang: Language,
    cx: &mut App,
) -> impl IntoElement {
    let base_fs = opts.font_size_px.clamp(10.0, 32.0);
    let time_fs = base_fs * 0.89;
    let author_fs = base_fs * 0.91;
    let badge_fs = base_fs * 0.85;
    let subtle_fs = base_fs * 0.97;
    let fill_height = opts.fill_height;
    let scrollbar_id = SharedString::from(format!("{}-scrollbar", opts.id));

    let mut list = div()
        .id(opts.id)
        .overflow_y_scroll()
        .track_scroll(scroll_handle)
        .flex()
        .flex_col()
        .gap(px(2.0))
        .text_size(px(base_fs));

    if fill_height {
        list = list.flex_1().min_h_0();
    } else {
        list = list.max_h(px(320.0));
    }

    let wrap = |list_el: gpui::Stateful<gpui::Div>, cx: &mut App| {
        let source = ScrollbarSource::Scroll(scroll_handle.clone());
        if fill_height {
            div()
                .flex_1()
                .min_h_0()
                .mt_2()
                .flex()
                .flex_col()
                .child(wrap_scroll_flex1(
                    list_el,
                    scrollbar_id,
                    source,
                    scrollbar,
                    pane,
                    theme,
                    autoscroll,
                    cx,
                ))
                .into_any_element()
        } else {
            wrap_scroll_fit(
                list_el,
                scrollbar_id,
                source,
                scrollbar,
                pane,
                theme,
                autoscroll,
                cx,
            )
            .into_any_element()
        }
    };

    if items.is_empty() {
        list = list.child(
            div()
                .text_size(px(subtle_fs))
                .text_color(theme.fg_muted)
                .child(t(lang, "chat.empty")),
        );
        return wrap(list, cx);
    }

    for item in items {
        if item.deleted {
            list = list.child(
                div()
                    .py(px(2.0))
                    .opacity(0.6)
                    .text_size(px(subtle_fs))
                    .text_color(theme.fg_muted)
                    .child(t(lang, "chat.deleted")),
            );
            continue;
        }

        let is_superchat = item.event.kind == ChatKind::Superchat;
        let is_membership = item.event.kind == ChatKind::Membership;
        let is_highlight = item.event.hl;

        let mut row = div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .gap_2()
            .py(px(2.0));

        // CSS カスケード（`ChatList.svelte`）準拠: highlight が superchat より後に定義されているため優先
        if is_highlight {
            row = row.bg(theme.bg_highlight).rounded(px(6.0)).px(px(8.0));
        } else if is_superchat {
            row = row.bg(theme.bg_superchat).rounded(px(6.0)).px(px(8.0));
        }

        let time_str = item.formatted_time(opts.tz_offset_minutes);
        row = row.child(
            div()
                .text_size(px(time_fs))
                .text_color(theme.fg_muted)
                .flex_shrink_0()
                .child(time_str),
        );

        if opts.show_author {
            let author_el = div()
                .text_size(px(author_fs))
                .text_color(theme.accent)
                .max_w(px(base_fs * 14.0))
                .truncate()
                .flex_shrink_0();
            let author_el = match item.author.clone() {
                Some(author) => author_el.child(author),
                None => author_el.child(t(lang, "chat.anonymous")),
            };
            row = row.child(author_el);

            if opts.show_badges {
                if is_superchat {
                    if let Some(amount) = item.amount.clone() {
                        row = row.child(
                            div()
                                .bg(theme.warn)
                                .text_color(theme.on_warn)
                                .rounded(px(4.0))
                                .px(px(6.0))
                                .text_size(px(badge_fs))
                                .font_weight(FontWeight::SEMIBOLD)
                                .flex_shrink_0()
                                .child(amount),
                        );
                    }
                } else if is_membership {
                    row = row.child(
                        div()
                            .bg(theme.bg_subtle)
                            .text_color(theme.fg)
                            .rounded(px(4.0))
                            .px(px(6.0))
                            .text_size(px(badge_fs))
                            .flex_shrink_0()
                            .child(t(lang, "chat.membership")),
                    );
                }
            }
        }

        // 1 行目の残余幅が極小のとき 1 文字縦列へ潰さず 2 行目全幅へ折り返すための最小幅
        let msg_min_w = (base_fs * 6.0).min(140.0);
        row = row.child(
            div()
                .flex_1()
                .min_w(px(msg_min_w))
                .text_color(theme.fg)
                .child(item.message.clone()),
        );

        list = list.child(row);
    }

    wrap(list, cx)
}
