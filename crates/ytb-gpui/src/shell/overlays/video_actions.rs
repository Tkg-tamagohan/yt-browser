//! 関連動画パネルおよび共有 `VideoActions`（お気に入り・あとで見る・キュー追加・ライブ待機・ブロック）。

use std::sync::Arc;

use gpui::Context;
use ytb_core::model::{FavoriteEntry, LiveWaitAddOutcome, VideoRef};
use ytb_core::workflow;

use crate::components::toast::{ToastAction, ToastKind};
use crate::components::video_context_menu::{
    should_close_context_menu_on_channel_block, should_close_context_menu_on_library_item_removal,
    ContextMenuSource,
};
use crate::i18n::{t, t_fmt};
use crate::logic::library::{normalize_library_search_query, LibraryTab};
use crate::logic::livewait::wait_add_outcome_key;
use crate::logic::queue::MAX_QUEUE_ITEMS;
use crate::logic::shortcuts::ShortcutRowKey;

use super::super::{fetch_video_action_snapshot, NavTab, ShellView, NORMAL_TOAST_DURATION};

impl ShellView {
    // ---- 関連動画パネル操作 ----

    pub(in crate::shell) fn toggle_related_panel(
        &mut self,
        instance_id: u32,
        cx: &mut Context<Self>,
    ) {
        let (opened_gen, video_id) = {
            let Some(entry) = self.cards.get_mut(&instance_id) else {
                return;
            };
            (entry.related.toggle_open(), entry.state.video_id.clone())
        };
        self.cancel_autoscroll(cx);

        let Some(gen) = opened_gen else {
            self.close_context_menu_if_source_card(instance_id, cx);
            self.prune_shortcut_selection();
            cx.notify();
            return;
        };

        // パネル再展開時は該当カードに残っていた旧選択をリセットする
        if matches!(
            self.shortcut_selected.as_ref(),
            Some(ShortcutRowKey::Related(inst, _)) if *inst == instance_id
        ) {
            self.shortcut_selected = None;
        }

        let supports_related = ytb_core::model::MediaId::parse(&video_id)
            .is_some_and(|m| m.capabilities().supports_innertube_related);
        if !supports_related {
            if let Some(entry) = self.cards.get_mut(&instance_id) {
                let _ = entry.related.apply_fetch_ok(gen, Vec::new());
            }
            cx.notify();
            return;
        }

        // パネル開時に行アクション状態（お気に入り・プレイリスト・あとで見る）を同期する
        self.refresh_video_action_snapshots(vec![instance_id], false, false, false, cx);

        let db = self.db.clone();
        let innertube = Arc::clone(&self.innertube);
        let ng = Arc::clone(&self.ng);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::discovery::get_related(&video_id, &db, &innertube, &ng).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(items)) => {
                        let applied = view
                            .cards
                            .get_mut(&instance_id)
                            .map(|e| e.related.apply_fetch_ok(gen, items))
                            .unwrap_or(false);
                        if applied {
                            view.ensure_visible_related_thumbnails(cx);
                        }
                    }
                    Ok(Err(e)) => {
                        let should_notify = view
                            .cards
                            .get_mut(&instance_id)
                            .map(|e| e.related.apply_fetch_err(gen))
                            .unwrap_or(false);
                        if should_notify {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "related.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        let should_notify = view
                            .cards
                            .get_mut(&instance_id)
                            .map(|e| e.related.apply_fetch_err(gen))
                            .unwrap_or(false);
                        if should_notify {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "related.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(in crate::shell) fn refresh_all_open_related_video_actions(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let open_ids: Vec<u32> = self
            .cards
            .iter()
            .filter(|(_, e)| e.related.open)
            .map(|(&id, _)| id)
            .collect();
        let need_feed = self.feed.initialized || self.active_tab == NavTab::Feed;
        let need_search = self.search.session.initialized || self.active_tab == NavTab::Search;
        let need_library = self.library.session.initialized || self.active_tab == NavTab::Library;
        self.refresh_video_action_snapshots(open_ids, need_feed, need_search, need_library, cx);
        if need_library
            && !normalize_library_search_query(&self.library.session.search_query).is_empty()
        {
            self.library_refresh_search_now(cx);
        }
    }

    pub(super) fn refresh_video_action_snapshots(
        &mut self,
        related_ids: Vec<u32>,
        need_feed: bool,
        need_search: bool,
        need_library: bool,
        cx: &mut Context<Self>,
    ) {
        let related_seqs: Vec<(u32, u64)> = related_ids
            .into_iter()
            .filter_map(|id| {
                self.cards
                    .get_mut(&id)
                    .map(|entry| (id, entry.related.video_actions.begin_load()))
            })
            .collect();
        let feed_seq = need_feed.then(|| self.feed.video_actions.begin_load());
        let search_seq = need_search.then(|| self.search.session.video_actions.begin_load());
        let library_seq = need_library.then(|| {
            (
                self.library.session.video_actions.begin_load(),
                self.library.session.playlist.lists_req,
            )
        });
        if related_seqs.is_empty()
            && feed_seq.is_none()
            && search_seq.is_none()
            && library_seq.is_none()
        {
            return;
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt.spawn(fetch_video_action_snapshot(db)).await;
            if let Ok(Ok((fav_ids, playlists, wl_ids))) = res {
                let _ = this.update(cx, |view, cx| {
                    let mut changed = false;
                    for (id, seq) in related_seqs {
                        if let Some(entry) = view.cards.get_mut(&id) {
                            if entry.related.video_actions.apply_load(
                                seq,
                                fav_ids.clone(),
                                playlists.clone(),
                                wl_ids.clone(),
                            ) {
                                changed = true;
                            }
                        }
                    }
                    if let Some(seq) = feed_seq {
                        if view.feed.video_actions.apply_load(
                            seq,
                            fav_ids.clone(),
                            playlists.clone(),
                            wl_ids.clone(),
                        ) {
                            changed = true;
                        }
                    }
                    if let Some(seq) = search_seq {
                        if view.search.session.video_actions.apply_load(
                            seq,
                            fav_ids.clone(),
                            playlists.clone(),
                            wl_ids.clone(),
                        ) {
                            changed = true;
                        }
                    }
                    if let Some((seq, lists_req_before)) = library_seq {
                        let can_replace_playlists = view.library.session.playlist.lists_req
                            == lists_req_before
                            && !view.library.session.playlist.list_reorder_busy;
                        let playlists_to_apply = if can_replace_playlists {
                            playlists.clone()
                        } else {
                            view.library.session.video_actions.playlists.clone()
                        };
                        if view.library.session.video_actions.apply_load(
                            seq,
                            fav_ids,
                            playlists_to_apply,
                            wl_ids,
                        ) {
                            if can_replace_playlists {
                                view.library.session.playlist.lists_snapshot_seq = view
                                    .library
                                    .session
                                    .playlist
                                    .lists_snapshot_seq
                                    .wrapping_add(1);
                                view.reconcile_playlists_snapshot(&playlists, cx);
                            }
                            changed = true;
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(in crate::shell) fn play_related_video(
        &mut self,
        video_id: String,
        cx: &mut Context<Self>,
    ) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&video_id, true, None, None, &players, &db).await
                })
                .await;
            if let Ok(Err(e)) = res {
                let _ = this.update(cx, |view, cx| {
                    view.push_play_error_toast(&e, "player.error", cx);
                });
            } else if let Err(e) = res {
                let msg = e.to_string();
                let _ = this.update(cx, |view, cx| {
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    pub(in crate::shell) fn block_related_channel(
        &mut self,
        instance_id: u32,
        channel_id: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        if !self
            .search
            .session
            .block_in_flight
            .insert(channel_id.clone())
        {
            return;
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let ch_id_req = channel_id.clone();
        let title_req = title.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res =
                rt.spawn(async move {
                    workflow::filter::block_channel(&ch_id_req, &title_req, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.search.session.block_in_flight.remove(&channel_id);
                match res {
                    Ok(Ok(())) => {
                        let _ = instance_id;
                        for entry in view.cards.values_mut() {
                            entry.related.remove_channel(&channel_id);
                        }
                        view.feed.remove_channel_items(&channel_id);
                        if view.active_tab == NavTab::Feed {
                            view.feed_load_items(cx);
                        }
                        view.search.session.remove_blocked_channel(&channel_id);
                        if should_close_context_menu_on_channel_block(
                            view.context_menu.target(),
                            &channel_id,
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.added", &[("title", &title)]),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.addFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "blocked.addFailed", &[("message", &msg)]),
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

    // ---- 共有 VideoActions 操作（お気に入り・あとで見る・キュー・ライブ待機） ----

    pub(in crate::shell) fn toggle_favorite_for_source(
        &mut self,
        source: ContextMenuSource,
        video: VideoRef,
        currently_faved: bool,
        cx: &mut Context<Self>,
    ) {
        let vid = video.video_id.clone();
        if !self.fav_in_flight.insert(vid.clone()) {
            return;
        }
        cx.notify();
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = if currently_faved {
                let vid_req = vid.clone();
                rt.spawn(async move { workflow::library::favorite_remove(&vid_req, &db).await })
                    .await
            } else {
                rt.spawn(async move {
                    workflow::library::favorite_add(video, &db, &meta_resolver)
                        .await
                        .map(|()| None)
                })
                .await
            };
            let _ = this.update(cx, |view, cx| {
                view.fav_in_flight.remove(&vid);
                match res {
                    Ok(Ok(removed_snapshot)) => {
                        let next_faved = !currently_faved;
                        let _ = source;
                        let resync_ids: Vec<u32> = view
                            .cards
                            .iter_mut()
                            .filter_map(|(&id, card)| {
                                (card.related.open
                                    && card.related.video_actions.on_fav_change(&vid, next_faved))
                                .then_some(id)
                            })
                            .collect();
                        let need_feed = (view.feed.initialized || view.active_tab == NavTab::Feed)
                            && view.feed.video_actions.on_fav_change(&vid, next_faved);
                        let need_search = (view.search.session.initialized
                            || view.active_tab == NavTab::Search)
                            && view
                                .search
                                .session
                                .video_actions
                                .on_fav_change(&vid, next_faved);
                        let lib_active =
                            view.library.session.initialized || view.active_tab == NavTab::Library;
                        let need_lib = lib_active
                            && view
                                .library
                                .session
                                .video_actions
                                .on_fav_change(&vid, next_faved);
                        view.refresh_video_action_snapshots(
                            resync_ids,
                            need_feed,
                            need_search,
                            need_lib,
                            cx,
                        );
                        if lib_active {
                            if next_faved {
                                view.library_load_favorites(cx);
                            } else {
                                view.library.session.remove_favorite_local(&vid);
                                if view.library.session.active_tab == LibraryTab::Favorites
                                    && should_close_context_menu_on_library_item_removal(
                                        view.context_menu.target(),
                                        &vid,
                                    )
                                {
                                    view.close_video_context_menu(cx);
                                }
                                view.prune_shortcut_selection();
                                // 削除前 WAL スナップショット失効後、並走していた別動画追加も反映するため最新一覧を再同期する
                                view.library_load_favorites(cx);
                            }
                            if !normalize_library_search_query(&view.library.session.search_query)
                                .is_empty()
                            {
                                view.library_refresh_search_now(cx);
                            }
                        }
                        if currently_faved {
                            if let Some(snapshot) = removed_snapshot {
                                view.push_toast_with_action(
                                    t(view.lang, "library.favorite.removed").to_string(),
                                    ToastKind::Info,
                                    Some(t(view.lang, "library.undo").into()),
                                    Some(ToastAction::RestoreFavorite(snapshot)),
                                    NORMAL_TOAST_DURATION,
                                    cx,
                                );
                            } else {
                                view.push_toast(
                                    t(view.lang, "library.favorite.removed").to_string(),
                                    ToastKind::Info,
                                    cx,
                                );
                            }
                        } else {
                            view.push_toast(
                                t(view.lang, "library.favorite.added").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                        cx.notify();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.favorite.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.favorite.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    pub(in crate::shell) fn restore_favorite(
        &mut self,
        entry: FavoriteEntry,
        cx: &mut Context<Self>,
    ) {
        let vid = entry.video_id.clone();
        if !self.fav_in_flight.insert(vid.clone()) {
            return;
        }
        cx.notify();
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::library::favorite_restore(entry, &db, &meta_resolver).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.fav_in_flight.remove(&vid);
                match res {
                    Ok(Ok(())) => {
                        let resync_ids: Vec<u32> = view
                            .cards
                            .iter_mut()
                            .filter_map(|(&id, card)| {
                                (card.related.open
                                    && card.related.video_actions.on_fav_change(&vid, true))
                                .then_some(id)
                            })
                            .collect();
                        let need_feed = (view.feed.initialized || view.active_tab == NavTab::Feed)
                            && view.feed.video_actions.on_fav_change(&vid, true);
                        let need_search = (view.search.session.initialized
                            || view.active_tab == NavTab::Search)
                            && view.search.session.video_actions.on_fav_change(&vid, true);
                        let lib_active =
                            view.library.session.initialized || view.active_tab == NavTab::Library;
                        let need_lib = lib_active
                            && view.library.session.video_actions.on_fav_change(&vid, true);
                        view.refresh_video_action_snapshots(
                            resync_ids,
                            need_feed,
                            need_search,
                            need_lib,
                            cx,
                        );
                        if lib_active {
                            view.library_load_favorites(cx);
                            if !normalize_library_search_query(&view.library.session.search_query)
                                .is_empty()
                            {
                                view.library_refresh_search_now(cx);
                            }
                        }
                        view.push_toast(
                            t(view.lang, "library.restored").to_string(),
                            ToastKind::Success,
                            cx,
                        );
                        cx.notify();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.restoreFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.restoreFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    pub(in crate::shell) fn toggle_watch_later_for_source(
        &mut self,
        source: ContextMenuSource,
        video: VideoRef,
        currently_watch_later: bool,
        cx: &mut Context<Self>,
    ) {
        let vid = video.video_id.clone();
        if !self.watch_later_in_flight.insert(vid.clone()) {
            return;
        }
        cx.notify();
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = if currently_watch_later {
                let vid_req = vid.clone();
                rt.spawn(async move { workflow::library::watch_later_remove(&vid_req, &db).await })
                    .await
            } else {
                rt.spawn(async move {
                    workflow::library::watch_later_add(video, &db, &meta_resolver).await
                })
                .await
            };
            let _ = this.update(cx, |view, cx| {
                view.watch_later_in_flight.remove(&vid);
                match res {
                    Ok(Ok(())) => {
                        let next_wl = !currently_watch_later;
                        let _ = source;
                        let resync_ids: Vec<u32> = view
                            .cards
                            .iter_mut()
                            .filter_map(|(&id, card)| {
                                (card.related.open
                                    && card
                                        .related
                                        .video_actions
                                        .on_watch_later_change(&vid, next_wl))
                                .then_some(id)
                            })
                            .collect();
                        let need_feed = (view.feed.initialized || view.active_tab == NavTab::Feed)
                            && view.feed.video_actions.on_watch_later_change(&vid, next_wl);
                        let need_search = (view.search.session.initialized
                            || view.active_tab == NavTab::Search)
                            && view
                                .search
                                .session
                                .video_actions
                                .on_watch_later_change(&vid, next_wl);
                        let lib_active =
                            view.library.session.initialized || view.active_tab == NavTab::Library;
                        let need_lib = lib_active
                            && view
                                .library
                                .session
                                .video_actions
                                .on_watch_later_change(&vid, next_wl);
                        view.refresh_video_action_snapshots(
                            resync_ids,
                            need_feed,
                            need_search,
                            need_lib,
                            cx,
                        );
                        if lib_active {
                            if next_wl {
                                view.library_load_watch_later(cx);
                            } else {
                                view.library.session.remove_watch_later_local(&vid);
                                if view.library.session.active_tab == LibraryTab::WatchLater
                                    && should_close_context_menu_on_library_item_removal(
                                        view.context_menu.target(),
                                        &vid,
                                    )
                                {
                                    view.close_video_context_menu(cx);
                                }
                                view.prune_shortcut_selection();
                                // 削除前 WAL スナップショット失効後、並走していた別動画追加も反映するため最新一覧を再同期する
                                view.library_load_watch_later(cx);
                            }
                            if !normalize_library_search_query(&view.library.session.search_query)
                                .is_empty()
                            {
                                view.library_refresh_search_now(cx);
                            }
                        }
                        let msg_key = if currently_watch_later {
                            "library.watchLater.removed"
                        } else {
                            "library.watchLater.added"
                        };
                        view.push_toast(t(view.lang, msg_key).to_string(), ToastKind::Info, cx);
                        cx.notify();
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.watchLater.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.watchLater.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    /// 動画行からのキュー末尾追加（`MAX_QUEUE_ITEMS` 上限ガード `[PRG-002]`＋FIFO 永続化経路）。
    pub(in crate::shell) fn queue_add_video_ref(
        &mut self,
        video: VideoRef,
        cx: &mut Context<Self>,
    ) {
        match self.queue_store.queue_add(&video) {
            Ok(fx) => {
                self.apply_queue_effects(fx, cx);
                self.push_toast(t(self.lang, "queue.added").to_string(), ToastKind::Info, cx);
            }
            Err(_) => {
                let max_s = MAX_QUEUE_ITEMS.to_string();
                self.push_toast(
                    t_fmt(self.lang, "queue.limitExceeded", &[("max", &max_s)]),
                    ToastKind::Danger,
                    cx,
                );
            }
        }
        cx.notify();
    }

    /// 動画行からの「次に再生」追加（`MAX_QUEUE_ITEMS` 上限ガード `[PRG-002]`＋FIFO 永続化経路）。
    pub(in crate::shell) fn queue_play_next_video_ref(
        &mut self,
        video: VideoRef,
        cx: &mut Context<Self>,
    ) {
        match self.queue_store.queue_play_next(&video) {
            Ok(fx) => {
                self.apply_queue_effects(fx, cx);
                self.push_toast(
                    t(self.lang, "queue.addedNext").to_string(),
                    ToastKind::Info,
                    cx,
                );
            }
            Err(_) => {
                let max_s = MAX_QUEUE_ITEMS.to_string();
                self.push_toast(
                    t_fmt(self.lang, "queue.limitExceeded", &[("max", &max_s)]),
                    ToastKind::Danger,
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub(in crate::shell) fn toggle_live_wait(
        &mut self,
        video: VideoRef,
        currently_waiting: bool,
        cx: &mut Context<Self>,
    ) {
        let vid = video.video_id.clone();
        if !self.live_wait_in_flight.insert(vid.clone()) {
            return;
        }
        let title = video.title.clone();
        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let innertube = Arc::clone(&self.innertube);
        let live_wait = Arc::clone(&self.live_wait);
        let twitch = Arc::clone(&self.twitch_session);
        let event_sink = Arc::clone(&self.event_sink);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            if currently_waiting {
                let vid_req = vid.clone();
                let res = rt
                    .spawn(async move {
                        workflow::livewait::live_wait_remove(&vid_req, &db, event_sink.as_ref())
                            .await
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.live_wait_in_flight.remove(&vid);
                    match res {
                        Ok(Ok(())) => {
                            view.push_toast(
                                t(view.lang, "livewait.removed").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "livewait.removeFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "livewait.removeFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                });
            } else {
                let res = rt
                    .spawn(async move {
                        workflow::livewait::live_wait_add_with_twitch(
                            video,
                            &db,
                            &ytapi,
                            &innertube,
                            &live_wait,
                            event_sink.as_ref(),
                            Some(twitch.as_ref()),
                        )
                        .await
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.live_wait_in_flight.remove(&vid);
                    match res {
                        Ok(Ok(outcome)) => {
                            let key = wait_add_outcome_key(&outcome);
                            let msg = t_fmt(view.lang, key, &[("title", &title)]);
                            if matches!(outcome, LiveWaitAddOutcome::Live) {
                                view.push_toast_with_action(
                                    msg,
                                    ToastKind::Info,
                                    Some(t(view.lang, "livewait.playNow").into()),
                                    Some(ToastAction::PlayVideo(vid.clone())),
                                    NORMAL_TOAST_DURATION,
                                    cx,
                                );
                            } else {
                                view.push_toast(msg, ToastKind::Info, cx);
                            }
                        }
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "livewait.addFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "livewait.addFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                });
            }
        })
        .detach();
    }

    pub(in crate::shell) fn play_video_from_toast(
        &mut self,
        video_id: String,
        cx: &mut Context<Self>,
    ) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&video_id, false, None, None, &players, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(_)) => {
                    if view.navigate_on_play {
                        view.switch_tab_respecting_unsaved(NavTab::Play, cx);
                    }
                    cx.notify();
                }
                Ok(Err(e)) => {
                    view.push_play_error_toast(&e, "player.error", cx);
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }
}
