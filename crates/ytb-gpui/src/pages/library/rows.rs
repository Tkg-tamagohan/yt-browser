//! ライブラリ画面 `/library` の動画行描画（履歴・お気に入り・あとで見る・横断検索・共通行補助）。

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{div, prelude::*, px, AnyElement, IntoElement, SharedString};
use ytb_core::model::{FavoriteEntry, LibrarySearchItem, VideoRef, WatchHistory, WatchLaterEntry};

use crate::components::video_actions::{
    compact_action_chip, video_actions, VideoActionsCallbacks, VideoActionsProps,
};
use crate::components::video_row::{
    video_row, ActionsPlacement, ThumbResolve, ThumbSize, ThumbnailTracker, VideoRowProps,
    VideoRowSlots,
};
use crate::i18n::{t, t_fmt, Language};
use crate::image_cache::ImageCache;
use crate::logic::feed::fmt_published_date_time;
use crate::logic::library::{
    can_play_from_start, format_history_progress, library_source_label_key, sort_library_sources,
    video_ref_from_favorite, video_ref_from_history, video_ref_from_library_search,
    video_ref_from_watch_later,
};
use crate::theme::{DensityMetrics, Theme};

use super::{LibraryClickCb, LibraryPageState, LibraryRowCallbacks};

/// 動画行描画時に参照する読み取り専用コンテキスト。
pub struct LibraryRowRenderCtx<'a> {
    pub state: &'a LibraryPageState,
    pub image_cache: &'a ImageCache,
    pub thumbs: &'a ThumbnailTracker,
    pub fav_in_flight: &'a HashSet<String>,
    pub watch_later_in_flight: &'a HashSet<String>,
    pub active_menu_trigger_key: Option<&'a str>,
    pub selected_video_id: Option<&'a str>,
    pub tz_offset_minutes: i32,
    pub metrics: DensityMetrics,
    pub theme: Theme,
    pub lang: Language,
}

pub(super) fn resolve_thumb_image(
    ctx: &LibraryRowRenderCtx<'_>,
    video_id: &str,
    thumb_url: Option<&str>,
) -> Option<std::sync::Arc<gpui::RenderImage>> {
    match ctx.thumbs.resolve(ctx.image_cache, video_id, thumb_url) {
        ThumbResolve::Ready(img) => Some(img),
        _ => None,
    }
}

fn build_video_actions_element(
    id_prefix: SharedString,
    trigger_key: String,
    vref: Rc<VideoRef>,
    faved: bool,
    watch_later: bool,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryRowCallbacks,
) -> impl IntoElement {
    let menu_open_here = ctx.active_menu_trigger_key == Some(trigger_key.as_str());
    let on_fav = Rc::clone(&callbacks.on_toggle_fav);
    let vref_fav = Rc::clone(&vref);
    let on_pl = Rc::clone(&callbacks.on_toggle_playlist_menu);
    let vref_pl = Rc::clone(&vref);
    let on_wl = Rc::clone(&callbacks.on_toggle_watch_later);
    let vref_wl = Rc::clone(&vref);
    let on_qadd = Rc::clone(&callbacks.on_queue_add);
    let vref_qadd = Rc::clone(&vref);
    let on_qnext = Rc::clone(&callbacks.on_queue_play_next);
    let vref_qnext = vref;

    video_actions(
        VideoActionsProps {
            id_prefix,
            faved,
            watch_later,
            livewait: false,
            waiting: false,
            menu_open_here,
            theme: ctx.theme,
            lang: ctx.lang,
        },
        VideoActionsCallbacks {
            on_toggle_fav: Box::new(move |_, win, cx| on_fav((*vref_fav).clone(), faved, win, cx)),
            on_toggle_playlist_menu: Box::new(move |x, y, win, cx| {
                on_pl(trigger_key.clone(), (*vref_pl).clone(), x, y, win, cx);
            }),
            on_toggle_watch_later: Box::new(move |_, win, cx| {
                on_wl((*vref_wl).clone(), watch_later, win, cx);
            }),
            on_queue_add: Box::new(move |_, win, cx| on_qadd((*vref_qadd).clone(), win, cx)),
            on_queue_play_next: Box::new(move |_, win, cx| {
                on_qnext((*vref_qnext).clone(), win, cx)
            }),
            on_toggle_live_wait: None,
        },
    )
}

pub(super) fn wrap_fixed_row(
    row: AnyElement,
    fixed_height: Option<f32>,
    theme: Theme,
) -> AnyElement {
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
        row
    }
}

/// 視聴履歴タブの 1 行を描画する（`LibraryHistory.svelte` 準拠）。
pub fn render_library_history_row(
    idx: usize,
    item: &WatchHistory,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vid = item.video_id.clone();
    let vref = Rc::new(video_ref_from_history(item));
    let faved = ctx.state.session.video_actions.fav_ids.contains(&vid);
    let watch_later = ctx
        .state
        .session
        .video_actions
        .watch_later_ids
        .contains(&vid);
    // インデックス非依存の trigger_key（削除や追記でずれない）
    let trigger_key = format!("lib-hist-{vid}");
    let selected = ctx.selected_video_id == Some(vid.as_str());
    let thumb = resolve_thumb_image(ctx, &vid, None);

    // 補足行: チャンネル名・進捗表示・最終視聴日時
    let mut parts: Vec<String> = Vec::new();
    if let Some(ch) = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(ch.to_string());
    }
    if let Some(prog) = format_history_progress(lang, item) {
        parts.push(prog);
    }
    if !item.last_watched_at.is_empty() {
        let formatted = fmt_published_date_time(Some(&item.last_watched_at), ctx.tz_offset_minutes);
        if !formatted.is_empty() {
            parts.push(t_fmt(
                lang,
                "library.history.lastWatched",
                &[("at", &formatted)],
            ));
        }
    }
    let sub_el = div()
        .w_full()
        .min_w_0()
        .truncate()
        .whitespace_nowrap()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted)
        .child(parts.join(" · "));

    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_resume = Rc::clone(&callbacks.on_play);
    let vid_play = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-hist-play-{idx}-{vid}")),
        t(lang, "library.play"),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play_resume(vid_play.clone(), true, win, cx),
    ));

    if can_play_from_start(item) {
        let on_play_start = Rc::clone(&callbacks.on_play);
        let vid_start = vid.clone();
        actions_row = actions_row.child(compact_action_chip(
            SharedString::from(format!("lib-hist-start-{idx}-{vid}")),
            t(lang, "library.playFromStart"),
            false,
            false,
            false,
            theme,
            move |_, win, cx| on_play_start(vid_start.clone(), false, win, cx),
        ));
    }

    let remove_disabled = ctx.state.session.history_in_flight.contains(&vid);
    let on_remove = Rc::clone(&callbacks.on_remove_history);
    let vid_rm = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-hist-rm-{idx}-{vid}")),
        t(lang, "library.remove"),
        false,
        true,
        remove_disabled,
        theme,
        move |_, win, cx| on_remove(vid_rm.clone(), win, cx),
    ));

    actions_row = actions_row.child(build_video_actions_element(
        SharedString::from(format!("lib-hist-va-{idx}-{vid}")),
        trigger_key,
        Rc::clone(&vref),
        faved,
        watch_later,
        ctx,
        callbacks,
    ));

    let on_play_title = Rc::clone(&callbacks.on_play);
    let vid_title = vid.clone();
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let title = if item.title.is_empty() {
        vid.clone()
    } else {
        item.title.clone()
    };

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("lib-hist-row-{idx}-{vid}")).into(),
            title: SharedString::from(title),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            service_badge: crate::components::video_row::service_badge_for_video_id(&vid, lang),
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: None,
            sub: sub_el.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_title(vid_title.clone(), true, win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
            on_hover: {
                let on_hover_cb = Rc::clone(&callbacks.on_hover);
                let vid_hover = vid.clone();
                Some(Box::new(move |hovered, win, cx| {
                    on_hover_cb(vid_hover.clone(), *hovered, win, cx);
                }))
            },
        },
    )
    .into_any_element();

    wrap_fixed_row(row, fixed_height, theme)
}

/// お気に入りタブの 1 行を描画する（`LibraryFavorites.svelte` 準拠）。
pub fn render_library_favorite_row(
    idx: usize,
    item: &FavoriteEntry,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vid = item.video_id.clone();
    let vref = Rc::new(video_ref_from_favorite(item));
    let watch_later = ctx
        .state
        .session
        .video_actions
        .watch_later_ids
        .contains(&vid);
    let trigger_key = format!("lib-fav-{vid}");
    let selected = ctx.selected_video_id == Some(vid.as_str());
    let thumb = resolve_thumb_image(ctx, &vid, item.thumbnail_url.as_deref());

    let mut parts: Vec<String> = Vec::new();
    if let Some(ch) = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(ch.to_string());
    }
    if !item.added_at.is_empty() {
        let formatted = fmt_published_date_time(Some(&item.added_at), ctx.tz_offset_minutes);
        if !formatted.is_empty() {
            parts.push(formatted);
        }
    }
    let sub_el = div()
        .w_full()
        .min_w_0()
        .truncate()
        .whitespace_nowrap()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted)
        .child(parts.join(" · "));

    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_btn = Rc::clone(&callbacks.on_play);
    let vid_play = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-fav-play-{idx}-{vid}")),
        t(lang, "library.play"),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play_btn(vid_play.clone(), true, win, cx),
    ));

    let rm_disabled = ctx.fav_in_flight.contains(&vid);
    let on_remove = Rc::clone(&callbacks.on_remove_favorite);
    let vid_rm = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-fav-rm-{idx}-{vid}")),
        t(lang, "library.favorite.remove"),
        false,
        true,
        rm_disabled,
        theme,
        move |_, win, cx| on_remove(vid_rm.clone(), win, cx),
    ));

    actions_row = actions_row.child(build_video_actions_element(
        SharedString::from(format!("lib-fav-va-{idx}-{vid}")),
        trigger_key,
        Rc::clone(&vref),
        true,
        watch_later,
        ctx,
        callbacks,
    ));

    let on_play_title = Rc::clone(&callbacks.on_play);
    let vid_title = vid.clone();
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let title = if item.title.is_empty() {
        vid.clone()
    } else {
        item.title.clone()
    };

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("lib-fav-row-{idx}-{vid}")).into(),
            title: SharedString::from(title),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            service_badge: crate::components::video_row::service_badge_for_video_id(&vid, lang),
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: None,
            sub: sub_el.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_title(vid_title.clone(), true, win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
            on_hover: {
                let on_hover_cb = Rc::clone(&callbacks.on_hover);
                let vid_hover = vid.clone();
                Some(Box::new(move |hovered, win, cx| {
                    on_hover_cb(vid_hover.clone(), *hovered, win, cx);
                }))
            },
        },
    )
    .into_any_element();

    wrap_fixed_row(row, fixed_height, theme)
}

/// あとで見るタブの 1 行を描画する（`LibraryWatchLater.svelte` 準拠）。
pub fn render_library_watch_later_row(
    idx: usize,
    item: &WatchLaterEntry,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vid = item.video_id.clone();
    let vref = Rc::new(video_ref_from_watch_later(item));
    let faved = ctx.state.session.video_actions.fav_ids.contains(&vid);
    let trigger_key = format!("lib-wl-{vid}");
    let selected = ctx.selected_video_id == Some(vid.as_str());
    let thumb = resolve_thumb_image(ctx, &vid, item.thumbnail_url.as_deref());

    let mut parts: Vec<String> = Vec::new();
    if let Some(ch) = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(ch.to_string());
    }
    if !item.added_at.is_empty() {
        let formatted = fmt_published_date_time(Some(&item.added_at), ctx.tz_offset_minutes);
        if !formatted.is_empty() {
            parts.push(formatted);
        }
    }
    let sub_el = div()
        .w_full()
        .min_w_0()
        .truncate()
        .whitespace_nowrap()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted)
        .child(parts.join(" · "));

    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_btn = Rc::clone(&callbacks.on_play);
    let vid_play = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-wl-play-{idx}-{vid}")),
        t(lang, "library.play"),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play_btn(vid_play.clone(), true, win, cx),
    ));

    let rm_disabled = ctx.watch_later_in_flight.contains(&vid);
    let on_remove = Rc::clone(&callbacks.on_remove_watch_later);
    let vid_rm = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-wl-rm-{idx}-{vid}")),
        t(lang, "library.watchLater.remove"),
        false,
        true,
        rm_disabled,
        theme,
        move |_, win, cx| on_remove(vid_rm.clone(), win, cx),
    ));

    actions_row = actions_row.child(build_video_actions_element(
        SharedString::from(format!("lib-wl-va-{idx}-{vid}")),
        trigger_key,
        Rc::clone(&vref),
        faved,
        true,
        ctx,
        callbacks,
    ));

    let on_play_title = Rc::clone(&callbacks.on_play);
    let vid_title = vid.clone();
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let title = if item.title.is_empty() {
        vid.clone()
    } else {
        item.title.clone()
    };

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("lib-wl-row-{idx}-{vid}")).into(),
            title: SharedString::from(title),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            service_badge: crate::components::video_row::service_badge_for_video_id(&vid, lang),
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: None,
            sub: sub_el.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_title(vid_title.clone(), true, win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
            on_hover: {
                let on_hover_cb = Rc::clone(&callbacks.on_hover);
                let vid_hover = vid.clone();
                Some(Box::new(move |hovered, win, cx| {
                    on_hover_cb(vid_hover.clone(), *hovered, win, cx);
                }))
            },
        },
    )
    .into_any_element();

    wrap_fixed_row(row, fixed_height, theme)
}

/// 横断検索タブの 1 行を描画する（`LibrarySearch.svelte` 準拠）。
pub fn render_library_search_row(
    idx: usize,
    item: &LibrarySearchItem,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vid = item.video_id.clone();
    let vref = Rc::new(video_ref_from_library_search(item));
    let faved = ctx.state.session.video_actions.fav_ids.contains(&vid);
    let watch_later = ctx
        .state
        .session
        .video_actions
        .watch_later_ids
        .contains(&vid);
    let trigger_key = format!("lib-search-{vid}");
    let selected = ctx.selected_video_id == Some(vid.as_str());
    let thumb = resolve_thumb_image(ctx, &vid, item.thumbnail_url.as_deref());

    // 補足行: 正準順の区分バッジ + チャンネル名
    let mut sub_row = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap_1();
    for src in sort_library_sources(&item.sources) {
        sub_row = sub_row.child(
            div()
                .flex_shrink_0()
                .px_1p5()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .line_height(px(16.0))
                .text_color(theme.accent)
                .whitespace_nowrap()
                .child(t(lang, library_source_label_key(src)).to_string()),
        );
    }
    if let Some(ch) = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sub_row = sub_row.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .whitespace_nowrap()
                .text_xs()
                .line_height(px(16.0))
                .text_color(theme.fg_muted)
                .child(ch.to_string()),
        );
    }

    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_btn = Rc::clone(&callbacks.on_play);
    let vid_play = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-search-play-{idx}-{vid}")),
        t(lang, "library.play"),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play_btn(vid_play.clone(), true, win, cx),
    ));

    actions_row = actions_row.child(build_video_actions_element(
        SharedString::from(format!("lib-search-va-{idx}-{vid}")),
        trigger_key,
        Rc::clone(&vref),
        faved,
        watch_later,
        ctx,
        callbacks,
    ));

    let on_play_title = Rc::clone(&callbacks.on_play);
    let vid_title = vid.clone();
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let title = if item.title.is_empty() {
        vid.clone()
    } else {
        item.title.clone()
    };

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("lib-search-row-{idx}-{vid}")).into(),
            title: SharedString::from(title),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            service_badge: crate::components::video_row::service_badge_for_video_id(&vid, lang),
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: None,
            sub: sub_row.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_title(vid_title.clone(), true, win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
            on_hover: {
                let on_hover_cb = Rc::clone(&callbacks.on_hover);
                let vid_hover = vid.clone();
                Some(Box::new(move |hovered, win, cx| {
                    on_hover_cb(vid_hover.clone(), *hovered, win, cx);
                }))
            },
        },
    )
    .into_any_element();

    wrap_fixed_row(row, fixed_height, theme)
}

/// 履歴仮想リスト末尾の「さらに読み込む」行を描画する。
pub fn render_library_history_load_more_row(
    loading_more: bool,
    row_height: f32,
    theme: Theme,
    lang: Language,
    on_load_more: LibraryClickCb,
) -> AnyElement {
    let label = if loading_more {
        t(lang, "common.loading")
    } else {
        t(lang, "library.history.loadMore")
    };
    div()
        .h(px(row_height))
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .child(compact_action_chip(
            SharedString::from("lib-hist-load-more"),
            label,
            false,
            false,
            loading_more,
            theme,
            move |_, win, cx| on_load_more(win, cx),
        ))
        .into_any_element()
}
