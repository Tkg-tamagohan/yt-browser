//! `/feed` 画面の仮想リスト行描画と共通 UI 部品ヘルパー。

use std::collections::HashSet;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    div, prelude::*, px, AnyElement, App, ClickEvent, FontWeight, IntoElement, SharedString, Window,
};
use ytb_core::model::{Category, FeedItem};

use crate::components::button::{button, ButtonVariant};
use crate::components::dropdown::dropdown_trigger_button;
use crate::components::video_actions::{
    video_actions_with_uid, VideoActionsCallbacks, VideoActionsProps,
};
use crate::components::video_row::{
    video_row_with_uid, ActionsPlacement, ThumbResolve, ThumbSize, VideoRowProps, VideoRowSlots,
};
use crate::i18n::{t, t_fmt, Language};
use crate::logic::feed::{broadcast_display_of, BroadcastBadge, BroadcastTimeKind};
use crate::theme::Theme;

use super::layout::FeedDropdownKind;
use super::state::{FeedPageState, FeedRowDisplay};
use super::{FeedChannelCb, FeedClickCb, FeedDropdownToggleCb, FeedRowCallbacks, FeedRowRenderCtx};

/// 指定チャンネルのブロック処理が飛行中か（`feed-block` チップを無効化すべきか）を判定する。
pub(super) fn feed_block_disabled(block_in_flight: &HashSet<String>, channel_id: &str) -> bool {
    block_in_flight.contains(channel_id)
}

/// 現在時刻（UTC epoch ms）を返す。
pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// カテゴリ選択肢の表示ラベルを解決する。
pub(super) fn category_label(
    cat_id: Option<i64>,
    include_all_option: bool,
    categories: &[Category],
    lang: Language,
) -> SharedString {
    match cat_id {
        None => {
            if include_all_option {
                SharedString::new_static(t(lang, "feed.filters.all"))
            } else {
                SharedString::new_static(t(lang, "feed.category.none"))
            }
        }
        Some(0) if include_all_option => SharedString::new_static(t(lang, "feed.category.none")),
        Some(id) => categories
            .iter()
            .find(|c| c.id == id)
            .map(|c| SharedString::from(c.name.clone()))
            .unwrap_or_else(|| SharedString::new_static(t(lang, "feed.category.none"))),
    }
}

/// 共通ドロップダウントリガーへ `/feed` の種別をバインドする薄いアダプタ。
pub(super) fn feed_dropdown_trigger(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    open: bool,
    max_label_width: Option<f32>,
    theme: Theme,
    kind: FeedDropdownKind,
    on_toggle: FeedDropdownToggleCb,
) -> impl IntoElement {
    dropdown_trigger_button(
        id,
        label,
        open,
        max_label_width,
        theme,
        move |x, y, win, cx| {
            on_toggle(kind.clone(), x, y, win, cx);
        },
    )
}

/// `video_actions` と同じ高さ（22px）に揃えたフィード行専用コンパクトボタン。
fn feed_action_chip(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    danger: bool,
    disabled: bool,
    theme: Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (bg, border, fg) = if danger {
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
        .child(label);
    if disabled {
        chip = chip.opacity(0.45);
    } else {
        chip = chip
            .hover(move |s| {
                if danger {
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

/// フィード動画行 1 件を描画する（仮想リスト・グループモード共用）。
pub fn render_feed_row(
    item: &FeedItem,
    display: &FeedRowDisplay,
    ctx: &FeedRowRenderCtx<'_>,
    callbacks: &FeedRowCallbacks,
    actions_placement: ActionsPlacement,
    fixed_height: Option<f32>,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let row_uid = display.row_uid;
    let vid: &str = display.video_id.as_ref();
    let faved = ctx.state.video_actions.is_faved(vid);
    let watch_later = ctx.state.video_actions.is_watch_later(vid);
    let waiting = ctx.waiting_ids.contains(vid);
    let menu_open_here = ctx.active_menu_trigger_key == Some(display.trigger_key.as_ref());
    let selected = ctx.selected_video_id == Some(vid);

    let thumb = match ctx
        .thumbs
        .resolve(ctx.image_cache, vid, item.thumbnail_url.as_deref())
    {
        ThumbResolve::Ready(img) => Some(img),
        _ => None,
    };

    // 放送バッジ・チャンネル名・時刻表示（VOD/アーカイブは事前キャッシュ、Live/Upcoming のみ軽量再計算）
    let mut sub_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_nowrap()
        .overflow_hidden()
        .gap_1p5()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted);

    if display.is_live_or_upcoming {
        let disp = broadcast_display_of(item, ctx.now_ms, ctx.tz_offset_minutes);
        if let Some(badge) = disp.badge {
            let (badge_bg, badge_fg, badge_text) = match badge {
                BroadcastBadge::Live => (
                    theme.live_badge_bg,
                    theme.live_badge_fg,
                    SharedString::new_static(t(lang, "feed.badge.live")),
                ),
                BroadcastBadge::Upcoming => (
                    theme.warn,
                    theme.on_warn,
                    SharedString::new_static(t(lang, "feed.badge.upcoming")),
                ),
            };
            sub_row = sub_row.child(
                div()
                    .flex_shrink_0()
                    .px_1p5()
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(badge_bg)
                    .text_color(badge_fg)
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .line_height(px(14.0))
                    .child(badge_text),
            );
        }

        sub_row = sub_row.child(
            div()
                .min_w_0()
                .truncate()
                .child(display.channel_name.clone()),
        );

        let time_text: Option<std::borrow::Cow<'static, str>> = match disp.time_kind {
            BroadcastTimeKind::Started => Some(std::borrow::Cow::Owned(t_fmt(
                lang,
                "feed.broadcast.startedAt",
                &[("time", &disp.formatted_time)],
            ))),
            BroadcastTimeKind::Scheduled => Some(std::borrow::Cow::Owned(t_fmt(
                lang,
                "feed.broadcast.scheduledAt",
                &[("time", &disp.formatted_time)],
            ))),
            BroadcastTimeKind::ScheduledUnknown => Some(std::borrow::Cow::Borrowed(t(
                lang,
                "feed.broadcast.scheduledUnknown",
            ))),
            BroadcastTimeKind::Published => Some(std::borrow::Cow::Owned(disp.formatted_time)),
            BroadcastTimeKind::None => None,
        };
        if let Some(ts) = time_text {
            sub_row = sub_row.child(div().flex_shrink_0().child(format!("· {ts}")));
        }
    } else {
        sub_row = sub_row.child(
            div()
                .min_w_0()
                .truncate()
                .child(display.channel_name.clone()),
        );
        if let Some(dot_ts) = display.vod_dot_time(item, ctx.tz_offset_minutes) {
            sub_row = sub_row.child(div().flex_shrink_0().child(dot_ts));
        }
    }

    // アクション行: 個別既読（未読のみ）＋ブロック＋VideoActions（livewait = true）
    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    if !item.is_read {
        let read_disabled = ctx.state.mark_read_in_flight.contains(vid);
        let on_read = Rc::clone(&callbacks.on_mark_read);
        let vid_read = display.video_id.clone();
        actions_row = actions_row.child(feed_action_chip(
            ("feed-read", row_uid),
            t(lang, "feed.items.markRead"),
            false,
            read_disabled,
            theme,
            move |_, win, cx| on_read(vid_read.to_string(), win, cx),
        ));
    }

    let on_block = Rc::clone(&callbacks.on_block);
    let block_ch_id = display.channel_id.clone();
    let block_ch_title = display.channel_name.clone();
    let block_disabled = feed_block_disabled(ctx.block_in_flight, &display.channel_id);
    actions_row = actions_row.child(feed_action_chip(
        ("feed-block", row_uid),
        t(lang, "search.block"),
        true,
        block_disabled,
        theme,
        move |_, win, cx| on_block(block_ch_id.to_string(), block_ch_title.to_string(), win, cx),
    ));

    let on_fav = Rc::clone(&callbacks.on_toggle_fav);
    let vref_fav = Rc::clone(&display.video_ref);
    let on_pl = Rc::clone(&callbacks.on_toggle_playlist_menu);
    let vref_pl = Rc::clone(&display.video_ref);
    let tk_pl = display.trigger_key.clone();
    let on_wl = Rc::clone(&callbacks.on_toggle_watch_later);
    let vref_wl = Rc::clone(&display.video_ref);
    let on_qadd = Rc::clone(&callbacks.on_queue_add);
    let vref_qadd = Rc::clone(&display.video_ref);
    let on_qnext = Rc::clone(&callbacks.on_queue_play_next);
    let vref_qnext = Rc::clone(&display.video_ref);
    let on_lw = Rc::clone(&callbacks.on_toggle_live_wait);
    let vref_lw = Rc::clone(&display.video_ref);

    actions_row = actions_row.child(video_actions_with_uid(
        VideoActionsProps {
            id_prefix: SharedString::new_static(""),
            faved,
            watch_later,
            livewait: true,
            waiting,
            menu_open_here,
            theme,
            lang,
        },
        Some(row_uid),
        VideoActionsCallbacks {
            on_toggle_fav: Box::new(move |_, win, cx| on_fav((*vref_fav).clone(), faved, win, cx)),
            on_toggle_playlist_menu: Box::new(move |x, y, win, cx| {
                on_pl(tk_pl.to_string(), (*vref_pl).clone(), x, y, win, cx);
            }),
            on_toggle_watch_later: Box::new(move |_, win, cx| {
                on_wl((*vref_wl).clone(), watch_later, win, cx);
            }),
            on_queue_add: Box::new(move |_, win, cx| on_qadd((*vref_qadd).clone(), win, cx)),
            on_queue_play_next: Box::new(move |_, win, cx| {
                on_qnext((*vref_qnext).clone(), win, cx)
            }),
            on_toggle_live_wait: Some(Box::new(move |_, win, cx| {
                on_lw((*vref_lw).clone(), waiting, win, cx);
            })),
        },
    ));

    let on_play = Rc::clone(&callbacks.on_play);
    let play_item = Rc::clone(&display.item_rc);
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let vref_ctx = Rc::clone(&display.video_ref);
    let on_hover_row = (!matches!(item.broadcast_state.as_deref(), Some("live" | "upcoming")))
        .then(|| {
            let on_hover = Rc::clone(&callbacks.on_hover);
            let vid_hover = item.video_id.clone();
            Box::new(move |hovered: &bool, win: &mut Window, cx: &mut App| {
                on_hover(vid_hover.clone(), *hovered, win, cx);
            }) as crate::components::video_row::RowHoverCallback
        });

    let row = video_row_with_uid(
        VideoRowProps {
            id: ("feed-row", row_uid).into(),
            title: display.title.clone(),
            thumb,
            thumb_size: ThumbSize::Sm,
            dimmed: item.is_read,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            service_badge: crate::components::video_row::service_badge_for_video_id(
                &item.video_id,
                lang,
            ),
            metrics: ctx.metrics,
            theme,
        },
        Some(row_uid),
        VideoRowSlots {
            leading: None,
            sub: sub_row.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play((*play_item).clone(), win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref_ctx).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
            on_hover: on_hover_row,
        },
    );

    if let Some(h) = fixed_height {
        div()
            .h(px(h))
            .w_full()
            .overflow_hidden()
            .border_b_1()
            .border_color(theme.border_row)
            .child(row)
            .into_any_element()
    } else {
        row.into_any_element()
    }
}

/// 仮想リスト内のチャンネル別見出し行を描画する（グループ表示モード用）。
pub fn render_feed_channel_header_row(
    idx: usize,
    title: &str,
    count: usize,
    fixed_height: f32,
    theme: Theme,
) -> AnyElement {
    div()
        .id(("feed-chan-group-hdr", idx))
        .h(px(fixed_height))
        .w_full()
        .px_2()
        .pb_2()
        .flex()
        .items_end()
        .child(
            div()
                .w_full()
                .pb_1p5()
                .border_b_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_strong)
                        .truncate()
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .px_1p5()
                        .py(px(1.0))
                        .rounded(px(999.0))
                        .bg(theme.bg_inset)
                        .border_1()
                        .border_color(theme.border)
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(count.to_string()),
                ),
        )
        .into_any_element()
}

/// 仮想リスト末尾の「さらに読み込む」行を描画する。
pub fn render_feed_load_more_row(
    loading_more: bool,
    disabled: bool,
    fixed_height: f32,
    theme: Theme,
    lang: Language,
    on_load_more: FeedClickCb,
) -> AnyElement {
    let label = if loading_more {
        SharedString::new_static(t(lang, "common.loading"))
    } else {
        SharedString::new_static(t(lang, "feed.items.loadMore"))
    };
    div()
        .h(px(fixed_height))
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .child(button(
            "feed-load-more-vlist",
            label,
            ButtonVariant::Default,
            loading_more || disabled,
            theme,
            move |_, win, cx| on_load_more(win, cx),
        ))
        .into_any_element()
}

/// 購読チャンネル仮想リストの 1 行分（固定行高）を描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_feed_channel_row(
    state: &FeedPageState,
    ch_idx: usize,
    row_height: f32,
    ch_row_stacked: bool,
    open_dd: Option<&FeedDropdownKind>,
    theme: Theme,
    lang: Language,
    on_toggle_dropdown: FeedDropdownToggleCb,
    on_select_channel_feed: FeedChannelCb,
    on_unsubscribe: FeedChannelCb,
) -> AnyElement {
    let Some(ch_disp) = state.channel_displays.get(ch_idx) else {
        return div().w_full().h(px(row_height)).into_any_element();
    };
    let ch = ch_disp.channel.as_ref();
    let ch_uid = ch_disp.row_uid;
    let is_active = state
        .filter_channel
        .as_ref()
        .is_some_and(|fc| fc.channel_id == ch.channel_id);
    let ch_cat_label = category_label(ch.category_id, false, &state.categories, lang);
    let unsub_disabled = state.unsubscribe_in_flight.contains(&ch.channel_id);

    let ch_for_sel = Rc::clone(&ch_disp.channel);
    let ch_for_unsub = Rc::clone(&ch_disp.channel);
    let ch_dd_open = open_dd == Some(&ch_disp.dd_kind);

    let mut title_btn = div()
        .id(("feed-ch-title", ch_uid))
        .min_w_0()
        .truncate()
        .text_xs()
        .cursor_pointer()
        .text_color(if is_active {
            theme.accent_bright
        } else {
            theme.fg
        })
        .hover(move |s| s.text_color(theme.accent_bright))
        .on_click(move |_, win, cx| on_select_channel_feed((*ch_for_sel).clone(), win, cx))
        .child(ch_disp.title.clone());
    if ch_row_stacked {
        title_btn = title_btn.w_full();
    } else {
        title_btn = title_btn.flex_1();
    }
    if is_active {
        title_btn = title_btn.font_weight(FontWeight::SEMIBOLD);
    }

    let cat_trigger = feed_dropdown_trigger(
        ("feed-ch-cat", ch_uid),
        ch_cat_label,
        ch_dd_open,
        Some(96.0),
        theme,
        ch_disp.dd_kind.clone(),
        on_toggle_dropdown,
    );
    let unsub_btn = button(
        ("feed-ch-unsub", ch_uid),
        SharedString::new_static(t(lang, "feed.unsubscribe")),
        ButtonVariant::Danger,
        unsub_disabled,
        theme,
        move |_, win, cx| on_unsubscribe((*ch_for_unsub).clone(), win, cx),
    )
    .flex_shrink_0();

    // 右端スクロールバーの 10px ヒット帯と購読解除ボタンの物理干渉を避け、固定行高内へ収める
    let row = if ch_row_stacked {
        div()
            .id(("feed-ch-row", ch_uid))
            .w_full()
            .h(px(row_height))
            .pr(px(10.0))
            .overflow_hidden()
            .min_w_0()
            .py_1p5()
            .border_t_1()
            .border_color(theme.border_row)
            .flex()
            .flex_col()
            .justify_center()
            .gap_1()
            .child(title_btn)
            .child(
                div()
                    .flex()
                    .flex_nowrap()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(cat_trigger)
                    .child(unsub_btn),
            )
    } else {
        div()
            .id(("feed-ch-row", ch_uid))
            .w_full()
            .h(px(row_height))
            .pr(px(10.0))
            .overflow_hidden()
            .min_w_0()
            .py_1p5()
            .border_t_1()
            .border_color(theme.border_row)
            .flex()
            .items_center()
            .gap_1p5()
            .child(title_btn)
            .child(cat_trigger)
            .child(unsub_btn)
    };
    row.into_any_element()
}
