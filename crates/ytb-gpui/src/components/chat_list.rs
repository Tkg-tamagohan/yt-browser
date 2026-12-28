//! チャットメッセージ一覧の共有仮想描画コンポーネント（`src/lib/ChatList.svelte` 準拠）。
//!
//! 埋め込みパネル（`show_author = true`, `show_badges = true`, `fill_height = false`［非空時は高さ 320px 固定］）と
//! 独立ポップアップ窓（`show_author` は設定連動, `show_badges = false`, `fill_height = true`）で共用する。
//! メッセージ折り返しによる可変高を扱うため、GPUI の `list()`（`ListAlignment::Top` +
//! `FollowMode::Tail`）で可視範囲のみを構築する。

use gpui::{
    div, list, prelude::*, px, AnyElement, App, Entity, FollowMode, FontWeight, IntoElement,
    ListAlignment, ListState, SharedString, Window,
};
use ytb_core::model::ChatKind;

use crate::components::scrollbar::{
    wrap_scroll_fit, wrap_scroll_flex1, AutoScrollBind, ScrollablePane, ScrollbarSource,
    VerticalScrollbarView,
};
use crate::i18n::{t, Language};
use crate::logic::chat::{ChatBufferDelta, ChatItem};
use crate::theme::Theme;

/// 埋め込みパネル時のチャット一覧高さ（論理 px；空時は最大高、非空時は固定高）。
pub const CHAT_EMBEDDED_MAX_HEIGHT_PX: f32 = 320.0;

/// 可変高チャット仮想リストのオーバードロー量（論理 px）。
const CHAT_LIST_OVERDRAW_PX: f32 = 200.0;

/// `ListState` の再計測判定に使う描画スタイル署名。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatListStyleSig {
    font_size_bits: u32,
    show_author: bool,
    show_badges: bool,
    lang: Language,
}

impl ChatListStyleSig {
    pub fn from_options(opts: &ChatListOptions, lang: Language) -> Self {
        Self {
            font_size_bits: opts.font_size_px.clamp(10.0, 32.0).to_bits(),
            show_author: opts.show_author,
            show_badges: opts.show_badges,
            lang,
        }
    }
}

/// `render_chat_list` の表示オプション。
#[derive(Clone, Debug)]
pub struct ChatListOptions {
    pub id: SharedString,
    /// 投稿者名を表示するか（埋め込みは `true`、ポップアップは `chat.popup_show_author` 連動）。
    pub show_author: bool,
    /// スパチャ金額・メンバーシップバッジを表示するか（`show_author` が `true` のときのみ有効）。
    pub show_badges: bool,
    /// `true` なら flex コンテナの残り高いっぱい（ポップアップ窓）、`false` なら空時最大・非空時固定 320px（埋め込みパネル）。
    pub fill_height: bool,
    /// 本文基準フォントサイズ（px）。埋め込みパネルは 14px、ポップアップ窓は `chat.popup_font_size` 連動。
    pub font_size_px: f32,
    /// ローカルタイムゾーンオフセット（分）。
    pub tz_offset_minutes: i32,
}

/// 末尾自動追従（`ListAlignment::Top` + `FollowMode::Tail`）付きのチャット用 `ListState` を生成する。
pub fn create_chat_list_state() -> ListState {
    let state = ListState::new(0, ListAlignment::Top, px(CHAT_LIST_OVERDRAW_PX));
    state.set_follow_mode(FollowMode::Tail);
    state
}

/// `compact_chat_buffer_with_delta` の差分を `ListState` へ反映する。
///
/// 一時閉鎖中の蓄積などで既存件数がずれている場合は `reset` で再同期し、
/// `FollowMode::Tail` を維持する。
pub fn sync_chat_list_state(list_state: &ListState, delta: &ChatBufferDelta) {
    if list_state.item_count() != delta.prev_len {
        let keep_follow = list_state.is_following_tail();
        list_state.reset(delta.new_len);
        if keep_follow {
            list_state.set_follow_mode(FollowMode::Tail);
        }
        return;
    }

    for &ix in &delta.deleted_indices {
        if ix < delta.prev_len {
            list_state.remeasure_items(ix..ix + 1);
        }
    }
    if delta.appended > 0 {
        list_state.splice(delta.prev_len..delta.prev_len, delta.appended);
    }
    if delta.evicted_front > 0 {
        list_state.splice(0..delta.evicted_front, 0);
    }
}

/// `reset_chat_buffer` 後の `ListState` を初期化し、末尾追従を有効状態へ戻す。
pub fn reset_chat_list_state(list_state: &ListState) {
    list_state.reset(0);
    list_state.set_follow_mode(FollowMode::Tail);
}

/// 表示件数不整合やスタイル変更（文字サイズ・投稿者名表示・言語切替）を `ListState` へ反映する。
pub fn reconcile_chat_list_state(
    list_state: &ListState,
    item_count: usize,
    last_style_sig: &mut Option<ChatListStyleSig>,
    opts: &ChatListOptions,
    lang: Language,
) {
    if list_state.item_count() != item_count {
        let keep_follow = list_state.is_following_tail();
        list_state.reset(item_count);
        if keep_follow {
            list_state.set_follow_mode(FollowMode::Tail);
        }
    }
    let sig = ChatListStyleSig::from_options(opts, lang);
    if *last_style_sig != Some(sig) {
        if last_style_sig.is_some() {
            list_state.remeasure();
        }
        *last_style_sig = Some(sig);
    }
}

/// チャット 1 行分を描画する（埋め込み・ポップアップ共用）。
pub fn render_chat_item(
    item: &ChatItem,
    opts: &ChatListOptions,
    theme: Theme,
    lang: Language,
) -> AnyElement {
    let base_fs = opts.font_size_px.clamp(10.0, 32.0);
    let time_fs = base_fs * 0.89;
    let author_fs = base_fs * 0.91;
    let badge_fs = base_fs * 0.85;
    let subtle_fs = base_fs * 0.97;

    if item.deleted {
        return div()
            .w_full()
            .pb(px(2.0))
            .text_size(px(base_fs))
            .child(
                div()
                    .py(px(2.0))
                    .opacity(0.6)
                    .text_size(px(subtle_fs))
                    .text_color(theme.fg_muted)
                    .child(t(lang, "chat.deleted")),
            )
            .into_any_element();
    }

    let is_superchat = item.event.kind == ChatKind::Superchat;
    let is_membership = item.event.kind == ChatKind::Membership;
    let is_highlight = item.event.hl;

    let mut row = div()
        .w_full()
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

    div()
        .w_full()
        .pb(px(2.0))
        .text_size(px(base_fs))
        .child(row)
        .into_any_element()
}

/// 共有チャット一覧要素（可変高仮想 `list()`）を構築する。
#[allow(clippy::too_many_arguments)]
pub fn render_chat_list(
    item_count: usize,
    list_state: &ListState,
    scrollbar: Entity<VerticalScrollbarView>,
    pane: Entity<ScrollablePane>,
    autoscroll: Option<AutoScrollBind>,
    opts: ChatListOptions,
    theme: Theme,
    lang: Language,
    render_item: impl FnMut(usize, &mut Window, &mut App) -> AnyElement + 'static,
    cx: &mut App,
) -> impl IntoElement {
    let base_fs = opts.font_size_px.clamp(10.0, 32.0);
    let subtle_fs = base_fs * 0.97;
    let fill_height = opts.fill_height;
    let scrollbar_id = SharedString::from(format!("{}-scrollbar", opts.id));
    let source = ScrollbarSource::List(list_state.clone());

    let wrap = |content: AnyElement, cx: &mut App| {
        if fill_height {
            div()
                .flex_1()
                .min_h_0()
                .mt_2()
                .flex()
                .flex_col()
                .child(wrap_scroll_flex1(
                    content,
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
                content,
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

    if item_count == 0 {
        let mut empty = div()
            .id(opts.id)
            .flex()
            .flex_col()
            .text_size(px(subtle_fs))
            .text_color(theme.fg_muted)
            .child(t(lang, "chat.empty"));
        empty = if fill_height {
            empty.flex_1().min_h_0()
        } else {
            empty.max_h(px(CHAT_EMBEDDED_MAX_HEIGHT_PX))
        };
        return wrap(empty.into_any_element(), cx);
    }

    // `gpui 0.3.0` の `ListSizingBehavior::Infer` は `available_width = None`（`MaxContent`）で計測するため、
    // 折り返し行の高さが過小評価され `FollowMode::Tail` 初回も `overdraw`（200px）付近で頭打ちになる。
    // 既定の `ListSizingBehavior::Auto` と明示高さ（埋め込み非空時 320px）で常に実幅計測させる。
    let list_el = list(list_state.clone(), render_item)
        .w_full()
        .flex_1()
        .min_h_0();

    let container = div()
        .id(opts.id)
        .w_full()
        .flex()
        .flex_col()
        .text_size(px(base_fs))
        .child(list_el);
    let container = if fill_height {
        container.flex_1().min_h_0()
    } else {
        container.h(px(CHAT_EMBEDDED_MAX_HEIGHT_PX))
    };

    wrap(container.into_any_element(), cx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logic::chat::{
        compact_chat_buffer_with_delta, enqueue_chat_events, ChatBufferState,
    };
    use ytb_core::model::ChatEvent;

    fn sample_event(id: &str, text: &str) -> ChatEvent {
        ChatEvent {
            video_id: "vid12345678".to_string(),
            item_id: id.to_string(),
            kind: ChatKind::Text,
            posted_at_usec: 1_700_000_000_000_000,
            author_channel_id: None,
            author_name: Some("Alice".to_string()),
            message: text.to_string(),
            amount_display: None,
            ng: false,
            hl: false,
            video_offset_ms: None,
        }
    }

    /// CHAT-VL-01: `ListState` は `ListAlignment::Top` + `FollowMode::Tail` で初期化され、
    /// バッファ増分・削除・上限切り落とし・リセット・スタイル変更再同期に一貫して追従する。
    #[test]
    fn chat_vl_01_list_state_syncs_delta_eviction_reset_and_style_sig() {
        let state = create_chat_list_state();
        assert_eq!(state.item_count(), 0);
        assert!(state.is_following_tail());

        let mut buf = ChatBufferState::new();
        assert!(enqueue_chat_events(
            &mut buf,
            &[
                sample_event("1", "first"),
                sample_event("2", "second"),
                sample_event("3", "third"),
            ],
        ));
        let d1 = compact_chat_buffer_with_delta(&mut buf, 3);
        assert_eq!(d1.prev_len, 0);
        assert_eq!(d1.appended, 3);
        assert_eq!(d1.evicted_front, 0);
        assert_eq!(d1.new_len, 3);
        sync_chat_list_state(&state, &d1);
        assert_eq!(state.item_count(), 3);
        assert!(state.is_following_tail());

        // cap 超過（先頭 2 件切り落とし）＋既存行削除を同時反映
        let del = ChatEvent {
            kind: ChatKind::Deleted,
            item_id: "del:2".to_string(),
            message: "2".to_string(),
            ..sample_event("2", "")
        };
        assert!(enqueue_chat_events(
            &mut buf,
            &[del, sample_event("4", "fourth"), sample_event("5", "fifth"),],
        ));
        let d2 = compact_chat_buffer_with_delta(&mut buf, 3);
        assert_eq!(d2.prev_len, 3);
        assert_eq!(d2.deleted_indices, vec![1]);
        assert_eq!(d2.appended, 2);
        assert_eq!(d2.evicted_front, 2);
        assert_eq!(d2.new_len, 3);
        sync_chat_list_state(&state, &d2);
        assert_eq!(state.item_count(), 3);
        assert!(state.is_following_tail());

        // ユーザー手動スクロールで追従を一時停止した後、不整合 reset でも追従を勝手に復活させない
        state.pause_following_tail();
        assert!(!state.is_following_tail());
        let mut sig = None;
        let opts = ChatListOptions {
            id: SharedString::new_static("test-chat"),
            show_author: true,
            show_badges: true,
            fill_height: false,
            font_size_px: 14.0,
            tz_offset_minutes: 0,
        };
        reconcile_chat_list_state(&state, 5, &mut sig, &opts, Language::Ja);
        assert_eq!(state.item_count(), 5);
        assert!(!state.is_following_tail());
        assert!(sig.is_some());

        // スタイル変更（フォントサイズ変更）時は sig が更新される
        let opts_big = ChatListOptions {
            font_size_px: 20.0,
            ..opts
        };
        let prev_sig = sig;
        reconcile_chat_list_state(&state, 5, &mut sig, &opts_big, Language::Ja);
        assert_ne!(sig, prev_sig);

        // リセット時は 0 件に戻り、Tail 追従が再有効化される
        reset_chat_list_state(&state);
        assert_eq!(state.item_count(), 0);
        assert!(state.is_following_tail());

        // 初回バーストで cap を超える場合（prev_len=0, appended=5, evicted_front=2, new_len=3）
        let mut burst_buf = ChatBufferState::new();
        assert!(enqueue_chat_events(
            &mut burst_buf,
            &[
                sample_event("b1", "1"),
                sample_event("b2", "2"),
                sample_event("b3", "3"),
                sample_event("b4", "4"),
                sample_event("b5", "5"),
            ],
        ));
        let d_burst = compact_chat_buffer_with_delta(&mut burst_buf, 3);
        assert_eq!(d_burst.prev_len, 0);
        assert_eq!(d_burst.appended, 5);
        assert_eq!(d_burst.evicted_front, 2);
        assert_eq!(d_burst.new_len, 3);
        sync_chat_list_state(&state, &d_burst);
        assert_eq!(state.item_count(), 3);
        assert!(state.is_following_tail());

        // 追加・切り落とし無しで削除のみが到達する場合
        let del_only = ChatEvent {
            kind: ChatKind::Deleted,
            item_id: "del:b4".to_string(),
            message: "b4".to_string(),
            ..sample_event("b4", "")
        };
        assert!(enqueue_chat_events(&mut burst_buf, &[del_only]));
        let d_del = compact_chat_buffer_with_delta(&mut burst_buf, 3);
        assert_eq!(d_del.prev_len, 3);
        assert_eq!(d_del.deleted_indices, vec![1]);
        assert_eq!(d_del.appended, 0);
        assert_eq!(d_del.evicted_front, 0);
        assert_eq!(d_del.new_len, 3);
        sync_chat_list_state(&state, &d_del);
        assert_eq!(state.item_count(), 3);
        assert!(state.is_following_tail());
    }
}
