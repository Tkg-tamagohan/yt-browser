//! ライブラリ画面 `/library` 非同期ハンドラ・横断同期・コールバック配線・描画。

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{prelude::*, AnyElement, Context, Focusable, IntoElement, Window};
use ytb_core::model::{Playlist, PlaylistEntry, VideoRef, WatchHistory};
use ytb_core::workflow;

use crate::components::toast::{ToastAction, ToastKind};
use crate::components::video_context_menu::{
    should_close_context_menu_on_library_item_removal, should_close_context_menu_on_library_reload,
    should_close_context_menu_on_library_reset, ContextMenuSource, ContextMenuTrigger,
};
use crate::components::virtual_list::virtual_list;
use crate::i18n::{t, t_fmt};
use crate::logic::feed::{
    ordered_prefetch_indices, prefetch_window_for_visible, DEFAULT_PREFETCH_VISIBLE_COUNT,
};
use crate::logic::library::{
    normalize_library_search_query, LibraryTab, LIBRARY_HISTORY_PAGE_LIMIT,
    LIBRARY_SEARCH_DEBOUNCE_MS, LIBRARY_SEARCH_LIMIT,
};
use crate::logic::playlist::{
    video_ref_from_playlist_entry, BulkPlaylistOp, ListRefreshDecision, ListRefreshStep,
    PLAYLIST_ITEMS_PAGE_LIMIT,
};
use crate::logic::queue::{PersistJob, QueueEffects};
use crate::logic::shortcuts::{LibraryShortcutTab, ShortcutRowKey};
use crate::pages::library::{
    library_effective_width, library_playlist_items_effective_width, library_playlist_row_height,
    library_playlist_row_width_band, library_playlists_is_stacked, library_row_width_band,
    library_stats_is_narrow, library_virtual_row_height, render_library_favorite_row,
    render_library_history_load_more_row, render_library_history_row, render_library_page,
    render_library_playlist_item_row, render_library_playlist_load_more_row,
    render_library_search_row, render_library_watch_later_row, LibraryClickCb,
    LibraryPageCallbacks, LibraryPlaylistCallbacks, LibraryPlaylistRowCallbacks,
    LibraryRowCallbacks, LibraryRowRenderCtx, PlaylistQueueBadge, LIBRARY_PREFETCH_BUCKET_SIZE,
    LIBRARY_THUMB_PREFETCH_WINDOW,
};

use super::{
    fetch_video_action_snapshot, push_protected_thumb_urls, NavTab, ProtectedThumbScope, ShellView,
    NORMAL_TOAST_DURATION,
};

impl ShellView {
    // =========================================================================
    // Phase 4-6a ライブラリ画面 `/library` 配線・非同期ハンドラ・横断同期
    // =========================================================================

    /// `/library` タブ初回表示・復帰時および `RecvError::Lagged` 時に一覧と状態を同期する。
    pub(super) fn library_refresh_all(&mut self, cx: &mut Context<Self>) {
        self.library.session.initialized = true;
        self.library.session.reset_prefetch_buckets();
        self.library_load_history_initial(cx);
        self.library_load_favorites(cx);
        self.library_load_watch_later(cx);
        self.refresh_library_video_actions(cx);
        self.library_refresh_playlists(cx);
        if !normalize_library_search_query(&self.library.session.search_query).is_empty() {
            self.library_refresh_search_now(cx);
        }
        if self.library.session.active_tab == LibraryTab::Stats {
            self.library_load_stats(cx);
        }
        if self.library.session.active_tab == LibraryTab::Playlists {
            if let Some(pl_id) = self.library.session.playlist.selected_id {
                self.library_load_playlist_items_initial(pl_id, false, cx);
            }
        }
    }

    /// `/library` 内のサブタブを切り替える。
    pub(super) fn library_switch_tab(
        &mut self,
        tab: LibraryTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.blur_any_focused_text_input(window, cx);
        if should_close_context_menu_on_library_reset(self.context_menu.target.as_ref()) {
            self.close_video_context_menu(cx);
        }
        if !self.library.session.switch_tab(tab) {
            return;
        }
        self.clear_protected_thumbnail_keys();
        if self.library.session.playlist.renaming_id.is_some() {
            self.library.session.playlist.clear_rename();
            self.library
                .playlist_rename_input
                .update(cx, |i, cx| i.set_text("", cx));
        }
        if matches!(self.shortcut_selected, Some(ShortcutRowKey::Library(_, _))) {
            self.shortcut_selected = None;
        }
        match tab {
            LibraryTab::History => {
                self.library.session.history_prefetch_guard.clear();
                self.ensure_library_thumbnails_around(
                    LibraryTab::History,
                    0,
                    DEFAULT_PREFETCH_VISIBLE_COUNT,
                    cx,
                );
            }
            LibraryTab::Favorites => {
                self.library.session.favorites_prefetch_guard.clear();
                self.ensure_library_thumbnails_around(
                    LibraryTab::Favorites,
                    0,
                    DEFAULT_PREFETCH_VISIBLE_COUNT,
                    cx,
                );
            }
            LibraryTab::WatchLater => {
                self.library.session.watch_later_prefetch_guard.clear();
                self.ensure_library_thumbnails_around(
                    LibraryTab::WatchLater,
                    0,
                    DEFAULT_PREFETCH_VISIBLE_COUNT,
                    cx,
                );
            }
            LibraryTab::Search => {
                self.library.session.search_prefetch_guard.clear();
                self.ensure_library_thumbnails_around(
                    LibraryTab::Search,
                    0,
                    DEFAULT_PREFETCH_VISIBLE_COUNT,
                    cx,
                );
            }
            LibraryTab::Stats => {
                // 統計タブは開かれるたびに最新の履歴集計を取得する（LibraryStats.svelte 準拠）
                self.library_load_stats(cx);
            }
            LibraryTab::Playlists => {
                self.library.session.playlist.prefetch_guard.clear();
                self.ensure_library_thumbnails_around(
                    LibraryTab::Playlists,
                    0,
                    DEFAULT_PREFETCH_VISIBLE_COUNT,
                    cx,
                );
            }
        }
        cx.notify();
    }

    /// `/library` 内の可視タブ周辺サムネイルを有界先読みする（`render` 毎フレーム実行禁止）。
    pub(super) fn ensure_library_thumbnails_around(
        &mut self,
        tab: LibraryTab,
        anchor: usize,
        visible_count: usize,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab != NavTab::Library || self.library.session.active_tab != tab {
            return;
        }
        let vis_count = visible_count.max(1);
        let pending: Vec<(String, Option<String>)> = match tab {
            LibraryTab::History => {
                let len = self.library.session.history.len();
                if len == 0 {
                    return;
                }
                let anchor = anchor.min(len - 1);
                let visible_range = anchor..anchor.saturating_add(vis_count).min(len);
                let covered = prefetch_window_for_visible(
                    len,
                    anchor,
                    vis_count,
                    LIBRARY_THUMB_PREFETCH_WINDOW,
                );
                let indices =
                    ordered_prefetch_indices(len, anchor, vis_count, LIBRARY_THUMB_PREFETCH_WINDOW);
                self.library.session.history_prefetch_guard.record(
                    visible_range,
                    LIBRARY_PREFETCH_BUCKET_SIZE,
                    covered,
                );
                indices
                    .into_iter()
                    .filter_map(|idx| {
                        self.library
                            .session
                            .history
                            .get(idx)
                            .map(|h| (h.video_id.clone(), None))
                    })
                    .collect()
            }
            LibraryTab::Favorites => {
                let len = self.library.session.favorites.len();
                if len == 0 {
                    return;
                }
                let anchor = anchor.min(len - 1);
                let visible_range = anchor..anchor.saturating_add(vis_count).min(len);
                let covered = prefetch_window_for_visible(
                    len,
                    anchor,
                    vis_count,
                    LIBRARY_THUMB_PREFETCH_WINDOW,
                );
                let indices =
                    ordered_prefetch_indices(len, anchor, vis_count, LIBRARY_THUMB_PREFETCH_WINDOW);
                self.library.session.favorites_prefetch_guard.record(
                    visible_range,
                    LIBRARY_PREFETCH_BUCKET_SIZE,
                    covered,
                );
                indices
                    .into_iter()
                    .filter_map(|idx| {
                        self.library
                            .session
                            .favorites
                            .get(idx)
                            .map(|f| (f.video_id.clone(), f.thumbnail_url.clone()))
                    })
                    .collect()
            }
            LibraryTab::WatchLater => {
                let len = self.library.session.watch_later.len();
                if len == 0 {
                    return;
                }
                let anchor = anchor.min(len - 1);
                let visible_range = anchor..anchor.saturating_add(vis_count).min(len);
                let covered = prefetch_window_for_visible(
                    len,
                    anchor,
                    vis_count,
                    LIBRARY_THUMB_PREFETCH_WINDOW,
                );
                let indices =
                    ordered_prefetch_indices(len, anchor, vis_count, LIBRARY_THUMB_PREFETCH_WINDOW);
                self.library.session.watch_later_prefetch_guard.record(
                    visible_range,
                    LIBRARY_PREFETCH_BUCKET_SIZE,
                    covered,
                );
                indices
                    .into_iter()
                    .filter_map(|idx| {
                        self.library
                            .session
                            .watch_later
                            .get(idx)
                            .map(|w| (w.video_id.clone(), w.thumbnail_url.clone()))
                    })
                    .collect()
            }
            LibraryTab::Search => {
                let len = self.library.session.search_items.len();
                if len == 0 {
                    return;
                }
                let anchor = anchor.min(len - 1);
                let visible_range = anchor..anchor.saturating_add(vis_count).min(len);
                let covered = prefetch_window_for_visible(
                    len,
                    anchor,
                    vis_count,
                    LIBRARY_THUMB_PREFETCH_WINDOW,
                );
                let indices =
                    ordered_prefetch_indices(len, anchor, vis_count, LIBRARY_THUMB_PREFETCH_WINDOW);
                self.library.session.search_prefetch_guard.record(
                    visible_range,
                    LIBRARY_PREFETCH_BUCKET_SIZE,
                    covered,
                );
                indices
                    .into_iter()
                    .filter_map(|idx| {
                        self.library
                            .session
                            .search_items
                            .get(idx)
                            .map(|it| (it.video_id.clone(), it.thumbnail_url.clone()))
                    })
                    .collect()
            }
            LibraryTab::Playlists => {
                let len = self.library.session.playlist.items.len();
                if len == 0 {
                    return;
                }
                let anchor = anchor.min(len - 1);
                let visible_range = anchor..anchor.saturating_add(vis_count).min(len);
                let covered = prefetch_window_for_visible(
                    len,
                    anchor,
                    vis_count,
                    LIBRARY_THUMB_PREFETCH_WINDOW,
                );
                let indices =
                    ordered_prefetch_indices(len, anchor, vis_count, LIBRARY_THUMB_PREFETCH_WINDOW);
                self.library.session.playlist.prefetch_guard.record(
                    visible_range,
                    LIBRARY_PREFETCH_BUCKET_SIZE,
                    covered,
                );
                indices
                    .into_iter()
                    .filter_map(|idx| {
                        self.library
                            .session
                            .playlist
                            .items
                            .get(idx)
                            .map(|it| (it.video_id.clone(), it.thumbnail_url.clone()))
                    })
                    .collect()
            }
            LibraryTab::Stats => return,
        };
        for (video_id, thumb_url) in pending {
            self.ensure_thumbnail_fetch(&video_id, thumb_url.as_deref(), cx);
        }
    }

    /// `/library` の行アクション状態（お気に入り ID・プレイリスト一覧・あとで見る ID）を同期する。
    pub(super) fn refresh_library_video_actions(&mut self, cx: &mut Context<Self>) {
        let seq = self.library.session.video_actions.begin_load();
        let lists_req_before = self.library.session.playlist.lists_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt.spawn(fetch_video_action_snapshot(db)).await;
            if let Ok(Ok((fav_ids, playlists, wl_ids))) = res {
                let _ = this.update(cx, |view, cx| {
                    // プレイリスト一覧の先行取得応答が削除・並べ替え後の状態を巻き戻さないよう世代検査する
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
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    // ---- 視聴履歴タブ ----

    pub(super) fn library_load_history_initial(&mut self, cx: &mut Context<Self>) {
        let req = self.library.session.begin_history_load();
        let query = self.library.session.history_query.clone();
        self.spawn_library_history_initial(req, query, false, true, cx);
    }

    pub(super) fn library_on_history_query_change(
        &mut self,
        value: String,
        cx: &mut Context<Self>,
    ) {
        let debounce = !value.trim().is_empty();
        let req = self.library.session.set_history_query(value.clone());
        cx.notify();
        self.spawn_library_history_initial(req, value, debounce, false, cx);
    }

    pub(super) fn library_submit_history_search(&mut self, cx: &mut Context<Self>) {
        let value = self
            .library
            .history_search_input
            .read(cx)
            .text()
            .to_string();
        let req = self.library.session.set_history_query(value.clone());
        cx.notify();
        self.spawn_library_history_initial(req, value, false, false, cx);
    }

    fn spawn_library_history_initial(
        &mut self,
        req: u64,
        query: String,
        debounce: bool,
        same_filter: bool,
        cx: &mut Context<Self>,
    ) {
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            if debounce {
                let _ = rt
                    .spawn(async move {
                        tokio::time::sleep(Duration::from_millis(LIBRARY_SEARCH_DEBOUNCE_MS)).await;
                    })
                    .await;
                let still_current = this
                    .update(cx, |view, _| view.library.session.history_req == req)
                    .unwrap_or(false);
                if !still_current {
                    return;
                }
            }
            let res = rt
                .spawn(async move {
                    workflow::library::history_list(
                        None,
                        Some(query),
                        Some(LIBRARY_HISTORY_PAGE_LIMIT),
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(page)) => {
                        if view.library.apply_history_initial(req, page) {
                            if should_close_context_menu_on_library_reload(
                                view.context_menu.target.as_ref(),
                                view.library.session.active_tab == LibraryTab::History,
                                same_filter,
                                |vid| {
                                    view.library
                                        .session
                                        .history
                                        .iter()
                                        .any(|h| h.video_id == vid)
                                },
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::History,
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.finish_history_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.finish_history_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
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
    }

    fn library_load_more_history(&mut self, cx: &mut Context<Self>) {
        let Some((req, cursor, query)) = self.library.session.begin_history_load_more() else {
            return;
        };
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::library::history_list(
                        Some(cursor),
                        Some(query),
                        Some(LIBRARY_HISTORY_PAGE_LIMIT),
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(page)) => {
                        let prev_len = view.library.session.history.len();
                        if view.library.session.apply_history_load_more(req, page) {
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::History,
                                prev_len,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.finish_history_load_more_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.finish_history_load_more_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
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
    }

    fn library_remove_history(&mut self, video_id: String, cx: &mut Context<Self>) {
        if !self
            .library
            .session
            .history_in_flight
            .insert(video_id.clone())
        {
            return;
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let vid_req = video_id.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::library::history_remove(&vid_req, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.library.session.history_in_flight.remove(&video_id);
                match res {
                    Ok(Ok(removed_snapshot)) => {
                        let was_loading_initial = view.library.session.history_loading;
                        view.library.session.remove_history_local(&video_id);
                        if was_loading_initial {
                            // 先行していた削除前 WAL スナップショットの応答による復活を防ぐため再取得する
                            view.library_load_history_initial(cx);
                        }
                        if view.library.session.active_tab == LibraryTab::History
                            && should_close_context_menu_on_library_item_removal(
                                view.context_menu.target.as_ref(),
                                &video_id,
                            )
                        {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                        view.refresh_resume_hint_now(cx);
                        if view.library.session.active_tab == LibraryTab::Stats {
                            view.library_load_stats(cx);
                        }
                        if !normalize_library_search_query(&view.library.session.search_query)
                            .is_empty()
                        {
                            view.library_refresh_search_now(cx);
                        }
                        if let Some(snapshot) = removed_snapshot {
                            view.push_toast_with_action(
                                t(view.lang, "library.removed").to_string(),
                                ToastKind::Info,
                                Some(t(view.lang, "library.undo").into()),
                                Some(ToastAction::RestoreHistory(snapshot)),
                                NORMAL_TOAST_DURATION,
                                cx,
                            );
                        } else {
                            view.push_toast(
                                t(view.lang, "library.removed").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.removeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.removeFailed", &[("message", &msg)]),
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

    pub(super) fn restore_history(&mut self, entry: WatchHistory, cx: &mut Context<Self>) {
        let vid = entry.video_id.clone();
        if !self.library.session.history_in_flight.insert(vid.clone()) {
            return;
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::library::history_restore(entry, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.library.session.history_in_flight.remove(&vid);
                match res {
                    Ok(Ok(())) => {
                        view.library
                            .session
                            .history_removed_during_load
                            .remove(&vid);
                        view.refresh_resume_hint_now(cx);
                        if view.library.session.initialized || view.active_tab == NavTab::Library {
                            view.library_load_history_initial(cx);
                            if view.library.session.active_tab == LibraryTab::Stats {
                                view.library_load_stats(cx);
                            }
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
                cx.notify();
            });
        })
        .detach();
    }

    // ---- お気に入りタブ ----

    pub(super) fn library_load_favorites(&mut self, cx: &mut Context<Self>) {
        let req = self.library.session.begin_favorites_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::library::favorite_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(items)) => {
                        if view.library.session.apply_favorites(req, items) {
                            if should_close_context_menu_on_library_reload(
                                view.context_menu.target.as_ref(),
                                view.library.session.active_tab == LibraryTab::Favorites,
                                true,
                                |vid| {
                                    view.library
                                        .session
                                        .favorites
                                        .iter()
                                        .any(|f| f.video_id == vid)
                                },
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::Favorites,
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.favorites_req == req {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.favorites_req == req {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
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
    }

    fn library_remove_favorite(&mut self, video_id: String, cx: &mut Context<Self>) {
        let vref = self
            .library
            .session
            .favorites
            .iter()
            .find(|f| f.video_id == video_id)
            .map(crate::logic::library::video_ref_from_favorite)
            .unwrap_or(VideoRef {
                video_id,
                title: String::new(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            });
        self.toggle_favorite_for_source(ContextMenuSource::Library, vref, true, cx);
    }

    // ---- あとで見るタブ ----

    pub(super) fn library_load_watch_later(&mut self, cx: &mut Context<Self>) {
        let req = self.library.session.begin_watch_later_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::library::watch_later_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(items)) => {
                        if view.library.session.apply_watch_later(req, items) {
                            if should_close_context_menu_on_library_reload(
                                view.context_menu.target.as_ref(),
                                view.library.session.active_tab == LibraryTab::WatchLater,
                                true,
                                |vid| {
                                    view.library
                                        .session
                                        .watch_later
                                        .iter()
                                        .any(|w| w.video_id == vid)
                                },
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::WatchLater,
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.watch_later_req == req {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.watch_later_req == req {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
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
    }

    fn library_remove_watch_later(&mut self, video_id: String, cx: &mut Context<Self>) {
        let vref = self
            .library
            .session
            .watch_later
            .iter()
            .find(|w| w.video_id == video_id)
            .map(crate::logic::library::video_ref_from_watch_later)
            .unwrap_or(VideoRef {
                video_id,
                title: String::new(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            });
        self.toggle_watch_later_for_source(ContextMenuSource::Library, vref, true, cx);
    }

    // ---- 横断検索タブ ----

    pub(super) fn library_on_search_query_change(&mut self, value: String, cx: &mut Context<Self>) {
        let (req, maybe_q) = self.library.session.set_search_query(value);
        match maybe_q {
            None => {
                if self.library.session.active_tab == LibraryTab::Search
                    && should_close_context_menu_on_library_reset(self.context_menu.target.as_ref())
                {
                    self.close_video_context_menu(cx);
                }
                self.prune_shortcut_selection();
                cx.notify();
            }
            Some(q) => {
                cx.notify();
                self.spawn_library_search(req, q, true, false, cx);
            }
        }
    }

    pub(super) fn library_submit_search(&mut self, cx: &mut Context<Self>) {
        let value = self.library.cross_search_input.read(cx).text().to_string();
        let (req, maybe_q) = self.library.session.set_search_query(value);
        match maybe_q {
            None => {
                if self.library.session.active_tab == LibraryTab::Search
                    && should_close_context_menu_on_library_reset(self.context_menu.target.as_ref())
                {
                    self.close_video_context_menu(cx);
                }
                self.prune_shortcut_selection();
                cx.notify();
            }
            Some(q) => {
                cx.notify();
                self.spawn_library_search(req, q, false, false, cx);
            }
        }
    }

    pub(super) fn library_refresh_search_now(&mut self, cx: &mut Context<Self>) {
        let Some((req, q)) = self.library.session.begin_search_refresh() else {
            return;
        };
        self.spawn_library_search(req, q, false, true, cx);
    }

    fn spawn_library_search(
        &mut self,
        req: u64,
        query: String,
        debounce: bool,
        same_filter: bool,
        cx: &mut Context<Self>,
    ) {
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            if debounce {
                let _ = rt
                    .spawn(async move {
                        tokio::time::sleep(Duration::from_millis(LIBRARY_SEARCH_DEBOUNCE_MS)).await;
                    })
                    .await;
                let still_current = this
                    .update(cx, |view, _| view.library.session.search_req == req)
                    .unwrap_or(false);
                if !still_current {
                    return;
                }
            }
            let res = rt
                .spawn(async move {
                    workflow::library::library_search(&query, Some(LIBRARY_SEARCH_LIMIT), &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(items)) => {
                        if view.library.apply_search(req, items) {
                            if should_close_context_menu_on_library_reload(
                                view.context_menu.target.as_ref(),
                                view.library.session.active_tab == LibraryTab::Search,
                                same_filter,
                                |vid| {
                                    view.library
                                        .session
                                        .search_items
                                        .iter()
                                        .any(|it| it.video_id == vid)
                                },
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::Search,
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.finish_search_err(req) {
                            if view.library.session.active_tab == LibraryTab::Search
                                && should_close_context_menu_on_library_reset(
                                    view.context_menu.target.as_ref(),
                                )
                            {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.finish_search_err(req) {
                            if view.library.session.active_tab == LibraryTab::Search
                                && should_close_context_menu_on_library_reset(
                                    view.context_menu.target.as_ref(),
                                )
                            {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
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
    }

    // ---- 視聴統計タブ ----

    pub(super) fn library_load_stats(&mut self, cx: &mut Context<Self>) {
        let req = self.library.session.begin_stats_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::library::history_stats(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(stats)) => {
                        let _ = view.library.session.apply_stats(req, stats);
                    }
                    Ok(Err(e)) => {
                        if view.library.session.finish_stats_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.stats.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.finish_stats_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.stats.failed", &[("message", &msg)]),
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
    }

    fn library_reload_stats_manual(&mut self, cx: &mut Context<Self>) {
        if self.library.session.stats_loading {
            return;
        }
        self.library_load_stats(cx);
    }

    // ---- 動画再生（`player.navigate_on_play` 準拠） ----

    pub(super) fn library_play_item(
        &mut self,
        video_id: String,
        resume: bool,
        cx: &mut Context<Self>,
    ) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&video_id, resume, None, None, None, &players, &db)
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(_)) => {
                    if view.navigate_on_play && view.active_tab != NavTab::Play {
                        view.switch_tab_respecting_unsaved(NavTab::Play, cx);
                    }
                    cx.notify();
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "player.error", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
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

    // ---- プレイリストタブ（Phase 4-6b） ----

    /// 最新のプレイリスト一覧スナップショットを `/feed`・`/search`・展開中の全 `RelatedPanel` へ横断反映する。
    fn propagate_playlists_to_other_views(&mut self, playlists: &[Playlist]) {
        for card in self.cards.values_mut() {
            if card.related.open {
                card.related.video_actions.playlists = playlists.to_vec();
            }
        }
        if self.feed.initialized || self.active_tab == NavTab::Feed {
            self.feed.video_actions.playlists = playlists.to_vec();
        }
        if self.search.session.initialized || self.active_tab == NavTab::Search {
            self.search.session.video_actions.playlists = playlists.to_vec();
        }
    }

    /// プレイリスト一覧更新時に消滅したリネーム対象・選択中 ID を整合させ、他画面へ横断同期する。
    pub(super) fn reconcile_playlists_snapshot(
        &mut self,
        playlists: &[Playlist],
        cx: &mut Context<Self>,
    ) {
        if self
            .library
            .session
            .playlist
            .clear_stale_renaming_id(playlists)
        {
            self.library
                .playlist_rename_input
                .update(cx, |i, cx| i.set_text("", cx));
        }
        if let Some(sel_id) = self.library.session.playlist.selected_id {
            if !playlists.iter().any(|p| p.id == sel_id) {
                self.library.session.playlist.on_playlist_deleted(sel_id);
                if self.library.session.active_tab == LibraryTab::Playlists
                    && should_close_context_menu_on_library_reset(self.context_menu.target.as_ref())
                {
                    self.close_video_context_menu(cx);
                }
                self.prune_shortcut_selection();
            }
        }
        self.propagate_playlists_to_other_views(playlists);
    }

    /// 権威あるプレイリスト一覧スナップショットを `/library` および全画面へ反映する。
    fn apply_authoritative_playlists_snapshot(
        &mut self,
        playlists: Vec<Playlist>,
        cx: &mut Context<Self>,
    ) {
        self.reconcile_playlists_snapshot(&playlists, cx);
        self.library.session.video_actions.playlists = playlists;
    }

    /// プレイリスト一覧の直列化再取得（`refreshPlaylists` 準拠）。
    pub(super) fn library_refresh_playlists(&mut self, cx: &mut Context<Self>) {
        self.library_refresh_playlists_with_sync_fallback(None, cx);
    }

    fn library_refresh_playlists_with_sync_fallback(
        &mut self,
        sync_fallback: Option<(i64, Option<String>, u64)>,
        cx: &mut Context<Self>,
    ) {
        match self.library.session.playlist.request_list_refresh() {
            ListRefreshDecision::Start => {
                self.spawn_library_refresh_playlists_iter(sync_fallback, cx);
            }
            ListRefreshDecision::Coalesced | ListRefreshDecision::DeferredUntilListReorderDone => {}
        }
    }

    fn spawn_library_refresh_playlists_iter(
        &mut self,
        sync_fallback: Option<(i64, Option<String>, u64)>,
        cx: &mut Context<Self>,
    ) {
        let req = self.library.session.playlist.begin_list_refresh_iteration();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::playlist::playlist_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(list)) => {
                    let step = view
                        .library
                        .session
                        .playlist
                        .finish_list_refresh_iteration(req, true);
                    match step {
                        ListRefreshStep::AppliedAndDone => {
                            view.apply_authoritative_playlists_snapshot(list, cx);
                            cx.notify();
                        }
                        ListRefreshStep::AppliedAndRepeat => {
                            view.apply_authoritative_playlists_snapshot(list, cx);
                            cx.notify();
                            view.spawn_library_refresh_playlists_iter(None, cx);
                        }
                        ListRefreshStep::StaleRepeat => {
                            view.spawn_library_refresh_playlists_iter(sync_fallback, cx);
                        }
                        ListRefreshStep::ErrorDone => {}
                    }
                }
                Ok(Err(e)) => {
                    let _ = view
                        .library
                        .session
                        .playlist
                        .finish_list_refresh_iteration(req, false);
                    if let Some((pl_id, synced_at, before_snap)) = sync_fallback {
                        if view.library.session.playlist.lists_snapshot_seq == before_snap {
                            view.library
                                .session
                                .playlist
                                .commit_fallback_sync_timestamp();
                            let mut updated = view.library.session.video_actions.playlists.clone();
                            for p in &mut updated {
                                if p.id == pl_id {
                                    p.synced_at = synced_at.clone();
                                }
                            }
                            view.apply_authoritative_playlists_snapshot(updated, cx);
                        }
                    } else {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    cx.notify();
                }
                Err(e) => {
                    let _ = view
                        .library
                        .session
                        .playlist
                        .finish_list_refresh_iteration(req, false);
                    if let Some((pl_id, synced_at, before_snap)) = sync_fallback {
                        if view.library.session.playlist.lists_snapshot_seq == before_snap {
                            view.library
                                .session
                                .playlist
                                .commit_fallback_sync_timestamp();
                            let mut updated = view.library.session.video_actions.playlists.clone();
                            for p in &mut updated {
                                if p.id == pl_id {
                                    p.synced_at = synced_at.clone();
                                }
                            }
                            view.apply_authoritative_playlists_snapshot(updated, cx);
                        }
                    } else {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// `library://playlists_changed` 受信時の横断同期・タブ切替・選択同期。
    pub(super) fn on_library_playlists_changed_event(
        &mut self,
        changed: Option<Playlist>,
        cx: &mut Context<Self>,
    ) {
        self.refresh_all_open_related_video_actions(cx);
        self.library_refresh_playlists(cx);
        if let Some(pl) = changed {
            if self.active_tab == NavTab::Library {
                if self.library.session.switch_tab(LibraryTab::Playlists) {
                    self.clear_protected_thumbnail_keys();
                    if should_close_context_menu_on_library_reset(self.context_menu.target.as_ref())
                    {
                        self.close_video_context_menu(cx);
                    }
                    if matches!(self.shortcut_selected, Some(ShortcutRowKey::Library(_, _))) {
                        self.shortcut_selected = None;
                    }
                }
                self.library_select_playlist(pl.id, cx);
            }
        }
        cx.notify();
    }

    /// 共有 `VideoContextMenu` からのプレイリスト追加完了時に一覧と選択中項目を同期する。
    pub(super) fn library_on_playlist_item_added(
        &mut self,
        playlist_id: i64,
        cx: &mut Context<Self>,
    ) {
        self.library_refresh_playlists(cx);
        if !normalize_library_search_query(&self.library.session.search_query).is_empty() {
            self.library_refresh_search_now(cx);
        }
        if self.library.session.playlist.selected_id == Some(playlist_id) {
            self.library.session.playlist.items_req =
                self.library.session.playlist.items_req.wrapping_add(1);
            let req = self.library.session.playlist.items_req;
            let db = self.db.clone();
            let rt = self.rt_handle.clone();
            cx.spawn(async move |this, cx| {
                let res = rt
                    .spawn(
                        async move { workflow::playlist::playlist_items(playlist_id, &db).await },
                    )
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if let Ok(Ok(items)) = res {
                        if view
                            .library
                            .session
                            .playlist
                            .apply_full_items(req, playlist_id, items)
                        {
                            let valid_ids: std::collections::HashSet<&str> = view
                                .library
                                .session
                                .playlist
                                .items
                                .iter()
                                .map(|i| i.video_id.as_str())
                                .collect();
                            if should_close_context_menu_on_library_reload(
                                view.context_menu.target.as_ref(),
                                view.library.session.active_tab == LibraryTab::Playlists,
                                true,
                                |vid| valid_ids.contains(vid),
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::Playlists,
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
        }
    }

    pub(super) fn library_playlist_create(&mut self, cx: &mut Context<Self>) {
        let name = self
            .library
            .playlist_new_name_input
            .read(cx)
            .text()
            .trim()
            .to_string();
        if !self.library.session.playlist.can_create(&name) {
            return;
        }
        self.library.session.playlist.creating = true;
        cx.notify();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::playlist::playlist_create(&name, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.library.session.playlist.creating = false;
                match res {
                    Ok(Ok(pl)) => {
                        let pl_name = pl.name.clone();
                        view.library.session.playlist.on_playlist_created(pl.id);
                        view.library
                            .playlist_new_name_input
                            .update(cx, |i, cx| i.set_text("", cx));
                        view.library
                            .playlist_rename_input
                            .update(cx, |i, cx| i.set_text("", cx));
                        view.library.reset_playlist_items_scroll();
                        let mut next = view.library.session.video_actions.playlists.clone();
                        if !next.iter().any(|p| p.id == pl.id) {
                            next.push(pl);
                        }
                        view.apply_authoritative_playlists_snapshot(next, cx);
                        if view.library.session.active_tab == LibraryTab::Playlists
                            && should_close_context_menu_on_library_reset(
                                view.context_menu.target.as_ref(),
                            )
                        {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                        view.push_toast(
                            t_fmt(view.lang, "library.playlist.created", &[("name", &pl_name)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.createFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.createFailed",
                                &[("message", &msg)],
                            ),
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

    pub(super) fn library_playlist_import(&mut self, cx: &mut Context<Self>) {
        let url = self
            .library
            .playlist_import_url_input
            .read(cx)
            .text()
            .trim()
            .to_string();
        if !self.library.session.playlist.can_import(&url) {
            return;
        }
        let raw_name = self
            .library
            .playlist_import_name_input
            .read(cx)
            .text()
            .trim()
            .to_string();
        let name = if raw_name.is_empty() {
            None
        } else {
            Some(raw_name)
        };
        self.library.session.playlist.importing = true;
        cx.notify();

        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let pl = workflow::playlist::import_playlist(
                        &url,
                        name.as_deref(),
                        &ytapi,
                        &resolver,
                        &db,
                    )
                    .await?;
                    if pl.item_count > 0 {
                        meta_resolver.wake_now();
                    }
                    Ok::<Playlist, workflow::WorkflowError>(pl)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.library.session.playlist.importing = false;
                match res {
                    Ok(Ok(pl)) => {
                        let pl_id = pl.id;
                        let pl_name = pl.name.clone();
                        let count_s = pl.item_count.to_string();
                        view.library.session.playlist.on_playlist_imported(pl_id);
                        let mut next = view.library.session.video_actions.playlists.clone();
                        if !next.iter().any(|p| p.id == pl_id) {
                            next.push(pl);
                        }
                        view.apply_authoritative_playlists_snapshot(next, cx);
                        view.library
                            .playlist_import_url_input
                            .update(cx, |i, cx| i.set_text("", cx));
                        view.library
                            .playlist_import_name_input
                            .update(cx, |i, cx| i.set_text("", cx));
                        if !normalize_library_search_query(&view.library.session.search_query)
                            .is_empty()
                        {
                            view.library_refresh_search_now(cx);
                        }
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.imported",
                                &[("name", &pl_name), ("count", &count_s)],
                            ),
                            ToastKind::Success,
                            cx,
                        );
                        view.library_select_playlist(pl_id, cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.importFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.importFailed",
                                &[("message", &msg)],
                            ),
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

    pub(super) fn library_select_playlist(&mut self, playlist_id: i64, cx: &mut Context<Self>) {
        if self.library.session.active_tab == LibraryTab::Playlists {
            self.clear_protected_thumbnail_keys();
            if should_close_context_menu_on_library_reset(self.context_menu.target.as_ref()) {
                self.close_video_context_menu(cx);
            }
        }
        if self.library.session.playlist.renaming_id.is_some() {
            self.library
                .playlist_rename_input
                .update(cx, |i, cx| i.set_text("", cx));
        }
        self.library_load_playlist_items_initial(playlist_id, true, cx);
    }

    fn library_load_playlist_items_initial(
        &mut self,
        playlist_id: i64,
        reset_scroll: bool,
        cx: &mut Context<Self>,
    ) {
        let req = self.library.session.playlist.select_playlist(playlist_id);
        if reset_scroll {
            self.library.reset_playlist_items_scroll();
        }
        self.prune_shortcut_selection();
        cx.notify();

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_items_page(
                        playlist_id,
                        None,
                        Some(PLAYLIST_ITEMS_PAGE_LIMIT),
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(items)) => {
                    if view
                        .library
                        .session
                        .playlist
                        .apply_initial_items(req, playlist_id, items)
                    {
                        let valid_ids: std::collections::HashSet<&str> = view
                            .library
                            .session
                            .playlist
                            .items
                            .iter()
                            .map(|i| i.video_id.as_str())
                            .collect();
                        if should_close_context_menu_on_library_reload(
                            view.context_menu.target.as_ref(),
                            view.library.session.active_tab == LibraryTab::Playlists,
                            true,
                            |vid| valid_ids.contains(vid),
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                        view.ensure_library_thumbnails_around(
                            LibraryTab::Playlists,
                            0,
                            DEFAULT_PREFETCH_VISIBLE_COUNT,
                            cx,
                        );
                        cx.notify();
                    }
                }
                Ok(Err(e)) => {
                    if view.library.session.playlist.finish_items_err(req) {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                        cx.notify();
                    }
                }
                Err(e) => {
                    if view.library.session.playlist.finish_items_err(req) {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn library_playlist_begin_rename(
        &mut self,
        playlist_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.library.session.playlist.renaming_submitting {
            return;
        }
        let Some(name) = self
            .library
            .session
            .video_actions
            .playlists
            .iter()
            .find(|p| p.id == playlist_id)
            .map(|p| p.name.clone())
        else {
            return;
        };
        let _ = self.library.session.playlist.begin_rename(playlist_id);
        self.library
            .playlist_rename_input
            .update(cx, |i, cx| i.set_text(name, cx));
        let fh = self.library.playlist_rename_input.read(cx).focus_handle(cx);
        fh.focus(window);
        cx.notify();
    }

    pub(super) fn library_playlist_cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self
            .library
            .playlist_rename_input
            .read(cx)
            .has_marked_text()
        {
            return;
        }
        self.library.session.playlist.clear_rename();
        self.library
            .playlist_rename_input
            .update(cx, |i, cx| i.set_text("", cx));
        cx.notify();
    }

    pub(super) fn library_playlist_commit_rename(
        &mut self,
        playlist_id: i64,
        cx: &mut Context<Self>,
    ) {
        if self.library.session.playlist.renaming_submitting {
            return;
        }
        let current_name = self
            .library
            .session
            .video_actions
            .playlists
            .iter()
            .find(|p| p.id == playlist_id)
            .map(|p| p.name.clone());
        let name = self
            .library
            .playlist_rename_input
            .read(cx)
            .text()
            .trim()
            .to_string();
        if name.is_empty() || current_name.as_deref() == Some(name.as_str()) {
            self.library.session.playlist.clear_rename();
            self.library
                .playlist_rename_input
                .update(cx, |i, cx| i.set_text("", cx));
            cx.notify();
            return;
        }
        let edit_gen = self.library.session.playlist.renaming_edit_gen;
        self.library.session.playlist.renaming_submitting = true;
        cx.notify();

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let name_send = name.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_rename(playlist_id, &name_send, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                let same_session = view.library.session.playlist.renaming_id == Some(playlist_id)
                    && view.library.session.playlist.renaming_edit_gen == edit_gen;
                if same_session {
                    view.library.session.playlist.renaming_submitting = false;
                }
                match res {
                    Ok(Ok(())) => {
                        if view
                            .library
                            .session
                            .playlist
                            .on_playlist_renamed(playlist_id, edit_gen)
                        {
                            view.library
                                .playlist_rename_input
                                .update(cx, |i, cx| i.set_text("", cx));
                        }
                        let mut next = view.library.session.video_actions.playlists.clone();
                        for p in &mut next {
                            if p.id == playlist_id {
                                p.name = name.clone();
                            }
                        }
                        view.apply_authoritative_playlists_snapshot(next, cx);
                        view.push_toast(
                            t(view.lang, "library.playlist.renamed"),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.failed", &[("message", &msg)]),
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

    pub(super) fn library_playlist_delete(&mut self, playlist_id: i64, cx: &mut Context<Self>) {
        if !self
            .library
            .session
            .playlist
            .deleting_playlist_ids
            .insert(playlist_id)
        {
            return;
        }
        cx.notify();

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::playlist::playlist_delete(playlist_id, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.library
                    .session
                    .playlist
                    .deleting_playlist_ids
                    .remove(&playlist_id);
                match res {
                    Ok(Ok(())) => {
                        // 対象プレイリストのキューを消滅させる（FR-26）
                        let fx = view.queue_store.discard_queue(Some(playlist_id));
                        view.apply_queue_effects(fx, cx);
                        let was_renaming =
                            view.library.session.playlist.renaming_id == Some(playlist_id);
                        let cleared_sel = view
                            .library
                            .session
                            .playlist
                            .on_playlist_deleted(playlist_id);
                        if was_renaming {
                            view.library
                                .playlist_rename_input
                                .update(cx, |i, cx| i.set_text("", cx));
                        }
                        let next: Vec<Playlist> = view
                            .library
                            .session
                            .video_actions
                            .playlists
                            .iter()
                            .filter(|p| p.id != playlist_id)
                            .cloned()
                            .collect();
                        view.apply_authoritative_playlists_snapshot(next, cx);
                        if cleared_sel {
                            if view.library.session.active_tab == LibraryTab::Playlists
                                && should_close_context_menu_on_library_reset(
                                    view.context_menu.target.as_ref(),
                                )
                            {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                        }
                        if !normalize_library_search_query(&view.library.session.search_query)
                            .is_empty()
                        {
                            view.library_refresh_search_now(cx);
                        }
                        view.push_toast(
                            t(view.lang, "library.playlist.deleted"),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.deleteFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.deleteFailed",
                                &[("message", &msg)],
                            ),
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

    pub(super) fn library_playlist_move_list(
        &mut self,
        index: usize,
        dir: isize,
        cx: &mut Context<Self>,
    ) {
        let total = self.library.session.video_actions.playlists.len();
        if !self
            .library
            .session
            .playlist
            .can_move_list(index, dir, total)
        {
            return;
        }
        let to = (index as isize + dir) as usize;
        let mut lists = self.library.session.video_actions.playlists.clone();
        if !self
            .library
            .session
            .playlist
            .apply_local_list_move(&mut lists, index, to)
        {
            return;
        }
        self.apply_authoritative_playlists_snapshot(lists, cx);
        cx.notify();
        self.library_playlist_persist_list_order(cx);
    }

    fn library_playlist_persist_list_order(&mut self, cx: &mut Context<Self>) {
        if self.library.session.playlist.list_reorder_busy {
            self.library.session.playlist.list_reorder_again = true;
            return;
        }
        self.library.session.playlist.list_reorder_busy = true;
        self.library.session.playlist.list_reorder_again = false;
        cx.notify();
        self.spawn_library_persist_list_order_iter(cx);
    }

    fn spawn_library_persist_list_order_iter(&mut self, cx: &mut Context<Self>) {
        self.library.session.playlist.list_reorder_again = false;
        let ids: Vec<i64> = self
            .library
            .session
            .video_actions
            .playlists
            .iter()
            .map(|p| p.id)
            .collect();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::playlist::playlist_reorder_lists(&ids, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(())) => {
                    if view.library.session.playlist.list_reorder_again {
                        view.spawn_library_persist_list_order_iter(cx);
                    } else {
                        let need_refresh = view.library.session.playlist.on_list_reorder_finished();
                        if need_refresh {
                            view.library_refresh_playlists(cx);
                        }
                        cx.notify();
                    }
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(
                            view.lang,
                            "library.playlist.reorderFailed",
                            &[("message", &msg)],
                        ),
                        ToastKind::Danger,
                        cx,
                    );
                    let _ = view.library.session.playlist.on_list_reorder_finished();
                    view.library_refresh_playlists(cx);
                    cx.notify();
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(
                            view.lang,
                            "library.playlist.reorderFailed",
                            &[("message", &msg)],
                        ),
                        ToastKind::Danger,
                        cx,
                    );
                    let _ = view.library.session.playlist.on_list_reorder_finished();
                    view.library_refresh_playlists(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn library_playlist_sync(&mut self, cx: &mut Context<Self>) {
        let Some(pl_id) = self.library.session.playlist.selected_id else {
            return;
        };
        let Some((mut_before, snap_before)) = self.library.session.playlist.begin_sync(pl_id)
        else {
            return;
        };
        cx.notify();

        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_sync(pl_id, &ytapi, &resolver, &db, &meta_resolver)
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(outcome)) => {
                    let added_count = outcome.added_count;
                    let pl_name = outcome.playlist.name.clone();
                    if view
                        .library
                        .session
                        .playlist
                        .should_refresh_lists_after_sync(pl_id, mut_before, snap_before)
                    {
                        let before_snap = view.library.session.playlist.lists_snapshot_seq;
                        view.library_refresh_playlists_with_sync_fallback(
                            Some((
                                outcome.playlist.id,
                                outcome.playlist.synced_at.clone(),
                                before_snap,
                            )),
                            cx,
                        );
                    } else {
                        view.library.session.playlist.commit_direct_sync_snapshot();
                        let mut next = view.library.session.video_actions.playlists.clone();
                        for p in &mut next {
                            if p.id == outcome.playlist.id {
                                *p = outcome.playlist.clone();
                            }
                        }
                        view.apply_authoritative_playlists_snapshot(next, cx);
                    }
                    if added_count > 0 {
                        let count_s = added_count.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.synced",
                                &[("name", &pl_name), ("count", &count_s)],
                            ),
                            ToastKind::Success,
                            cx,
                        );
                        if !normalize_library_search_query(&view.library.session.search_query)
                            .is_empty()
                        {
                            view.library_refresh_search_now(cx);
                        }
                    } else {
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.syncedNoChanges",
                                &[("name", &pl_name)],
                            ),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    if view
                        .library
                        .session
                        .playlist
                        .should_reload_items_after_sync(pl_id, added_count)
                    {
                        let page_limit = view
                            .library
                            .session
                            .playlist
                            .sync_reload_page_limit(added_count);
                        view.library.session.playlist.items_req =
                            view.library.session.playlist.items_req.wrapping_add(1);
                        let req = view.library.session.playlist.items_req;
                        view.library.session.playlist.sync_reloading = true;
                        let db_reload = view.db.clone();
                        let rt_reload = view.rt_handle.clone();
                        cx.spawn(async move |this2, cx2| {
                            let reload_res = rt_reload
                                .spawn(async move {
                                    workflow::playlist::playlist_items_page(
                                        pl_id, None, page_limit, &db_reload,
                                    )
                                    .await
                                })
                                .await;
                            let _ = this2.update(cx2, |v, cx| {
                                v.library.session.playlist.sync_reloading = false;
                                if v.library.session.playlist.syncing_id == Some(pl_id) {
                                    v.library.session.playlist.syncing_id = None;
                                }
                                if let Ok(Ok(items)) = reload_res {
                                    if v.library
                                        .session
                                        .playlist
                                        .apply_sync_reloaded_items(req, pl_id, page_limit, items)
                                    {
                                        let valid_ids: std::collections::HashSet<&str> = v
                                            .library
                                            .session
                                            .playlist
                                            .items
                                            .iter()
                                            .map(|i| i.video_id.as_str())
                                            .collect();
                                        if should_close_context_menu_on_library_reload(
                                            v.context_menu.target.as_ref(),
                                            v.library.session.active_tab == LibraryTab::Playlists,
                                            true,
                                            |vid| valid_ids.contains(vid),
                                        ) {
                                            v.close_video_context_menu(cx);
                                        }
                                        v.prune_shortcut_selection();
                                        v.ensure_library_thumbnails_around(
                                            LibraryTab::Playlists,
                                            0,
                                            DEFAULT_PREFETCH_VISIBLE_COUNT,
                                            cx,
                                        );
                                    }
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    } else {
                        view.library.session.playlist.syncing_id = None;
                    }
                    cx.notify();
                }
                Ok(Err(e)) => {
                    view.library.session.playlist.syncing_id = None;
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(
                            view.lang,
                            "library.playlist.syncFailed",
                            &[("message", &msg)],
                        ),
                        ToastKind::Danger,
                        cx,
                    );
                    cx.notify();
                }
                Err(e) => {
                    view.library.session.playlist.syncing_id = None;
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(
                            view.lang,
                            "library.playlist.syncFailed",
                            &[("message", &msg)],
                        ),
                        ToastKind::Danger,
                        cx,
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn library_playlist_load_more_items(&mut self, cx: &mut Context<Self>) {
        let Some(pl_id) = self.library.session.playlist.selected_id else {
            return;
        };
        let Some((req, tail_pos)) = self.library.session.playlist.begin_load_more(pl_id) else {
            return;
        };
        cx.notify();

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_items_page(
                        pl_id,
                        tail_pos,
                        Some(PLAYLIST_ITEMS_PAGE_LIMIT),
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(items)) => {
                        let prev_len = view.library.session.playlist.items.len();
                        if view
                            .library
                            .session
                            .playlist
                            .apply_load_more(req, pl_id, items)
                        {
                            view.ensure_library_thumbnails_around(
                                LibraryTab::Playlists,
                                prev_len,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if view.library.session.playlist.finish_load_more_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        if view.library.session.playlist.finish_load_more_err(req) {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "library.failed", &[("message", &msg)]),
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
    }

    pub(super) fn library_playlist_move_item(
        &mut self,
        index: usize,
        dir: isize,
        cx: &mut Context<Self>,
    ) {
        if !self.library.session.playlist.can_move_item(index, dir) {
            return;
        }
        let to = (index as isize + dir) as usize;
        if !self
            .library
            .session
            .playlist
            .apply_local_item_move(index, to)
        {
            return;
        }
        cx.notify();
        self.library_playlist_persist_item_order(cx);
    }

    fn library_playlist_persist_item_order(&mut self, cx: &mut Context<Self>) {
        if self.library.session.playlist.selected_id.is_none()
            || self.library.session.playlist.sort_busy
        {
            return;
        }
        if self.library.session.playlist.reorder_busy {
            self.library.session.playlist.reorder_again = true;
            return;
        }
        self.library.session.playlist.reorder_busy = true;
        self.library.session.playlist.reorder_again = false;
        cx.notify();
        self.spawn_library_persist_item_order_iter(cx);
    }

    fn spawn_library_persist_item_order_iter(&mut self, cx: &mut Context<Self>) {
        self.library.session.playlist.reorder_again = false;
        let Some(pl_id) = self.library.session.playlist.selected_id else {
            self.finish_playlist_item_reorder(cx);
            return;
        };

        // 未取得の末尾があれば先に全件取得してから playlist_reorder を呼ぶ（ensure_all_items_loaded）
        if let Some((all_req, tail_pos)) =
            self.library.session.playlist.begin_ensure_all_items(pl_id)
        {
            let db = self.db.clone();
            let rt = self.rt_handle.clone();
            cx.spawn(async move |this, cx| {
                let res = rt
                    .spawn(async move {
                        workflow::playlist::playlist_items_page(pl_id, tail_pos, None, &db).await
                    })
                    .await;
                let _ = this.update(cx, |view, cx| match res {
                    Ok(Ok(tail_items)) => {
                        if view
                            .library
                            .session
                            .playlist
                            .apply_ensure_all_items(all_req, pl_id, tail_items)
                        {
                            view.spawn_library_persist_item_order_save(pl_id, cx);
                        } else {
                            view.library.session.playlist.sort_pending_after_reorder = None;
                            view.library.session.playlist.reorder_busy = false;
                            view.library.session.playlist.reorder_again = false;
                            view.library.session.playlist.sort_busy = false;
                            if view.library.session.playlist.selected_id == Some(pl_id) {
                                view.refetch_full_playlist_items(pl_id, cx);
                            }
                            cx.notify();
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.reorderFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                        view.library.session.playlist.sort_pending_after_reorder = None;
                        view.library.session.playlist.reorder_busy = false;
                        view.library.session.playlist.reorder_again = false;
                        view.library.session.playlist.sort_busy = false;
                        if view.library.session.playlist.selected_id == Some(pl_id) {
                            view.refetch_full_playlist_items(pl_id, cx);
                        }
                        cx.notify();
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.reorderFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                        view.library.session.playlist.sort_pending_after_reorder = None;
                        view.library.session.playlist.reorder_busy = false;
                        view.library.session.playlist.reorder_again = false;
                        view.library.session.playlist.sort_busy = false;
                        if view.library.session.playlist.selected_id == Some(pl_id) {
                            view.refetch_full_playlist_items(pl_id, cx);
                        }
                        cx.notify();
                    }
                });
            })
            .detach();
        } else {
            self.spawn_library_persist_item_order_save(pl_id, cx);
        }
    }

    fn spawn_library_persist_item_order_save(&mut self, pl_id: i64, cx: &mut Context<Self>) {
        let video_ids: Vec<String> = self
            .library
            .session
            .playlist
            .items
            .iter()
            .map(|i| i.video_id.clone())
            .collect();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res =
                rt.spawn(async move {
                    workflow::playlist::playlist_reorder(pl_id, &video_ids, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(())) => {
                    if view.library.session.playlist.reorder_again {
                        view.spawn_library_persist_item_order_iter(cx);
                    } else {
                        view.finish_playlist_item_reorder(cx);
                    }
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(
                            view.lang,
                            "library.playlist.reorderFailed",
                            &[("message", &msg)],
                        ),
                        ToastKind::Danger,
                        cx,
                    );
                    view.library.session.playlist.sort_pending_after_reorder = None;
                    view.library.session.playlist.reorder_busy = false;
                    view.library.session.playlist.reorder_again = false;
                    view.library.session.playlist.sort_busy = false;
                    if view.library.session.playlist.selected_id == Some(pl_id) {
                        view.refetch_full_playlist_items(pl_id, cx);
                    }
                    cx.notify();
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(
                            view.lang,
                            "library.playlist.reorderFailed",
                            &[("message", &msg)],
                        ),
                        ToastKind::Danger,
                        cx,
                    );
                    view.library.session.playlist.sort_pending_after_reorder = None;
                    view.library.session.playlist.reorder_busy = false;
                    view.library.session.playlist.reorder_again = false;
                    view.library.session.playlist.sort_busy = false;
                    if view.library.session.playlist.selected_id == Some(pl_id) {
                        view.refetch_full_playlist_items(pl_id, cx);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn finish_playlist_item_reorder(&mut self, cx: &mut Context<Self>) {
        self.library.session.playlist.reorder_busy = false;
        self.library.session.playlist.reorder_again = false;
        if let Some((pending_pl, pending_op)) = self
            .library
            .session
            .playlist
            .sort_pending_after_reorder
            .take()
        {
            self.execute_playlist_bulk_op(pending_pl, pending_op, cx);
        } else {
            cx.notify();
        }
    }

    fn refetch_full_playlist_items(&mut self, pl_id: i64, cx: &mut Context<Self>) {
        self.library.session.playlist.items_req =
            self.library.session.playlist.items_req.wrapping_add(1);
        let req = self.library.session.playlist.items_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::playlist::playlist_items(pl_id, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Ok(Ok(items)) = res {
                    if view
                        .library
                        .session
                        .playlist
                        .apply_full_items(req, pl_id, items)
                    {
                        let valid_ids: std::collections::HashSet<&str> = view
                            .library
                            .session
                            .playlist
                            .items
                            .iter()
                            .map(|i| i.video_id.as_str())
                            .collect();
                        if should_close_context_menu_on_library_reload(
                            view.context_menu.target.as_ref(),
                            view.library.session.active_tab == LibraryTab::Playlists,
                            true,
                            |vid| valid_ids.contains(vid),
                        ) {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                        view.ensure_library_thumbnails_around(
                            LibraryTab::Playlists,
                            0,
                            DEFAULT_PREFETCH_VISIBLE_COUNT,
                            cx,
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn library_playlist_bulk_op(&mut self, op: BulkPlaylistOp, cx: &mut Context<Self>) {
        let Some(pl_id) = self.library.session.playlist.selected_id else {
            return;
        };
        if !self.library.session.playlist.can_bulk_op(pl_id) {
            return;
        }
        self.library.session.playlist.sort_busy = true;
        cx.notify();
        if self.library.session.playlist.reorder_busy {
            self.library.session.playlist.sort_pending_after_reorder = Some((pl_id, op));
            return;
        }
        self.execute_playlist_bulk_op(pl_id, op, cx);
    }

    fn execute_playlist_bulk_op(&mut self, pl_id: i64, op: BulkPlaylistOp, cx: &mut Context<Self>) {
        if self.library.session.playlist.selected_id != Some(pl_id)
            || self.library.session.playlist.syncing_id == Some(pl_id)
        {
            self.library.session.playlist.sort_busy = false;
            cx.notify();
            return;
        }
        self.library.session.playlist.items_req =
            self.library.session.playlist.items_req.wrapping_add(1);
        let req = self.library.session.playlist.items_req;
        let done_key = match op {
            BulkPlaylistOp::SortByPublished => "library.playlist.sorted",
            BulkPlaylistOp::Reverse => "library.playlist.reversed",
        };
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    match op {
                        BulkPlaylistOp::SortByPublished => {
                            workflow::playlist::playlist_sort(pl_id, &db).await?;
                        }
                        BulkPlaylistOp::Reverse => {
                            workflow::playlist::playlist_reverse(pl_id, &db).await?;
                        }
                    }
                    workflow::playlist::playlist_items(pl_id, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.library.session.playlist.sort_busy = false;
                match res {
                    Ok(Ok(items)) => {
                        if view
                            .library
                            .session
                            .playlist
                            .apply_full_items(req, pl_id, items)
                        {
                            let valid_ids: std::collections::HashSet<&str> = view
                                .library
                                .session
                                .playlist
                                .items
                                .iter()
                                .map(|i| i.video_id.as_str())
                                .collect();
                            if should_close_context_menu_on_library_reload(
                                view.context_menu.target.as_ref(),
                                view.library.session.active_tab == LibraryTab::Playlists,
                                true,
                                |vid| valid_ids.contains(vid),
                            ) {
                                view.close_video_context_menu(cx);
                            }
                            view.prune_shortcut_selection();
                            view.ensure_library_thumbnails_around(
                                LibraryTab::Playlists,
                                0,
                                DEFAULT_PREFETCH_VISIBLE_COUNT,
                                cx,
                            );
                            view.push_toast(t(view.lang, done_key), ToastKind::Success, cx);
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.reorderFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.reorderFailed",
                                &[("message", &msg)],
                            ),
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

    pub(super) fn library_playlist_queue_stop(&mut self, playlist_id: i64, cx: &mut Context<Self>) {
        let fx = self.queue_store.queue_stop(Some(playlist_id));
        self.apply_queue_effects(fx, cx);
        cx.notify();
    }

    pub(super) fn library_playlist_play_queue(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(pl_id) = self.library.session.playlist.selected_id else {
            return;
        };
        if self.library.session.playlist.play_queue_busy {
            return;
        }
        self.library.session.playlist.play_queue_busy = true;
        cx.notify();

        if let Some((all_req, tail_pos)) =
            self.library.session.playlist.begin_ensure_all_items(pl_id)
        {
            let db = self.db.clone();
            let rt = self.rt_handle.clone();
            cx.spawn(async move |this, cx| {
                let res = rt
                    .spawn(async move {
                        workflow::playlist::playlist_items_page(pl_id, tail_pos, None, &db).await
                    })
                    .await;
                let _ = this.update(cx, |view, cx| match res {
                    Ok(Ok(tail_items)) => {
                        if view
                            .library
                            .session
                            .playlist
                            .apply_ensure_all_items(all_req, pl_id, tail_items)
                        {
                            view.launch_playlist_queue_from(pl_id, index, cx);
                        } else {
                            view.library.session.playlist.play_queue_busy = false;
                            cx.notify();
                        }
                    }
                    Ok(Err(e)) => {
                        view.library.session.playlist.play_queue_busy = false;
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                        cx.notify();
                    }
                    Err(e) => {
                        view.library.session.playlist.play_queue_busy = false;
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                        cx.notify();
                    }
                });
            })
            .detach();
        } else {
            self.launch_playlist_queue_from(pl_id, index, cx);
        }
    }

    fn launch_playlist_queue_from(&mut self, pl_id: i64, index: usize, cx: &mut Context<Self>) {
        if self.library.session.playlist.selected_id != Some(pl_id) {
            self.library.session.playlist.play_queue_busy = false;
            cx.notify();
            return;
        }
        let items = self.library.session.playlist.items.clone();
        let Some(target) = items.get(index) else {
            self.library.session.playlist.play_queue_busy = false;
            cx.notify();
            return;
        };
        let target_vid = target.video_id.clone();
        let pl_name = self
            .library
            .session
            .video_actions
            .playlists
            .iter()
            .find(|p| p.id == pl_id)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let running_id = self
            .queue_store
            .queue_at(Some(pl_id))
            .and_then(|q| q.instance_id);

        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    if let Some(inst_id) = running_id {
                        workflow::player::player_switch(
                            inst_id,
                            &target_vid,
                            true,
                            None,
                            &players,
                            &db,
                        )
                        .await?;
                        Ok::<u32, workflow::WorkflowError>(inst_id)
                    } else {
                        workflow::player::play_video(
                            &target_vid,
                            true,
                            None,
                            None,
                            None,
                            &players,
                            &db,
                        )
                        .await
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.library.session.playlist.play_queue_busy = false;
                match res {
                    Ok(Ok(instance_id)) => {
                        if view
                            .library
                            .session
                            .video_actions
                            .playlists
                            .iter()
                            .any(|p| p.id == pl_id)
                        {
                            let mut entries = Vec::with_capacity(items.len());
                            let mut latest_save_temp: Option<PersistJob> = None;
                            let mut batched_meta_fx = QueueEffects::default();
                            for it in &items {
                                let vref = video_ref_from_playlist_entry(it);
                                let meta_fx = view.queue_store.remember_meta(&vref);
                                for job in meta_fx.persist_jobs {
                                    if matches!(job, PersistJob::SaveTemp { .. }) {
                                        latest_save_temp = Some(job);
                                    } else {
                                        batched_meta_fx.persist_jobs.push(job);
                                    }
                                }
                                batched_meta_fx.arm_targets.extend(meta_fx.arm_targets);
                                entries.push(view.queue_store.new_entry(it.video_id.clone()));
                            }
                            if let Some(save_temp) = latest_save_temp {
                                batched_meta_fx.persist_jobs.push(save_temp);
                            }
                            if !batched_meta_fx.persist_jobs.is_empty()
                                || !batched_meta_fx.arm_targets.is_empty()
                            {
                                view.apply_queue_effects(batched_meta_fx, cx);
                            }
                            let fx = view.queue_store.start_queue(
                                Some(pl_id),
                                pl_name,
                                entries,
                                index,
                                instance_id,
                            );
                            view.apply_queue_effects(fx, cx);
                        }
                        if view.navigate_on_play {
                            view.switch_tab_respecting_unsaved(NavTab::Play, cx);
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.queueFailed",
                                &[("message", &msg)],
                            ),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "library.playlist.queueFailed",
                                &[("message", &msg)],
                            ),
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

    pub(super) fn library_playlist_remove_item(
        &mut self,
        entry: PlaylistEntry,
        cx: &mut Context<Self>,
    ) {
        let Some(pl_id) = self.library.session.playlist.selected_id else {
            return;
        };
        let vid = entry.video_id.clone();
        if !self.library.session.playlist.can_remove_item(pl_id, &vid) {
            return;
        }
        let key = (pl_id, vid.clone());
        if !self
            .library
            .session
            .playlist
            .item_mut_in_flight
            .insert(key.clone())
        {
            return;
        }
        cx.notify();

        let fallback_pos = entry.position;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::playlist::playlist_remove(pl_id, &vid, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.library
                    .session
                    .playlist
                    .item_mut_in_flight
                    .remove(&key);
                match res {
                    Ok(Ok(removed)) => {
                        let removed_pos =
                            removed.as_ref().map(|r| r.position).unwrap_or(fallback_pos);
                        let outcome = view.library.session.playlist.apply_remove_item_local(
                            pl_id,
                            &key.1,
                            removed_pos,
                        );
                        if removed.is_some() {
                            let mut next = view.library.session.video_actions.playlists.clone();
                            for p in &mut next {
                                if p.id == pl_id {
                                    p.item_count = p.item_count.saturating_sub(1);
                                }
                            }
                            view.apply_authoritative_playlists_snapshot(next, cx);
                        } else {
                            view.library_refresh_playlists(cx);
                        }
                        if view.library.session.active_tab == LibraryTab::Playlists
                            && view.library.session.playlist.selected_id == Some(pl_id)
                            && should_close_context_menu_on_library_item_removal(
                                view.context_menu.target.as_ref(),
                                &key.1,
                            )
                        {
                            view.close_video_context_menu(cx);
                        }
                        view.prune_shortcut_selection();
                        if outcome.needs_initial_refetch
                            && view.library.session.playlist.selected_id == Some(pl_id)
                        {
                            view.library_load_playlist_items_initial(pl_id, false, cx);
                        }
                        if !normalize_library_search_query(&view.library.session.search_query)
                            .is_empty()
                        {
                            view.library_refresh_search_now(cx);
                        }
                        if let Some(snapshot) = removed {
                            view.push_toast_with_action(
                                t(view.lang, "library.removed"),
                                ToastKind::Info,
                                Some(t(view.lang, "library.undo").into()),
                                Some(ToastAction::RestorePlaylistItem {
                                    playlist_id: pl_id,
                                    entry: snapshot,
                                    lowered_tail_on_remove: outcome.lowered_tail_on_remove,
                                }),
                                Duration::from_secs(8),
                                cx,
                            );
                        } else {
                            view.push_toast(t(view.lang, "library.removed"), ToastKind::Info, cx);
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.removeFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.removeFailed", &[("message", &msg)]),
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

    pub(super) fn library_playlist_restore_item(
        &mut self,
        playlist_id: i64,
        entry: PlaylistEntry,
        lowered_tail_on_remove: bool,
        cx: &mut Context<Self>,
    ) {
        let key = (playlist_id, entry.video_id.clone());
        if !self
            .library
            .session
            .playlist
            .item_mut_in_flight
            .insert(key.clone())
        {
            return;
        }
        cx.notify();

        let snapshot_before = self.library.session.playlist.lists_snapshot_seq;
        let removed_pos = entry.position;
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_item_restore(
                        playlist_id,
                        entry,
                        &db,
                        &meta_resolver,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.library
                    .session
                    .playlist
                    .item_mut_in_flight
                    .remove(&key);
                match res {
                    Ok(Ok(restored)) => {
                        let outcome = view.library.session.playlist.apply_restored_item_local(
                            playlist_id,
                            restored,
                            removed_pos,
                            lowered_tail_on_remove,
                            snapshot_before,
                        );
                        if outcome.needs_refresh_lists {
                            view.library_refresh_playlists(cx);
                        } else {
                            let mut next = view.library.session.video_actions.playlists.clone();
                            for p in &mut next {
                                if p.id == playlist_id {
                                    p.item_count = p.item_count.saturating_add(1);
                                }
                            }
                            view.apply_authoritative_playlists_snapshot(next, cx);
                        }
                        if view.library.session.playlist.selected_id == Some(playlist_id) {
                            if outcome.needs_initial_refetch {
                                view.library_load_playlist_items_initial(playlist_id, false, cx);
                            } else if view.library.session.playlist.sync_reloading {
                                if view.library.session.playlist.pl_has_more {
                                    view.library_load_playlist_items_initial(
                                        playlist_id,
                                        false,
                                        cx,
                                    );
                                } else {
                                    view.refetch_full_playlist_items(playlist_id, cx);
                                }
                            } else {
                                view.ensure_library_thumbnails_around(
                                    LibraryTab::Playlists,
                                    0,
                                    DEFAULT_PREFETCH_VISIBLE_COUNT,
                                    cx,
                                );
                            }
                        }
                        if !normalize_library_search_query(&view.library.session.search_query)
                            .is_empty()
                        {
                            view.library_refresh_search_now(cx);
                        }
                        view.push_toast(t(view.lang, "library.restored"), ToastKind::Success, cx);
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
                cx.notify();
            });
        })
        .detach();
    }

    // ---- コールバック・描画 ----

    fn library_playlist_row_callbacks(
        &self,
        cx: &mut Context<Self>,
    ) -> LibraryPlaylistRowCallbacks {
        let e_play = cx.entity().clone();
        let e_qplay = cx.entity().clone();
        let e_move = cx.entity().clone();
        let e_rm = cx.entity().clone();
        let e_qadd = cx.entity().clone();
        let e_qnext = cx.entity().clone();
        let e_ctx = cx.entity().clone();

        LibraryPlaylistRowCallbacks {
            on_play: Rc::new(move |vid, resume, _, cx| {
                e_play.update(cx, |this, cx| this.library_play_item(vid, resume, cx));
            }),
            on_play_queue: Rc::new(move |idx, _, cx| {
                e_qplay.update(cx, |this, cx| this.library_playlist_play_queue(idx, cx));
            }),
            on_move_item: Rc::new(move |idx, dir, _, cx| {
                e_move.update(cx, |this, cx| this.library_playlist_move_item(idx, dir, cx));
            }),
            on_remove_item: Rc::new(move |entry, _, cx| {
                e_rm.update(cx, |this, cx| this.library_playlist_remove_item(entry, cx));
            }),
            on_queue_add: Rc::new(move |video, _, cx| {
                e_qadd.update(cx, |this, cx| this.queue_add_video_ref(video, cx));
            }),
            on_queue_play_next: Rc::new(move |video, _, cx| {
                e_qnext.update(cx, |this, cx| this.queue_play_next_video_ref(video, cx));
            }),
            on_open_context_menu: Rc::new(move |video, x, y, win, cx| {
                e_ctx.update(cx, |this, cx| {
                    this.open_video_context_menu(video, x, y, ContextMenuSource::Library, win, cx);
                });
            }),
        }
    }

    fn library_row_callbacks(&self, cx: &mut Context<Self>) -> LibraryRowCallbacks {
        let e_play = cx.entity().clone();
        let e_rm_hist = cx.entity().clone();
        let e_rm_fav = cx.entity().clone();
        let e_rm_wl = cx.entity().clone();
        let e_fav = cx.entity().clone();
        let e_pl = cx.entity().clone();
        let e_ctx = cx.entity().clone();
        let e_wl = cx.entity().clone();
        let e_qadd = cx.entity().clone();
        let e_qnext = cx.entity().clone();

        LibraryRowCallbacks {
            on_play: Rc::new(move |vid, resume, _, cx| {
                e_play.update(cx, |this, cx| this.library_play_item(vid, resume, cx));
            }),
            on_remove_history: Rc::new(move |vid, _, cx| {
                e_rm_hist.update(cx, |this, cx| this.library_remove_history(vid, cx));
            }),
            on_remove_favorite: Rc::new(move |vid, _, cx| {
                e_rm_fav.update(cx, |this, cx| this.library_remove_favorite(vid, cx));
            }),
            on_remove_watch_later: Rc::new(move |vid, _, cx| {
                e_rm_wl.update(cx, |this, cx| this.library_remove_watch_later(vid, cx));
            }),
            on_toggle_fav: Rc::new(move |video, faved, _, cx| {
                e_fav.update(cx, |this, cx| {
                    this.toggle_favorite_for_source(ContextMenuSource::Library, video, faved, cx);
                });
            }),
            on_toggle_playlist_menu: Rc::new(move |trigger_key, video, x, y, win, cx| {
                e_pl.update(cx, |this, cx| {
                    this.toggle_video_context_menu_from_button(
                        trigger_key,
                        video,
                        (x, y),
                        ContextMenuSource::Library,
                        win,
                        cx,
                    );
                });
            }),
            on_open_context_menu: Rc::new(move |video, x, y, win, cx| {
                e_ctx.update(cx, |this, cx| {
                    this.open_video_context_menu(video, x, y, ContextMenuSource::Library, win, cx);
                });
            }),
            on_toggle_watch_later: Rc::new(move |video, wl, _, cx| {
                e_wl.update(cx, |this, cx| {
                    this.toggle_watch_later_for_source(ContextMenuSource::Library, video, wl, cx);
                });
            }),
            on_queue_add: Rc::new(move |video, _, cx| {
                e_qadd.update(cx, |this, cx| this.queue_add_video_ref(video, cx));
            }),
            on_queue_play_next: Rc::new(move |video, _, cx| {
                e_qnext.update(cx, |this, cx| this.queue_play_next_video_ref(video, cx));
            }),
        }
    }

    pub(super) fn render_library_tab(
        &mut self,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let eff_width = library_effective_width(viewport_width, self.queue_store.panel_open);
        let row_actions_placement = library_row_width_band(eff_width).actions_placement();
        let row_height = library_virtual_row_height(eff_width, self.density);
        let stats_narrow = library_stats_is_narrow(viewport_width, self.queue_store.panel_open);
        let playlists_stacked =
            library_playlists_is_stacked(viewport_width, self.queue_store.panel_open);
        let playlist_pane_width =
            library_playlist_items_effective_width(viewport_width, self.queue_store.panel_open);
        let playlist_actions_placement =
            library_playlist_row_width_band(playlist_pane_width).actions_placement();
        let playlist_row_height = library_playlist_row_height(playlist_pane_width, self.density);
        let row_callbacks = self.library_row_callbacks(cx);
        let playlist_row_callbacks = self.library_playlist_row_callbacks(cx);

        let e_load_more = cx.entity().clone();
        let on_history_load_more: LibraryClickCb = Rc::new(move |_, cx| {
            e_load_more.update(cx, |this, cx| this.library_load_more_history(cx));
        });
        let e_pl_more = cx.entity().clone();
        let on_playlist_load_more: LibraryClickCb = Rc::new(move |_, cx| {
            e_pl_more.update(cx, |this, cx| this.library_playlist_load_more_items(cx));
        });

        let list_element: Option<AnyElement> = match self.library.session.active_tab {
            LibraryTab::History => {
                let count = self.library.session.history_virtual_row_count();
                if count > 0 {
                    let scroll_handle = self.library.history_scroll_handle.clone();
                    let row_cbs = row_callbacks;
                    let on_more = Rc::clone(&on_history_load_more);
                    let vlist = virtual_list(
                        "ytb-lib-history-vlist",
                        count,
                        row_height,
                        &scroll_handle,
                        cx,
                        move |this, range, window, cx| {
                            let len = this.library.session.history.len();
                            let visible_end = range.end.min(len);
                            if range.start < visible_end {
                                let visible_range = range.start..visible_end;
                                if this.library.session.history_prefetch_guard.should_prefetch(
                                    visible_range.clone(),
                                    LIBRARY_PREFETCH_BUCKET_SIZE,
                                ) {
                                    let covered = prefetch_window_for_visible(
                                        len,
                                        visible_range.start,
                                        visible_range.len(),
                                        LIBRARY_THUMB_PREFETCH_WINDOW,
                                    );
                                    this.library.session.history_prefetch_guard.record(
                                        visible_range.clone(),
                                        LIBRARY_PREFETCH_BUCKET_SIZE,
                                        covered,
                                    );
                                    let anchor = visible_range.start;
                                    let visible_count = visible_range.len();
                                    let entity = cx.entity().clone();
                                    window.defer(cx, move |_, cx| {
                                        entity.update(cx, |view, cx| {
                                            view.ensure_library_thumbnails_around(
                                                LibraryTab::History,
                                                anchor,
                                                visible_count,
                                                cx,
                                            );
                                        });
                                    });
                                }
                            }
                            let mut protected_urls = Vec::with_capacity(range.len());
                            for idx in range.clone() {
                                if let Some(item) = this.library.session.history.get(idx) {
                                    push_protected_thumb_urls(
                                        &mut protected_urls,
                                        &item.video_id,
                                        None,
                                    );
                                }
                            }
                            this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                                tab: NavTab::Library,
                                library_tab: Some(LibraryTab::History),
                                playlist_id: None,
                                range: range.clone(),
                                urls: protected_urls,
                            });
                            let active_trigger =
                                this.context_menu
                                    .target
                                    .as_ref()
                                    .and_then(|t| match &t.trigger {
                                        ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                        ContextMenuTrigger::RowRightClick => None,
                                    });
                            let selected_vid = this
                                .selected_library_video_id(LibraryShortcutTab::History)
                                .map(str::to_string);
                            let rctx = LibraryRowRenderCtx {
                                state: &this.library,
                                image_cache: &this.image_cache,
                                thumbs: &this.thumbs,
                                fav_in_flight: &this.fav_in_flight,
                                watch_later_in_flight: &this.watch_later_in_flight,
                                active_menu_trigger_key: active_trigger,
                                selected_video_id: selected_vid.as_deref(),
                                tz_offset_minutes: this.tz_offset_minutes,
                                metrics: this.density.metrics(),
                                theme: this.theme,
                                lang: this.lang,
                            };
                            let mut out = Vec::with_capacity(range.len());
                            for idx in range {
                                if let Some(item) = this.library.session.history.get(idx) {
                                    out.push(render_library_history_row(
                                        idx,
                                        item,
                                        &rctx,
                                        &row_cbs,
                                        Some(row_height),
                                        row_actions_placement,
                                    ));
                                } else if this.library.session.history_has_more && idx == len {
                                    out.push(render_library_history_load_more_row(
                                        this.library.session.history_loading
                                            || this.library.session.history_loading_more,
                                        row_height,
                                        this.theme,
                                        this.lang,
                                        Rc::clone(&on_more),
                                    ));
                                }
                            }
                            out
                        },
                    )
                    .size_full();
                    Some(vlist.into_any_element())
                } else {
                    self.clear_protected_thumbnail_keys();
                    None
                }
            }
            LibraryTab::Favorites => {
                let count = self.library.session.favorites.len();
                if count > 0 {
                    let scroll_handle = self.library.favorites_scroll_handle.clone();
                    let row_cbs = row_callbacks;
                    let vlist = virtual_list(
                        "ytb-lib-favorites-vlist",
                        count,
                        row_height,
                        &scroll_handle,
                        cx,
                        move |this, range, window, cx| {
                            let len = this.library.session.favorites.len();
                            let visible_end = range.end.min(len);
                            if range.start < visible_end {
                                let visible_range = range.start..visible_end;
                                if this
                                    .library
                                    .session
                                    .favorites_prefetch_guard
                                    .should_prefetch(
                                        visible_range.clone(),
                                        LIBRARY_PREFETCH_BUCKET_SIZE,
                                    )
                                {
                                    let covered = prefetch_window_for_visible(
                                        len,
                                        visible_range.start,
                                        visible_range.len(),
                                        LIBRARY_THUMB_PREFETCH_WINDOW,
                                    );
                                    this.library.session.favorites_prefetch_guard.record(
                                        visible_range.clone(),
                                        LIBRARY_PREFETCH_BUCKET_SIZE,
                                        covered,
                                    );
                                    let anchor = visible_range.start;
                                    let visible_count = visible_range.len();
                                    let entity = cx.entity().clone();
                                    window.defer(cx, move |_, cx| {
                                        entity.update(cx, |view, cx| {
                                            view.ensure_library_thumbnails_around(
                                                LibraryTab::Favorites,
                                                anchor,
                                                visible_count,
                                                cx,
                                            );
                                        });
                                    });
                                }
                            }
                            let mut protected_urls =
                                Vec::with_capacity(range.len().saturating_mul(2));
                            for idx in range.clone() {
                                if let Some(item) = this.library.session.favorites.get(idx) {
                                    push_protected_thumb_urls(
                                        &mut protected_urls,
                                        &item.video_id,
                                        item.thumbnail_url.as_deref(),
                                    );
                                }
                            }
                            this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                                tab: NavTab::Library,
                                library_tab: Some(LibraryTab::Favorites),
                                playlist_id: None,
                                range: range.clone(),
                                urls: protected_urls,
                            });
                            let active_trigger =
                                this.context_menu
                                    .target
                                    .as_ref()
                                    .and_then(|t| match &t.trigger {
                                        ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                        ContextMenuTrigger::RowRightClick => None,
                                    });
                            let selected_vid = this
                                .selected_library_video_id(LibraryShortcutTab::Favorites)
                                .map(str::to_string);
                            let rctx = LibraryRowRenderCtx {
                                state: &this.library,
                                image_cache: &this.image_cache,
                                thumbs: &this.thumbs,
                                fav_in_flight: &this.fav_in_flight,
                                watch_later_in_flight: &this.watch_later_in_flight,
                                active_menu_trigger_key: active_trigger,
                                selected_video_id: selected_vid.as_deref(),
                                tz_offset_minutes: this.tz_offset_minutes,
                                metrics: this.density.metrics(),
                                theme: this.theme,
                                lang: this.lang,
                            };
                            let mut out = Vec::with_capacity(range.len());
                            for idx in range {
                                if let Some(item) = this.library.session.favorites.get(idx) {
                                    out.push(render_library_favorite_row(
                                        idx,
                                        item,
                                        &rctx,
                                        &row_cbs,
                                        Some(row_height),
                                        row_actions_placement,
                                    ));
                                }
                            }
                            out
                        },
                    )
                    .size_full();
                    Some(vlist.into_any_element())
                } else {
                    self.clear_protected_thumbnail_keys();
                    None
                }
            }
            LibraryTab::WatchLater => {
                let count = self.library.session.watch_later.len();
                if count > 0 {
                    let scroll_handle = self.library.watch_later_scroll_handle.clone();
                    let row_cbs = row_callbacks;
                    let vlist = virtual_list(
                        "ytb-lib-watch-later-vlist",
                        count,
                        row_height,
                        &scroll_handle,
                        cx,
                        move |this, range, window, cx| {
                            let len = this.library.session.watch_later.len();
                            let visible_end = range.end.min(len);
                            if range.start < visible_end {
                                let visible_range = range.start..visible_end;
                                if this
                                    .library
                                    .session
                                    .watch_later_prefetch_guard
                                    .should_prefetch(
                                        visible_range.clone(),
                                        LIBRARY_PREFETCH_BUCKET_SIZE,
                                    )
                                {
                                    let covered = prefetch_window_for_visible(
                                        len,
                                        visible_range.start,
                                        visible_range.len(),
                                        LIBRARY_THUMB_PREFETCH_WINDOW,
                                    );
                                    this.library.session.watch_later_prefetch_guard.record(
                                        visible_range.clone(),
                                        LIBRARY_PREFETCH_BUCKET_SIZE,
                                        covered,
                                    );
                                    let anchor = visible_range.start;
                                    let visible_count = visible_range.len();
                                    let entity = cx.entity().clone();
                                    window.defer(cx, move |_, cx| {
                                        entity.update(cx, |view, cx| {
                                            view.ensure_library_thumbnails_around(
                                                LibraryTab::WatchLater,
                                                anchor,
                                                visible_count,
                                                cx,
                                            );
                                        });
                                    });
                                }
                            }
                            let mut protected_urls =
                                Vec::with_capacity(range.len().saturating_mul(2));
                            for idx in range.clone() {
                                if let Some(item) = this.library.session.watch_later.get(idx) {
                                    push_protected_thumb_urls(
                                        &mut protected_urls,
                                        &item.video_id,
                                        item.thumbnail_url.as_deref(),
                                    );
                                }
                            }
                            this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                                tab: NavTab::Library,
                                library_tab: Some(LibraryTab::WatchLater),
                                playlist_id: None,
                                range: range.clone(),
                                urls: protected_urls,
                            });
                            let active_trigger =
                                this.context_menu
                                    .target
                                    .as_ref()
                                    .and_then(|t| match &t.trigger {
                                        ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                        ContextMenuTrigger::RowRightClick => None,
                                    });
                            let selected_vid = this
                                .selected_library_video_id(LibraryShortcutTab::WatchLater)
                                .map(str::to_string);
                            let rctx = LibraryRowRenderCtx {
                                state: &this.library,
                                image_cache: &this.image_cache,
                                thumbs: &this.thumbs,
                                fav_in_flight: &this.fav_in_flight,
                                watch_later_in_flight: &this.watch_later_in_flight,
                                active_menu_trigger_key: active_trigger,
                                selected_video_id: selected_vid.as_deref(),
                                tz_offset_minutes: this.tz_offset_minutes,
                                metrics: this.density.metrics(),
                                theme: this.theme,
                                lang: this.lang,
                            };
                            let mut out = Vec::with_capacity(range.len());
                            for idx in range {
                                if let Some(item) = this.library.session.watch_later.get(idx) {
                                    out.push(render_library_watch_later_row(
                                        idx,
                                        item,
                                        &rctx,
                                        &row_cbs,
                                        Some(row_height),
                                        row_actions_placement,
                                    ));
                                }
                            }
                            out
                        },
                    )
                    .size_full();
                    Some(vlist.into_any_element())
                } else {
                    self.clear_protected_thumbnail_keys();
                    None
                }
            }
            LibraryTab::Search => {
                let count = self.library.session.search_items.len();
                let q_non_empty =
                    !normalize_library_search_query(&self.library.session.search_query).is_empty();
                if q_non_empty && count > 0 {
                    let scroll_handle = self.library.search_scroll_handle.clone();
                    let row_cbs = row_callbacks;
                    let vlist = virtual_list(
                        "ytb-lib-search-vlist",
                        count,
                        row_height,
                        &scroll_handle,
                        cx,
                        move |this, range, window, cx| {
                            let len = this.library.session.search_items.len();
                            let visible_end = range.end.min(len);
                            if range.start < visible_end {
                                let visible_range = range.start..visible_end;
                                if this.library.session.search_prefetch_guard.should_prefetch(
                                    visible_range.clone(),
                                    LIBRARY_PREFETCH_BUCKET_SIZE,
                                ) {
                                    let covered = prefetch_window_for_visible(
                                        len,
                                        visible_range.start,
                                        visible_range.len(),
                                        LIBRARY_THUMB_PREFETCH_WINDOW,
                                    );
                                    this.library.session.search_prefetch_guard.record(
                                        visible_range.clone(),
                                        LIBRARY_PREFETCH_BUCKET_SIZE,
                                        covered,
                                    );
                                    let anchor = visible_range.start;
                                    let visible_count = visible_range.len();
                                    let entity = cx.entity().clone();
                                    window.defer(cx, move |_, cx| {
                                        entity.update(cx, |view, cx| {
                                            view.ensure_library_thumbnails_around(
                                                LibraryTab::Search,
                                                anchor,
                                                visible_count,
                                                cx,
                                            );
                                        });
                                    });
                                }
                            }
                            let mut protected_urls =
                                Vec::with_capacity(range.len().saturating_mul(2));
                            for idx in range.clone() {
                                if let Some(item) = this.library.session.search_items.get(idx) {
                                    push_protected_thumb_urls(
                                        &mut protected_urls,
                                        &item.video_id,
                                        item.thumbnail_url.as_deref(),
                                    );
                                }
                            }
                            this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                                tab: NavTab::Library,
                                library_tab: Some(LibraryTab::Search),
                                playlist_id: None,
                                range: range.clone(),
                                urls: protected_urls,
                            });
                            let active_trigger =
                                this.context_menu
                                    .target
                                    .as_ref()
                                    .and_then(|t| match &t.trigger {
                                        ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                        ContextMenuTrigger::RowRightClick => None,
                                    });
                            let selected_vid = this
                                .selected_library_video_id(LibraryShortcutTab::Search)
                                .map(str::to_string);
                            let rctx = LibraryRowRenderCtx {
                                state: &this.library,
                                image_cache: &this.image_cache,
                                thumbs: &this.thumbs,
                                fav_in_flight: &this.fav_in_flight,
                                watch_later_in_flight: &this.watch_later_in_flight,
                                active_menu_trigger_key: active_trigger,
                                selected_video_id: selected_vid.as_deref(),
                                tz_offset_minutes: this.tz_offset_minutes,
                                metrics: this.density.metrics(),
                                theme: this.theme,
                                lang: this.lang,
                            };
                            let mut out = Vec::with_capacity(range.len());
                            for idx in range {
                                if let Some(item) = this.library.session.search_items.get(idx) {
                                    out.push(render_library_search_row(
                                        idx,
                                        item,
                                        &rctx,
                                        &row_cbs,
                                        Some(row_height),
                                        row_actions_placement,
                                    ));
                                }
                            }
                            out
                        },
                    )
                    .size_full();
                    Some(vlist.into_any_element())
                } else {
                    self.clear_protected_thumbnail_keys();
                    None
                }
            }
            LibraryTab::Playlists => {
                let count = self.library.session.playlist_virtual_row_count();
                if let Some(pl_id) = self.library.session.playlist.selected_id {
                    if count > 0 {
                        let scroll_handle = self.library.playlist_items_scroll_handle.clone();
                        let row_cbs = playlist_row_callbacks;
                        let on_more = Rc::clone(&on_playlist_load_more);
                        let vlist = virtual_list(
                            "ytb-lib-playlist-items-vlist",
                            count,
                            playlist_row_height,
                            &scroll_handle,
                            cx,
                            move |this, range, window, cx| {
                                let len = this.library.session.playlist.items.len();
                                let visible_end = range.end.min(len);
                                if range.start < visible_end {
                                    let visible_range = range.start..visible_end;
                                    if this
                                        .library
                                        .session
                                        .playlist
                                        .prefetch_guard
                                        .should_prefetch(
                                            visible_range.clone(),
                                            LIBRARY_PREFETCH_BUCKET_SIZE,
                                        )
                                    {
                                        let covered = prefetch_window_for_visible(
                                            len,
                                            visible_range.start,
                                            visible_range.len(),
                                            LIBRARY_THUMB_PREFETCH_WINDOW,
                                        );
                                        this.library.session.playlist.prefetch_guard.record(
                                            visible_range.clone(),
                                            LIBRARY_PREFETCH_BUCKET_SIZE,
                                            covered,
                                        );
                                        let anchor = visible_range.start;
                                        let visible_count = visible_range.len();
                                        let entity = cx.entity().clone();
                                        window.defer(cx, move |_, cx| {
                                            entity.update(cx, |view, cx| {
                                                view.ensure_library_thumbnails_around(
                                                    LibraryTab::Playlists,
                                                    anchor,
                                                    visible_count,
                                                    cx,
                                                );
                                            });
                                        });
                                    }
                                }
                                let mut protected_urls =
                                    Vec::with_capacity(range.len().saturating_mul(2));
                                for idx in range.clone() {
                                    if let Some(item) = this.library.session.playlist.items.get(idx)
                                    {
                                        push_protected_thumb_urls(
                                            &mut protected_urls,
                                            &item.video_id,
                                            item.thumbnail_url.as_deref(),
                                        );
                                    }
                                }
                                this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                                    tab: NavTab::Library,
                                    library_tab: Some(LibraryTab::Playlists),
                                    playlist_id: Some(pl_id),
                                    range: range.clone(),
                                    urls: protected_urls,
                                });
                                let active_trigger =
                                    this.context_menu.target.as_ref().and_then(|t| {
                                        match &t.trigger {
                                            ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                            ContextMenuTrigger::RowRightClick => None,
                                        }
                                    });
                                let selected_vid = this
                                    .selected_library_video_id(LibraryShortcutTab::Playlists)
                                    .map(str::to_string);
                                let rctx = LibraryRowRenderCtx {
                                    state: &this.library,
                                    image_cache: &this.image_cache,
                                    thumbs: &this.thumbs,
                                    fav_in_flight: &this.fav_in_flight,
                                    watch_later_in_flight: &this.watch_later_in_flight,
                                    active_menu_trigger_key: active_trigger,
                                    selected_video_id: selected_vid.as_deref(),
                                    tz_offset_minutes: this.tz_offset_minutes,
                                    metrics: this.density.metrics(),
                                    theme: this.theme,
                                    lang: this.lang,
                                };
                                let mut out = Vec::with_capacity(range.len());
                                for idx in range {
                                    if let Some(item) = this.library.session.playlist.items.get(idx)
                                    {
                                        let q_playing = this
                                            .queue_store
                                            .is_playlist_playing_at(pl_id, &item.video_id);
                                        out.push(render_library_playlist_item_row(
                                            idx,
                                            pl_id,
                                            item,
                                            q_playing,
                                            &rctx,
                                            &row_cbs,
                                            Some(playlist_row_height),
                                            playlist_actions_placement,
                                        ));
                                    } else if this.library.session.playlist.pl_has_more
                                        && idx == len
                                    {
                                        out.push(render_library_playlist_load_more_row(
                                            !this.library.session.playlist.can_load_more(pl_id),
                                            this.library.session.playlist.pl_loading_more,
                                            playlist_row_height,
                                            this.theme,
                                            this.lang,
                                            Rc::clone(&on_more),
                                        ));
                                    }
                                }
                                out
                            },
                        )
                        .size_full();
                        Some(vlist.into_any_element())
                    } else {
                        self.clear_protected_thumbnail_keys();
                        None
                    }
                } else {
                    self.clear_protected_thumbnail_keys();
                    None
                }
            }
            LibraryTab::Stats => {
                self.clear_protected_thumbnail_keys();
                None
            }
        };

        let new_pl_name_text = self
            .library
            .playlist_new_name_input
            .read(cx)
            .text()
            .to_string();
        let import_url_text = self
            .library
            .playlist_import_url_input
            .read(cx)
            .text()
            .to_string();
        let selected_playlist_queue = self
            .library
            .session
            .playlist
            .selected_id
            .and_then(|pl_id| self.queue_store.queue_at(Some(pl_id)))
            .map(|q| PlaylistQueueBadge {
                playlist_name: q.playlist_name.clone(),
                index: q.index,
                count: q.items.len(),
                running: q.instance_id.is_some(),
            });

        let e_tab = cx.entity().clone();
        let e_stats = cx.entity().clone();
        let e_pl_create = cx.entity().clone();
        let e_pl_import = cx.entity().clone();
        let e_pl_sel = cx.entity().clone();
        let e_pl_bren = cx.entity().clone();
        let e_pl_cren = cx.entity().clone();
        let e_pl_mvlist = cx.entity().clone();
        let e_pl_del = cx.entity().clone();
        let e_pl_sync = cx.entity().clone();
        let e_pl_qstop = cx.entity().clone();
        let e_pl_sort = cx.entity().clone();
        let e_pl_rev = cx.entity().clone();

        render_library_page(
            &self.library,
            list_element,
            &new_pl_name_text,
            &import_url_text,
            selected_playlist_queue,
            playlists_stacked,
            stats_narrow,
            self.tz_offset_minutes,
            self.theme,
            self.lang,
            LibraryPageCallbacks {
                on_select_tab: Rc::new(move |tab, win, cx| {
                    e_tab.update(cx, |this, cx| this.library_switch_tab(tab, win, cx));
                }),
                on_history_load_more,
                on_stats_reload: Rc::new(move |_, cx| {
                    e_stats.update(cx, |this, cx| this.library_reload_stats_manual(cx));
                }),
                playlist: LibraryPlaylistCallbacks {
                    on_create_playlist: Rc::new(move |_, cx| {
                        e_pl_create.update(cx, |this, cx| this.library_playlist_create(cx));
                    }),
                    on_import_playlist: Rc::new(move |_, cx| {
                        e_pl_import.update(cx, |this, cx| this.library_playlist_import(cx));
                    }),
                    on_select_playlist: Rc::new(move |pl_id, _, cx| {
                        e_pl_sel.update(cx, |this, cx| this.library_select_playlist(pl_id, cx));
                    }),
                    on_begin_rename: Rc::new(move |pl_id, win, cx| {
                        e_pl_bren.update(cx, |this, cx| {
                            this.library_playlist_begin_rename(pl_id, win, cx)
                        });
                    }),
                    on_commit_rename: Rc::new(move |pl_id, _, cx| {
                        e_pl_cren.update(cx, |this, cx| {
                            this.library_playlist_commit_rename(pl_id, cx)
                        });
                    }),
                    on_move_list: Rc::new(move |idx, dir, _, cx| {
                        e_pl_mvlist
                            .update(cx, |this, cx| this.library_playlist_move_list(idx, dir, cx));
                    }),
                    on_delete_playlist: Rc::new(move |pl_id, _, cx| {
                        e_pl_del.update(cx, |this, cx| this.library_playlist_delete(pl_id, cx));
                    }),
                    on_sync_playlist: Rc::new(move |_, cx| {
                        e_pl_sync.update(cx, |this, cx| this.library_playlist_sync(cx));
                    }),
                    on_queue_stop: Rc::new(move |pl_id, _, cx| {
                        e_pl_qstop
                            .update(cx, |this, cx| this.library_playlist_queue_stop(pl_id, cx));
                    }),
                    on_sort_by_published: Rc::new(move |_, cx| {
                        e_pl_sort.update(cx, |this, cx| {
                            this.library_playlist_bulk_op(BulkPlaylistOp::SortByPublished, cx)
                        });
                    }),
                    on_reverse_items: Rc::new(move |_, cx| {
                        e_pl_rev.update(cx, |this, cx| {
                            this.library_playlist_bulk_op(BulkPlaylistOp::Reverse, cx)
                        });
                    }),
                    on_load_more_items: on_playlist_load_more,
                },
            },
        )
    }
}
