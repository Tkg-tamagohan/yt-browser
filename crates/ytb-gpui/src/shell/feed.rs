//! 購読フィード画面 `/feed` 非同期ハンドラ・コールバック配線・描画・M6 ベンチマーク制御。

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{prelude::*, px, Context, IntoElement, Window};
use ytb_core::model::{Channel, FeedItem};
use ytb_core::workflow;

use crate::components::scrollbar::{
    wrap_scroll_fit, wrap_scroll_flex1, wrap_scroll_size_full, ScrollTargetKey, ScrollbarSource,
};
use crate::components::toast::ToastKind;
use crate::components::video_context_menu::{
    should_close_context_menu_on_feed_channel_removal, should_close_context_menu_on_feed_read,
    should_close_context_menu_on_feed_reload, ContextMenuSource, ContextMenuTrigger,
};
use crate::components::virtual_list::virtual_list;
use crate::i18n::{t, t_fmt};
use crate::logic::feed::{
    channel_matches_category_filter, ordered_prefetch_indices, prefetch_window_for_visible,
    FeedDisplayRow, DEFAULT_PREFETCH_VISIBLE_COUNT,
};
use crate::pages::feed::{
    feed_channel_row_height, feed_channel_row_is_stacked, feed_channels_narrow_list_height,
    feed_is_narrow_layout, feed_list_effective_width, feed_row_width_band, feed_virtual_row_height,
    now_epoch_ms, render_feed_channel_header_row, render_feed_channel_row,
    render_feed_load_more_row, render_feed_page, render_feed_row, should_close_feed_dropdown,
    FeedChannelCb, FeedClickCb, FeedDropdownKind, FeedDropdownToggleCb, FeedPageCallbacks,
    FeedReloadApplyResult, FeedRowCallbacks, FeedRowRenderCtx, FEED_PREFETCH_BUCKET_SIZE,
    FEED_THUMB_PREFETCH_WINDOW,
};

use super::{push_protected_thumb_urls, M6BenchPhase, NavTab, ProtectedThumbScopeKey, ShellView};

/// コールド `/feed` 遷移で空フレーム通知を遅延した際に、DB 応答が極端に遅れた場合の表示フォールバック上限。
const COLD_FEED_ENTER_NOTIFY_FALLBACK_MS: u64 = 50;

impl ShellView {
    // =========================================================================
    // Phase 4-4 購読フィード画面 `/feed` 配線・M6 ベンチマーク
    // =========================================================================

    pub(super) fn ensure_feed_thumbnails_around(
        &mut self,
        display_anchor: usize,
        visible_count: usize,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab != NavTab::Feed || self.feed.display_rows.is_empty() {
            return;
        }
        if self.paths.isolated_perf && self.m6_bench.is_some() {
            return;
        }
        let total = self.feed.display_rows.len();
        let vis_count = visible_count.max(1);
        let anchor = display_anchor.min(total - 1);
        let visible_range = anchor..anchor.saturating_add(vis_count).min(total);
        let covered =
            prefetch_window_for_visible(total, anchor, vis_count, FEED_THUMB_PREFETCH_WINDOW);
        let indices =
            ordered_prefetch_indices(total, anchor, vis_count, FEED_THUMB_PREFETCH_WINDOW);
        let pending: Vec<(String, Option<String>)> = indices
            .into_iter()
            .filter_map(|idx| match self.feed.display_rows.get(idx) {
                Some(FeedDisplayRow::Item { item_index }) => self
                    .feed
                    .items
                    .get(*item_index)
                    .map(|it| (it.video_id.clone(), it.thumbnail_url.clone())),
                Some(FeedDisplayRow::ChannelHeader { .. } | FeedDisplayRow::LoadMore) | None => {
                    None
                }
            })
            .collect();
        self.feed
            .prefetch_guard
            .record(visible_range, FEED_PREFETCH_BUCKET_SIZE, covered);
        for (video_id, thumb_url) in pending {
            self.ensure_thumbnail_fetch(&video_id, thumb_url.as_deref(), cx);
        }
    }

    /// `/feed` タブ遷移時に一覧・チャンネル/カテゴリメタ・ビデオ操作状態を単一 WAL スナップショットで
    /// 一括取得し、`feed_seq` / `meta_seq` / `va_seq` の世代ガード付きで 1 回の `cx.notify()` で描画する
    /// （`GPUI-OPT-07`）。`rt.spawn_blocking` へ直接投げて中間 `rt.spawn` ホップを省く。
    /// `defer_empty_notify` が真のときは取得完了（または上限タイマー）まで空フレーム通知を遅延する。
    pub(super) fn feed_enter_snapshot(&mut self, defer_empty_notify: bool, cx: &mut Context<Self>) {
        let (feed_seq, filter, filter_key) = self.feed.begin_reload();
        if defer_empty_notify {
            self.feed.set_pending_enter_notify(feed_seq);
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(COLD_FEED_ENTER_NOTIFY_FALLBACK_MS))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if view.active_tab == NavTab::Feed
                        && view.feed.take_pending_enter_notify_on_timeout(feed_seq)
                    {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        let meta_seq = self.feed.bump_meta_seq();
        let va_seq = self.feed.video_actions.begin_load();
        let db = self.db.clone();
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || workflow::feed::feed_enter_snapshot_sync(&filter, &db, &ng))
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(snap)) => {
                    let mut changed = false;
                    let is_latest_feed = feed_seq == view.feed.load_seq;
                    match view.feed.apply_reload(feed_seq, filter_key, snap.items) {
                        FeedReloadApplyResult::Applied { same_filter } => {
                            if !same_filter {
                                view.cancel_autoscroll(cx);
                            }
                            if should_close_context_menu_on_feed_reload(
                                view.context_menu.target(),
                                same_filter,
                                |vid| view.feed.items.iter().any(|it| it.video_id == vid),
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.mark_m6_feed_data_ready();
                            view.ensure_feed_thumbnails_around(
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                            changed = true;
                        }
                        FeedReloadApplyResult::Unchanged => {
                            view.mark_m6_feed_data_ready();
                            if view.feed.feed_has_more {
                                // 「さらに読み込む」ボタンの reloading 無効状態を解除するため再描画する
                                changed = true;
                            }
                        }
                        FeedReloadApplyResult::Stale => {}
                    }
                    let prev_filter_key = view.feed.current_filter_key();
                    if view
                        .feed
                        .apply_meta(meta_seq, snap.channels, snap.categories)
                    {
                        if should_close_feed_dropdown(
                            view.feed.dropdown.as_ref(),
                            &view.feed.channels,
                            view.feed.chan_cat_filter,
                        ) {
                            view.close_feed_dropdown(cx);
                        }
                        if view.feed.current_filter_key() != prev_filter_key {
                            view.feed_load_items(cx);
                        }
                        changed = true;
                    }
                    let va_changed = view.feed.video_actions.current_load_seq() == va_seq
                        && (view.feed.video_actions.fav_ids != snap.fav_ids
                            || view.feed.video_actions.playlists != snap.playlists
                            || view.feed.video_actions.watch_later_ids != snap.watch_later_ids);
                    if view.feed.video_actions.apply_load(
                        va_seq,
                        snap.fav_ids,
                        snap.playlists,
                        snap.watch_later_ids,
                    ) && va_changed
                    {
                        changed = true;
                    }
                    let force_notify = is_latest_feed
                        && view.feed.take_pending_enter_notify_on_complete(feed_seq)
                        && view.active_tab == NavTab::Feed;
                    if changed || force_notify {
                        cx.notify();
                    }
                }
                Ok(Err(e)) => {
                    if !view.feed.finish_reload_err(feed_seq) {
                        return;
                    }
                    view.feed.clear_pending_enter_notify();
                    let msg = e.to_string();
                    if view.m6_bench.is_some() {
                        view.fail_m6_benchmark(&msg);
                    }
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                    cx.notify();
                }
                Err(e) => {
                    if !view.feed.finish_reload_err(feed_seq) {
                        return;
                    }
                    view.feed.clear_pending_enter_notify();
                    let msg = e.to_string();
                    if view.m6_bench.is_some() {
                        view.fail_m6_benchmark(&msg);
                    }
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn feed_load_items(&mut self, cx: &mut Context<Self>) {
        let (seq, filter, filter_key) = self.feed.begin_reload();
        let db = self.db.clone();
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::list_feed(filter, &db, &ng).await })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(items)) => {
                    let is_latest_feed = seq == view.feed.load_seq;
                    let mut should_notify = false;
                    match view.feed.apply_reload(seq, filter_key, items) {
                        FeedReloadApplyResult::Applied { same_filter } => {
                            if !same_filter {
                                view.cancel_autoscroll(cx);
                            }
                            if should_close_context_menu_on_feed_reload(
                                view.context_menu.target(),
                                same_filter,
                                |vid| view.feed.items.iter().any(|it| it.video_id == vid),
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.mark_m6_feed_data_ready();
                            view.ensure_feed_thumbnails_around(
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                            should_notify = true;
                        }
                        FeedReloadApplyResult::Unchanged => {
                            view.mark_m6_feed_data_ready();
                            if view.feed.feed_has_more {
                                should_notify = true;
                            }
                        }
                        FeedReloadApplyResult::Stale => {}
                    }
                    let force_notify = is_latest_feed
                        && view.feed.take_pending_enter_notify_on_complete(seq)
                        && view.active_tab == NavTab::Feed;
                    if should_notify || force_notify {
                        cx.notify();
                    }
                }
                Ok(Err(e)) => {
                    if !view.feed.finish_reload_err(seq) {
                        return;
                    }
                    view.feed.clear_pending_enter_notify();
                    let msg = e.to_string();
                    if view.m6_bench.is_some() {
                        view.fail_m6_benchmark(&msg);
                    }
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                    cx.notify();
                }
                Err(e) => {
                    if !view.feed.finish_reload_err(seq) {
                        return;
                    }
                    view.feed.clear_pending_enter_notify();
                    let msg = e.to_string();
                    if view.m6_bench.is_some() {
                        view.fail_m6_benchmark(&msg);
                    }
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn feed_load_more(&mut self, cx: &mut Context<Self>) {
        if !self.feed.can_load_more() {
            return;
        }
        let Some(cursor) = self.feed.feed_cursor.clone() else {
            return;
        };
        self.feed.loading_more = true;
        let seq = self.feed.load_seq;
        let filter = self.feed.build_filter(Some(cursor));
        let db = self.db.clone();
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::list_feed(filter, &db, &ng).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.feed.load_seq != seq {
                    return;
                }
                view.feed.loading_more = false;
                match res {
                    Ok(Ok(items)) => {
                        let prev_len = view.feed.display_rows.len();
                        if view.feed.apply_load_more(seq, items) {
                            view.ensure_feed_thumbnails_around(
                                prev_len,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn feed_refresh_meta(&mut self, cx: &mut Context<Self>) {
        let meta_seq = self.feed.bump_meta_seq();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let chs = workflow::feed::list_channels(&db).await?;
                    let cats = workflow::feed::list_categories(&db).await?;
                    Ok::<_, workflow::WorkflowError>((chs, cats))
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok((chs, cats))) => {
                    let prev_filter_key = view.feed.current_filter_key();
                    if view.feed.apply_meta(meta_seq, chs, cats) {
                        if should_close_feed_dropdown(
                            view.feed.dropdown.as_ref(),
                            &view.feed.channels,
                            view.feed.chan_cat_filter,
                        ) {
                            view.close_feed_dropdown(cx);
                        }
                        let new_filter_key = view.feed.current_filter_key();
                        if new_filter_key != prev_filter_key
                            || (!view.feed.reloading
                                && view.feed.items_filter_key != new_filter_key)
                        {
                            view.feed_load_items(cx);
                        }
                        cx.notify();
                    }
                }
                Ok(Err(e)) => {
                    if view.feed.meta_seq != meta_seq {
                        return;
                    }
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    if view.feed.meta_seq != meta_seq {
                        return;
                    }
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(super) fn feed_refresh_all(&mut self, cx: &mut Context<Self>) {
        self.feed_load_items(cx);
        self.feed_refresh_meta(cx);
    }

    pub(super) fn feed_subscribe(&mut self, cx: &mut Context<Self>) {
        if self.feed.subscribe_busy {
            return;
        }
        let input = self.feed.sub_input.read(cx).text().trim().to_string();
        if input.is_empty() {
            return;
        }
        self.feed.subscribe_busy = true;
        self.feed.close_dropdown();
        let category_id = self.feed.sub_category;
        let raw_input = input.clone();
        let db = self.db.clone();
        let poller = Arc::clone(&self.feed_poller);
        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let twitch = Arc::clone(&self.twitch_session);
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let sub = workflow::channel::subscribe_channel_with_twitch(
                        &input,
                        category_id,
                        &db,
                        &poller,
                        &ytapi,
                        &resolver,
                        Some(twitch.as_ref()),
                    )
                    .await?;
                    Ok::<_, workflow::WorkflowError>(sub.channel)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.subscribe_busy = false;
                match res {
                    Ok(Ok(ch)) => {
                        view.feed
                            .sub_input
                            .update(cx, |inp, cx| inp.set_text("", cx));
                        view.sync_subscribed_channel(&ch, &raw_input, cx);
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribed", &[("title", &ch.title)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.subscribeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_unsubscribe(&mut self, ch: Channel, cx: &mut Context<Self>) {
        let ch_id = ch.channel_id.clone();
        if !self.feed.unsubscribe_in_flight.insert(ch_id.clone()) {
            return;
        }
        self.feed.close_dropdown();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let ch_id_req = ch_id.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::unsubscribe_channel(&ch_id_req, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.unsubscribe_in_flight.remove(&ch_id);
                match res {
                    Ok(Ok(())) => {
                        view.feed.remove_unsubscribed_channel(&ch_id);
                        if should_close_context_menu_on_feed_channel_removal(
                            view.context_menu.target(),
                            &ch_id,
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        if should_close_feed_dropdown(
                            view.feed.dropdown.as_ref(),
                            &view.feed.channels,
                            view.feed.chan_cat_filter,
                        ) {
                            view.close_feed_dropdown(cx);
                        }
                        view.prune_shortcut_selection();
                        for card in view.cards.values_mut() {
                            if let Some(c) = card.channel.as_mut() {
                                if c.input.as_deref() == Some(ch_id.as_str()) {
                                    c.subscribed = false;
                                }
                            }
                        }
                        view.push_toast(
                            t_fmt(view.lang, "feed.unsubscribed", &[("title", &ch.title)]),
                            ToastKind::Info,
                            cx,
                        );
                        view.feed_refresh_all(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn feed_set_channel_category(
        &mut self,
        channel_id: String,
        category_id: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        self.feed.close_dropdown();
        if !self
            .feed
            .channel_category_queue
            .enqueue(&channel_id, category_id)
        {
            cx.notify();
            return;
        }
        self.spawn_set_channel_category(channel_id, category_id, cx);
        cx.notify();
    }

    fn spawn_set_channel_category(
        &mut self,
        channel_id: String,
        category_id: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let cid_req = channel_id.clone();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::feed::set_channel_category(&cid_req, category_id, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                let succeeded = match res {
                    Ok(Ok(())) => {
                        view.feed
                            .set_channel_category_local(&channel_id, category_id);
                        if should_close_feed_dropdown(
                            view.feed.dropdown.as_ref(),
                            &view.feed.channels,
                            view.feed.chan_cat_filter,
                        ) {
                            view.close_feed_dropdown(cx);
                        }
                        true
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                        false
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                        false
                    }
                };
                if let Some(next_category_id) = view
                    .feed
                    .channel_category_queue
                    .finish_and_take_next(&channel_id)
                {
                    view.spawn_set_channel_category(channel_id, next_category_id, cx);
                } else {
                    view.feed_refresh_meta(cx);
                    if view.feed.filter_cat.is_some() {
                        let committed_cat = view
                            .feed
                            .channels
                            .iter()
                            .find(|c| c.channel_id == channel_id)
                            .and_then(|c| c.category_id);
                        let matches_filter =
                            channel_matches_category_filter(committed_cat, view.feed.filter_cat);
                        if !matches_filter {
                            view.feed.remove_channel_items(&channel_id);
                            if should_close_context_menu_on_feed_channel_removal(
                                view.context_menu.target(),
                                &channel_id,
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                        }
                        if succeeded || !matches_filter {
                            view.feed_load_items(cx);
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn feed_create_category(&mut self, cx: &mut Context<Self>) {
        if self.feed.create_cat_busy {
            return;
        }
        let name = self.feed.new_cat_input.read(cx).text().trim().to_string();
        if name.is_empty() {
            return;
        }
        self.feed.create_cat_busy = true;
        self.feed.close_dropdown();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::create_category(&name, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.create_cat_busy = false;
                match res {
                    Ok(Ok(cat)) => {
                        let cat_name = cat.name.clone();
                        view.feed.categories.push(cat);
                        view.feed
                            .new_cat_input
                            .update(cx, |inp, cx| inp.set_text("", cx));
                        view.feed_refresh_meta(cx);
                        view.push_toast(
                            t_fmt(view.lang, "feed.categoryAdded", &[("name", &cat_name)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_mark_read(&mut self, video_id: String, cx: &mut Context<Self>) {
        if !self.feed.mark_read_in_flight.insert(video_id.clone()) {
            return;
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let vid_req = video_id.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(
                    async move { workflow::feed::mark_read(Some(vec![vid_req]), None, &db).await },
                )
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.mark_read_in_flight.remove(&video_id);
                match res {
                    Ok(Ok(_)) => {
                        view.feed.mark_item_read_local(&video_id);
                        if should_close_context_menu_on_feed_read(
                            view.context_menu.target(),
                            &video_id,
                            view.feed.unread_only,
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_mark_all_read(&mut self, cx: &mut Context<Self>) {
        if self.feed.mark_all_read_busy {
            return;
        }
        self.feed.mark_all_read_busy = true;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::feed::mark_read(None, Some(true), &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.mark_all_read_busy = false;
                match res {
                    Ok(Ok(_)) => {
                        view.feed_load_items(cx);
                        view.push_toast(
                            t(view.lang, "feed.markedAllRead").to_string(),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn feed_play_item(&mut self, item: FeedItem, cx: &mut Context<Self>) {
        let vid = item.video_id.clone();
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let db_read = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            // 再生成功時のみ個別既読化する（失敗したら未読のまま残し遷移もしない）
            let vid_play = vid.clone();
            let play_res = rt
                .spawn(async move {
                    workflow::player::play_video(&vid_play, false, None, None, &players, &db).await
                })
                .await;
            match play_res {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    let _ = this.update(cx, |view, cx| {
                        view.push_play_error_toast(&e, "feed.failed", cx);
                    });
                    return;
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = this.update(cx, |view, cx| {
                        view.push_toast(
                            t_fmt(view.lang, "feed.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    });
                    return;
                }
            }

            // 既読化の失敗は通知に留めて遷移を止めない
            let vid_read = vid.clone();
            let read_res = rt
                .spawn(async move {
                    workflow::feed::mark_read(Some(vec![vid_read]), None, &db_read).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match read_res {
                    Ok(Ok(_)) => {
                        view.feed.mark_item_read_local(&vid);
                        if should_close_context_menu_on_feed_read(
                            view.context_menu.target(),
                            &vid,
                            view.feed.unread_only,
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.readMarkFailed", &[("message", &msg)]),
                            ToastKind::Warn,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.readMarkFailed", &[("message", &msg)]),
                            ToastKind::Warn,
                            cx,
                        );
                    }
                }
                if view.navigate_on_play && view.active_tab != NavTab::Play {
                    view.switch_tab_respecting_unsaved(NavTab::Play, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_refresh_now(&mut self, cx: &mut Context<Self>) {
        workflow::feed::feed_refresh(None, &self.feed_poller, &self.meta_resolver);
        self.push_toast(
            t(self.lang, "feed.refreshQueued").to_string(),
            ToastKind::Info,
            cx,
        );
    }

    fn feed_select_channel(&mut self, ch: Channel, cx: &mut Context<Self>) {
        let ch_id = ch.channel_id.clone();
        self.feed.select_channel_feed(ch);
        self.feed_load_items(cx);
        workflow::feed::feed_refresh(Some(&ch_id), &self.feed_poller, &self.meta_resolver);
        cx.notify();
    }

    fn feed_clear_channel(&mut self, cx: &mut Context<Self>) {
        self.feed.clear_channel_feed();
        self.feed_load_items(cx);
        cx.notify();
    }

    fn feed_backfill(&mut self, cx: &mut Context<Self>) {
        let Some(ch) = self.feed.filter_channel.clone() else {
            return;
        };
        if self.feed.backfilling {
            return;
        }
        self.feed.backfilling = true;
        let ch_id = ch.channel_id;
        let db = self.db.clone();
        let resolver = self.ytdlp_resolver.clone();
        let poller = Arc::clone(&self.feed_poller);
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::feed::feed_backfill(&ch_id, &db, &resolver, &poller, &meta_resolver)
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.feed.backfilling = false;
                match res {
                    Ok(Ok(outcome)) => {
                        if !outcome.errors.is_empty() {
                            let joined = outcome.errors.join(" / ");
                            view.push_toast(
                                t_fmt(view.lang, "feed.backfillPartial", &[("message", &joined)]),
                                ToastKind::Warn,
                                cx,
                            );
                        } else {
                            let count_str = outcome.inserted.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "feed.backfilled", &[("count", &count_str)]),
                                ToastKind::Success,
                                cx,
                            );
                        }
                        view.feed_load_items(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.backfillFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "feed.backfillFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn feed_row_callbacks(&self, cx: &mut Context<Self>) -> FeedRowCallbacks {
        let e_play = cx.entity().clone();
        let e_read = cx.entity().clone();
        let e_block = cx.entity().clone();
        let e_fav = cx.entity().clone();
        let e_pl = cx.entity().clone();
        let e_ctx = cx.entity().clone();
        let e_wl = cx.entity().clone();
        let e_qadd = cx.entity().clone();
        let e_qnext = cx.entity().clone();
        let e_lw = cx.entity().clone();
        let e_hover = cx.entity().clone();

        FeedRowCallbacks {
            on_play: Rc::new(move |item, _, cx| {
                e_play.update(cx, |this, cx| this.feed_play_item(item, cx));
            }),
            on_mark_read: Rc::new(move |vid, _, cx| {
                e_read.update(cx, |this, cx| this.feed_mark_read(vid, cx));
            }),
            on_block: Rc::new(move |ch_id, title, _, cx| {
                e_block.update(cx, |this, cx| {
                    this.block_related_channel(0, ch_id, title, cx);
                });
            }),
            on_toggle_fav: Rc::new(move |video, faved, _, cx| {
                e_fav.update(cx, |this, cx| {
                    this.toggle_favorite_for_source(ContextMenuSource::Feed, video, faved, cx);
                });
            }),
            on_toggle_playlist_menu: Rc::new(move |trigger_key, video, x, y, win, cx| {
                e_pl.update(cx, |this, cx| {
                    this.toggle_video_context_menu_from_button(
                        trigger_key,
                        video,
                        (x, y),
                        ContextMenuSource::Feed,
                        win,
                        cx,
                    );
                });
            }),
            on_open_context_menu: Rc::new(move |video, x, y, win, cx| {
                e_ctx.update(cx, |this, cx| {
                    this.open_video_context_menu(video, x, y, ContextMenuSource::Feed, win, cx);
                });
            }),
            on_toggle_watch_later: Rc::new(move |video, wl, _, cx| {
                e_wl.update(cx, |this, cx| {
                    this.toggle_watch_later_for_source(ContextMenuSource::Feed, video, wl, cx);
                });
            }),
            on_queue_add: Rc::new(move |video, _, cx| {
                e_qadd.update(cx, |this, cx| this.queue_add_video_ref(video, cx));
            }),
            on_queue_play_next: Rc::new(move |video, _, cx| {
                e_qnext.update(cx, |this, cx| this.queue_play_next_video_ref(video, cx));
            }),
            on_toggle_live_wait: Rc::new(move |video, waiting, _, cx| {
                e_lw.update(cx, |this, cx| this.toggle_live_wait(video, waiting, cx));
            }),
            on_hover: Rc::new(move |vid, hovered, _, cx| {
                e_hover.update(cx, |this, _| this.handle_video_row_hover(&vid, hovered));
            }),
        }
    }

    pub(super) fn render_feed_tab(
        &mut self,
        viewport_width: f32,
        viewport_height: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.feed.sync_tz_offset_minutes(self.tz_offset_minutes);
        let sub_non_empty = !self.feed.sub_input.read(cx).text().trim().is_empty();
        let cat_non_empty = !self.feed.new_cat_input.read(cx).text().trim().is_empty();
        let now_ms = now_epoch_ms();
        let row_callbacks = self.feed_row_callbacks(cx);
        let queue_open = self.queue_store.panel_open;
        let pane_w = feed_list_effective_width(viewport_width, queue_open);
        let actions_placement = feed_row_width_band(pane_w).actions_placement();
        let row_height = feed_virtual_row_height(pane_w, self.density);

        let e_load_more = cx.entity().clone();
        let on_load_more: FeedClickCb = Rc::new(move |_, cx| {
            e_load_more.update(cx, |this, cx| this.feed_load_more(cx));
        });

        let flat_list_el = if !self.feed.display_rows.is_empty() {
            let item_count = self.feed.display_rows.len();
            let scroll_handle = self.feed.list_scroll_handle.clone();
            let row_cbs_vlist = row_callbacks;
            let on_more_vlist = Rc::clone(&on_load_more);
            let vlist = virtual_list(
                "ytb-feed-virtual-list",
                item_count,
                row_height,
                &scroll_handle,
                cx,
                move |this, range, window, cx| {
                    // 可視範囲バケット変化または前回先読み窓の非包含時のみイベント駆動で表示順先読みを予約する
                    // （通常・グループ両モード共通、毎フレーム自動再取得は行わない）
                    let total = this.feed.display_rows.len();
                    let visible_end = range.end.min(total);
                    if range.start < visible_end {
                        let visible_range = range.start..visible_end;
                        if this
                            .feed
                            .prefetch_guard
                            .should_prefetch(visible_range.clone(), FEED_PREFETCH_BUCKET_SIZE)
                        {
                            let covered = prefetch_window_for_visible(
                                total,
                                visible_range.start,
                                visible_range.len(),
                                FEED_THUMB_PREFETCH_WINDOW,
                            );
                            this.feed.prefetch_guard.record(
                                visible_range.clone(),
                                FEED_PREFETCH_BUCKET_SIZE,
                                covered,
                            );
                            let anchor = visible_range.start;
                            let visible_count = visible_range.len();
                            let entity = cx.entity().clone();
                            window.defer(cx, move |_, cx| {
                                entity.update(cx, |view, cx| {
                                    view.ensure_feed_thumbnails_around(anchor, visible_count, cx);
                                });
                            });
                        }
                    }

                    this.sync_protected_thumbnail_keys_scoped(
                        ProtectedThumbScopeKey {
                            tab: NavTab::Feed,
                            library_tab: None,
                            playlist_id: None,
                            generation: this.feed.display_generation,
                            range: range.clone(),
                        },
                        |view| {
                            let mut protected_urls =
                                Vec::with_capacity(range.len().saturating_mul(2));
                            for idx in range.clone() {
                                if let Some(FeedDisplayRow::Item { item_index }) =
                                    view.feed.display_rows.get(idx)
                                {
                                    if let Some(item) = view.feed.items.get(*item_index) {
                                        push_protected_thumb_urls(
                                            &mut protected_urls,
                                            &item.video_id,
                                            item.thumbnail_url.as_deref(),
                                        );
                                    }
                                }
                            }
                            protected_urls
                        },
                    );

                    let active_trigger =
                        this.context_menu.target().and_then(|t| match &t.trigger {
                            ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                            ContextMenuTrigger::RowRightClick => None,
                        });
                    let selected_vid = this.selected_feed_video_id();
                    let render_ctx = FeedRowRenderCtx {
                        state: &this.feed,
                        image_cache: &this.image_cache,
                        thumbs: &this.thumbs,
                        waiting_ids: &this.live_wait_ids,
                        block_in_flight: &this.search.session.block_in_flight,
                        active_menu_trigger_key: active_trigger,
                        selected_video_id: selected_vid,
                        tz_offset_minutes: this.tz_offset_minutes,
                        now_ms,
                        metrics: this.density.metrics(),
                        theme: this.theme,
                        lang: this.lang,
                    };

                    let mut out = Vec::with_capacity(range.len());
                    for idx in range {
                        match this.feed.display_rows.get(idx) {
                            Some(FeedDisplayRow::ChannelHeader { title, count, .. }) => {
                                out.push(render_feed_channel_header_row(
                                    idx, title, *count, row_height, this.theme,
                                ));
                            }
                            Some(FeedDisplayRow::Item { item_index }) => {
                                if let (Some(item), Some(display)) = (
                                    this.feed.items.get(*item_index),
                                    this.feed.row_displays.get(*item_index),
                                ) {
                                    out.push(render_feed_row(
                                        item,
                                        display,
                                        &render_ctx,
                                        &row_cbs_vlist,
                                        actions_placement,
                                        Some(row_height),
                                    ));
                                }
                            }
                            Some(FeedDisplayRow::LoadMore) => {
                                out.push(render_feed_load_more_row(
                                    this.feed.loading_more,
                                    this.feed.reloading,
                                    row_height,
                                    this.theme,
                                    this.lang,
                                    Rc::clone(&on_more_vlist),
                                ));
                            }
                            None => {}
                        }
                    }
                    out
                },
            )
            .size_full();
            let list_source = ScrollbarSource::Uniform(scroll_handle);
            let wrapped = wrap_scroll_size_full(
                vlist,
                "ytb-feed-virtual-list-scrollbar",
                list_source,
                self.feed.list_scrollbar.clone(),
                self.feed.list_pane.clone(),
                self.theme,
                Some(self.autoscroll_bind(ScrollTargetKey::FeedList, cx)),
                cx,
            );
            Some(wrapped.into_any_element())
        } else {
            self.clear_protected_thumbnail_keys();
            None
        };

        let active_trigger = self.context_menu.target().and_then(|t| match &t.trigger {
            ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
            ContextMenuTrigger::RowRightClick => None,
        });
        let selected_vid = self.selected_feed_video_id();
        let render_ctx = FeedRowRenderCtx {
            state: &self.feed,
            image_cache: &self.image_cache,
            thumbs: &self.thumbs,
            waiting_ids: &self.live_wait_ids,
            block_in_flight: &self.search.session.block_in_flight,
            active_menu_trigger_key: active_trigger,
            selected_video_id: selected_vid,
            tz_offset_minutes: self.tz_offset_minutes,
            now_ms,
            metrics: self.density.metrics(),
            theme: self.theme,
            lang: self.lang,
        };

        let e_sub = cx.entity().clone();
        let e_cat = cx.entity().clone();
        let e_dd = cx.entity().clone();
        let e_sel_ch = cx.entity().clone();
        let e_unsub = cx.entity().clone();
        let e_unread = cx.entity().clone();
        let e_group = cx.entity().clone();
        let e_svc = cx.entity().clone();
        let e_refresh = cx.entity().clone();
        let e_mark_all = cx.entity().clone();
        let e_bf = cx.entity().clone();
        let e_clr = cx.entity().clone();

        let on_toggle_dropdown: FeedDropdownToggleCb =
            Rc::new(move |kind: FeedDropdownKind, x, y, win, cx| {
                e_dd.update(cx, |this, cx| {
                    this.blur_any_focused_text_input(win, cx);
                    this.close_video_context_menu(cx);
                    this.close_play_dropdown(cx);
                    this.feed.toggle_dropdown(kind, x, y);
                    cx.notify();
                });
            });
        let on_select_channel_feed: FeedChannelCb = Rc::new(move |ch, _, cx| {
            e_sel_ch.update(cx, |this, cx| this.feed_select_channel(ch, cx));
        });
        let on_unsubscribe: FeedChannelCb = Rc::new(move |ch, _, cx| {
            e_unsub.update(cx, |this, cx| this.feed_unsubscribe(ch, cx));
        });

        let ch_count = self.feed.visible_channel_indices().len();
        let channels_list_el = if ch_count > 0 {
            let ch_scroll_handle = self.feed.channels_scroll_handle.clone();
            let ch_row_height = feed_channel_row_height(viewport_width, queue_open);
            let ch_row_stacked = feed_channel_row_is_stacked(viewport_width, queue_open);
            let ch_narrow = feed_is_narrow_layout(viewport_width, queue_open);
            let ch_dd_cb = Rc::clone(&on_toggle_dropdown);
            let ch_sel_cb = Rc::clone(&on_select_channel_feed);
            let ch_unsub_cb = Rc::clone(&on_unsubscribe);
            let ch_vlist = virtual_list(
                "feed-channels-scroll",
                ch_count,
                ch_row_height,
                &ch_scroll_handle,
                cx,
                move |this, range, _window, _cx| {
                    let open_dd = this.feed.dropdown.as_ref().map(|d| &d.kind);
                    let mut out = Vec::with_capacity(range.len());
                    for vis_idx in range {
                        let Some(&ch_idx) = this.feed.visible_channel_indices().get(vis_idx) else {
                            continue;
                        };
                        out.push(render_feed_channel_row(
                            &this.feed,
                            ch_idx,
                            ch_row_height,
                            ch_row_stacked,
                            open_dd,
                            this.theme,
                            this.lang,
                            Rc::clone(&ch_dd_cb),
                            Rc::clone(&ch_sel_cb),
                            Rc::clone(&ch_unsub_cb),
                        ));
                    }
                    out
                },
            );
            let ch_source = ScrollbarSource::Uniform(ch_scroll_handle);
            let ch_autoscroll = Some(self.autoscroll_bind(ScrollTargetKey::FeedChannels, cx));
            let wrapped = if ch_narrow {
                let h = feed_channels_narrow_list_height(ch_count, ch_row_height);
                wrap_scroll_fit(
                    ch_vlist.w_full().h(px(h)),
                    "feed-channels-scrollbar",
                    ch_source,
                    self.feed.channels_scrollbar.clone(),
                    self.feed.channels_pane.clone(),
                    self.theme,
                    ch_autoscroll,
                    cx,
                )
            } else {
                wrap_scroll_flex1(
                    ch_vlist.size_full(),
                    "feed-channels-scrollbar",
                    ch_source,
                    self.feed.channels_scrollbar.clone(),
                    self.feed.channels_pane.clone(),
                    self.theme,
                    ch_autoscroll,
                    cx,
                )
            };
            Some(wrapped.into_any_element())
        } else {
            None
        };

        render_feed_page(
            &render_ctx,
            sub_non_empty,
            cat_non_empty,
            viewport_width,
            viewport_height,
            queue_open,
            channels_list_el,
            flat_list_el,
            FeedPageCallbacks {
                on_subscribe: Rc::new(move |_, cx| {
                    e_sub.update(cx, |this, cx| this.feed_subscribe(cx));
                }),
                on_create_category: Rc::new(move |_, cx| {
                    e_cat.update(cx, |this, cx| this.feed_create_category(cx));
                }),
                on_toggle_dropdown,
                on_select_channel_feed,
                on_unsubscribe,
                on_toggle_unread_only: Rc::new(move |_, cx| {
                    e_unread.update(cx, |this, cx| {
                        this.feed.unread_only = !this.feed.unread_only;
                        this.feed.close_dropdown();
                        this.feed_load_items(cx);
                        cx.notify();
                    });
                }),
                on_toggle_group_by_channel: Rc::new(move |_, cx| {
                    e_group.update(cx, |this, cx| {
                        this.cancel_autoscroll(cx);
                        this.feed.toggle_group_by_channel();
                        this.ensure_feed_thumbnails_around(0, DEFAULT_PREFETCH_VISIBLE_COUNT, cx);
                        cx.notify();
                    });
                }),
                on_select_service: Rc::new(move |svc, _, cx| {
                    e_svc.update(cx, |this, cx| {
                        if this.feed.select_service_filter(svc) {
                            this.feed_load_items(cx);
                            cx.notify();
                        }
                    });
                }),
                on_refresh_now: Rc::new(move |_, cx| {
                    e_refresh.update(cx, |this, cx| this.feed_refresh_now(cx));
                }),
                on_mark_all_read: Rc::new(move |_, cx| {
                    e_mark_all.update(cx, |this, cx| this.feed_mark_all_read(cx));
                }),
                on_backfill: Rc::new(move |_, cx| {
                    e_bf.update(cx, |this, cx| this.feed_backfill(cx));
                }),
                on_clear_channel_feed: Rc::new(move |_, cx| {
                    e_clr.update(cx, |this, cx| this.feed_clear_channel(cx));
                }),
                on_load_more,
            },
        )
    }

    // ---- M6（500 件フィード初回描画）ベンチマーク状態機械 ----

    pub(super) fn fail_m6_benchmark(&mut self, reason: &str) {
        if self.m6_bench.take().is_some() {
            tracing::warn!(reason, "M6 フィード描画計測に失敗");
            ytb_core::util::perf::log_startup_phase(
                "m6_error",
                ytb_core::util::perf::elapsed_ms(),
                None,
            );
        }
    }

    fn mark_m6_feed_data_ready(&mut self) {
        let Some(m6) = self.m6_bench.as_mut() else {
            return;
        };
        if let M6BenchPhase::FeedData {
            started_at,
            data_ready_ms,
        } = &mut m6.phase
        {
            if data_ready_ms.is_none() && self.feed.items.len() >= m6.item_count {
                *data_ready_ms = Some(started_at.elapsed().as_secs_f64() * 1000.0);
            }
        }
    }

    pub(super) fn advance_m6_benchmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(m6) = self.m6_bench.as_mut() else {
            return;
        };
        if m6.pending_next_frame {
            return;
        }
        match m6.phase {
            M6BenchPhase::HomeFrame => {
                m6.pending_next_frame = true;
                if self.active_tab != NavTab::Play {
                    self.active_tab = NavTab::Play;
                    self.clear_protected_thumbnail_keys();
                    self.feed.reset_for_m6_run();
                    self.cancel_autoscroll(cx);
                }
                // `window.on_next_frame` は次フレーム描画直前に発火し描画自体を強制するため、
                // 通常のユーザー操作と同じ非描画ターンでタブ切替を起動して空フレーム抑止を実測する。
                cx.spawn(async move |this, cx| {
                    let _ = this.update(cx, |view, cx| {
                        let Some(m6) = view.m6_bench.as_mut() else {
                            return;
                        };
                        m6.pending_next_frame = false;
                        m6.phase = M6BenchPhase::FeedData {
                            started_at: Instant::now(),
                            data_ready_ms: None,
                        };
                        if view.switch_tab(NavTab::Feed, cx) {
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
            M6BenchPhase::FeedData {
                started_at,
                data_ready_ms,
            } => {
                if self.active_tab == NavTab::Feed && self.feed.items.len() >= m6.item_count {
                    let feed_data_ready_ms = data_ready_ms
                        .unwrap_or_else(|| started_at.elapsed().as_secs_f64() * 1000.0);
                    m6.phase = M6BenchPhase::FeedPainted;
                    m6.pending_next_frame = true;
                    let entity = cx.entity().clone();
                    // 現在の 500 件描画フレーム（レイアウト・ペイント・GPU 提出）完了後の次フレーム先頭で計測終了
                    window.on_next_frame(move |_, cx| {
                        entity.update(cx, |view, cx| {
                            let Some(m6) = view.m6_bench.as_mut() else {
                                return;
                            };
                            let duration_ms = started_at.elapsed().as_secs_f64() * 1000.0;
                            let now_ms = ytb_core::util::perf::elapsed_ms();
                            ytb_core::util::perf::log_startup_phase(
                                "m6_feed_data_ready",
                                now_ms,
                                Some(feed_data_ready_ms),
                            );
                            ytb_core::util::perf::log_startup_phase(
                                "m6_feed_render",
                                now_ms,
                                Some(duration_ms),
                            );
                            m6.completed_runs += 1;
                            m6.pending_next_frame = false;
                            if m6.completed_runs >= m6.total_runs {
                                view.flush_ui_frame_perf("m6_done");
                                ytb_core::util::perf::log_startup_phase(
                                    "m6_done",
                                    ytb_core::util::perf::elapsed_ms(),
                                    None,
                                );
                                view.m6_bench = None;
                            } else {
                                m6.phase = M6BenchPhase::HomeFrame;
                                view.switch_tab(NavTab::Play, cx);
                                view.feed.reset_for_m6_run();
                                view.cancel_autoscroll(cx);
                                cx.notify();
                            }
                        });
                    });
                }
            }
            M6BenchPhase::FeedPainted => {}
        }
    }
}
