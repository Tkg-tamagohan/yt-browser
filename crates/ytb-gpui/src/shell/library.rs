//! ライブラリ画面 `/library` 非同期ハンドラ・横断同期・コールバック配線・描画。

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{prelude::*, AnyElement, Context, IntoElement, Window};
use ytb_core::model::{VideoRef, WatchHistory};
use ytb_core::workflow;

use crate::components::toast::{ToastAction, ToastKind};
use crate::components::video_context_menu::{
    should_close_context_menu_on_library_item_removal, should_close_context_menu_on_library_reload,
    should_close_context_menu_on_library_reset, ContextMenuSource, ContextMenuTrigger,
};
use crate::components::virtual_list::virtual_list;
use crate::i18n::{t, t_fmt};
use crate::logic::feed::feed_prefetch_window;
use crate::logic::library::{
    normalize_library_search_query, LibraryTab, LIBRARY_HISTORY_PAGE_LIMIT,
    LIBRARY_SEARCH_DEBOUNCE_MS, LIBRARY_SEARCH_LIMIT,
};
use crate::logic::shortcuts::{LibraryShortcutTab, ShortcutRowKey};
use crate::pages::library::{
    library_is_narrow_layout, library_stats_is_narrow, library_virtual_row_height,
    render_library_favorite_row, render_library_history_load_more_row, render_library_history_row,
    render_library_page, render_library_search_row, render_library_watch_later_row, LibraryClickCb,
    LibraryPageCallbacks, LibraryRowCallbacks, LibraryRowRenderCtx, LIBRARY_PREFETCH_BUCKET_SIZE,
    LIBRARY_THUMB_PREFETCH_WINDOW,
};

use super::{fetch_video_action_snapshot, NavTab, ShellView, NORMAL_TOAST_DURATION};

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
        if !normalize_library_search_query(&self.library.session.search_query).is_empty() {
            self.library_refresh_search_now(cx);
        }
        if self.library.session.active_tab == LibraryTab::Stats {
            self.library_load_stats(cx);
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
        if matches!(self.shortcut_selected, Some(ShortcutRowKey::Library(_, _))) {
            self.shortcut_selected = None;
        }
        match tab {
            LibraryTab::History => {
                self.library.session.history_last_prefetched_bucket = None;
                self.ensure_library_thumbnails_around(LibraryTab::History, 0, cx);
            }
            LibraryTab::Favorites => {
                self.library.session.favorites_last_prefetched_bucket = None;
                self.ensure_library_thumbnails_around(LibraryTab::Favorites, 0, cx);
            }
            LibraryTab::WatchLater => {
                self.library.session.watch_later_last_prefetched_bucket = None;
                self.ensure_library_thumbnails_around(LibraryTab::WatchLater, 0, cx);
            }
            LibraryTab::Search => {
                self.library.session.search_last_prefetched_bucket = None;
                self.ensure_library_thumbnails_around(LibraryTab::Search, 0, cx);
            }
            LibraryTab::Stats => {
                // 統計タブは開かれるたびに最新の履歴集計を取得する（LibraryStats.svelte 準拠）
                self.library_load_stats(cx);
            }
            LibraryTab::Playlists => {}
        }
        cx.notify();
    }

    /// `/library` 内の可視タブ周辺サムネイルを有界先読みする（`render` 毎フレーム実行禁止）。
    pub(super) fn ensure_library_thumbnails_around(
        &mut self,
        tab: LibraryTab,
        anchor: usize,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab != NavTab::Library || self.library.session.active_tab != tab {
            return;
        }
        let pending: Vec<(String, Option<String>)> = match tab {
            LibraryTab::History => {
                let len = self.library.session.history.len();
                if len == 0 {
                    return;
                }
                let range = feed_prefetch_window(len, anchor, LIBRARY_THUMB_PREFETCH_WINDOW);
                self.library.session.history_last_prefetched_bucket =
                    Some(anchor / LIBRARY_PREFETCH_BUCKET_SIZE);
                self.library.session.history[range]
                    .iter()
                    .map(|h| (h.video_id.clone(), None))
                    .collect()
            }
            LibraryTab::Favorites => {
                let len = self.library.session.favorites.len();
                if len == 0 {
                    return;
                }
                let range = feed_prefetch_window(len, anchor, LIBRARY_THUMB_PREFETCH_WINDOW);
                self.library.session.favorites_last_prefetched_bucket =
                    Some(anchor / LIBRARY_PREFETCH_BUCKET_SIZE);
                self.library.session.favorites[range]
                    .iter()
                    .map(|f| (f.video_id.clone(), f.thumbnail_url.clone()))
                    .collect()
            }
            LibraryTab::WatchLater => {
                let len = self.library.session.watch_later.len();
                if len == 0 {
                    return;
                }
                let range = feed_prefetch_window(len, anchor, LIBRARY_THUMB_PREFETCH_WINDOW);
                self.library.session.watch_later_last_prefetched_bucket =
                    Some(anchor / LIBRARY_PREFETCH_BUCKET_SIZE);
                self.library.session.watch_later[range]
                    .iter()
                    .map(|w| (w.video_id.clone(), w.thumbnail_url.clone()))
                    .collect()
            }
            LibraryTab::Search => {
                let len = self.library.session.search_items.len();
                if len == 0 {
                    return;
                }
                let range = feed_prefetch_window(len, anchor, LIBRARY_THUMB_PREFETCH_WINDOW);
                self.library.session.search_last_prefetched_bucket =
                    Some(anchor / LIBRARY_PREFETCH_BUCKET_SIZE);
                self.library.session.search_items[range]
                    .iter()
                    .map(|it| (it.video_id.clone(), it.thumbnail_url.clone()))
                    .collect()
            }
            LibraryTab::Playlists | LibraryTab::Stats => return,
        };
        for (video_id, thumb_url) in pending {
            self.ensure_thumbnail_fetch(&video_id, thumb_url.as_deref(), cx);
        }
    }

    /// `/library` の行アクション状態（お気に入り ID・プレイリスト一覧・あとで見る ID）を同期する。
    pub(super) fn refresh_library_video_actions(&mut self, cx: &mut Context<Self>) {
        let seq = self.library.session.video_actions.begin_load();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt.spawn(fetch_video_action_snapshot(db)).await;
            if let Ok(Ok((fav_ids, playlists, wl_ids))) = res {
                let _ = this.update(cx, |view, cx| {
                    if view
                        .library
                        .session
                        .video_actions
                        .apply_load(seq, fav_ids, playlists, wl_ids)
                    {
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
                            view.ensure_library_thumbnails_around(LibraryTab::History, 0, cx);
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
                            view.ensure_library_thumbnails_around(LibraryTab::Favorites, 0, cx);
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
                            view.ensure_library_thumbnails_around(LibraryTab::WatchLater, 0, cx);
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
                            view.ensure_library_thumbnails_around(LibraryTab::Search, 0, cx);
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
                        view.switch_tab(NavTab::Play, cx);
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

    // ---- コールバック・描画 ----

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
        let narrow = library_is_narrow_layout(viewport_width, self.queue_store.panel_open);
        let stats_narrow = library_stats_is_narrow(viewport_width, self.queue_store.panel_open);
        let row_height = library_virtual_row_height(self.density, narrow);
        let row_callbacks = self.library_row_callbacks(cx);

        let e_load_more = cx.entity().clone();
        let on_history_load_more: LibraryClickCb = Rc::new(move |_, cx| {
            e_load_more.update(cx, |this, cx| this.library_load_more_history(cx));
        });

        let list_element: Option<AnyElement> =
            match self.library.session.active_tab {
                LibraryTab::History => {
                    let count = self.library.session.history_virtual_row_count();
                    if count > 0 {
                        let scroll_handle = self.library.history_scroll_handle.clone();
                        let row_cbs = row_callbacks;
                        let on_more = Rc::clone(&on_history_load_more);
                        let vlist = virtual_list(
                            "ytb-lib-history-vlist",
                            count,
                            &scroll_handle,
                            cx,
                            move |this, range, window, cx| {
                                let len = this.library.session.history.len();
                                if len > 0 && range.start < len {
                                    let bucket = range.start / LIBRARY_PREFETCH_BUCKET_SIZE;
                                    if this.library.session.history_last_prefetched_bucket
                                        != Some(bucket)
                                    {
                                        this.library.session.history_last_prefetched_bucket =
                                            Some(bucket);
                                        let anchor = range.start;
                                        let entity = cx.entity().clone();
                                        window.defer(cx, move |_, cx| {
                                            entity.update(cx, |view, cx| {
                                                view.ensure_library_thumbnails_around(
                                                    LibraryTab::History,
                                                    anchor,
                                                    cx,
                                                );
                                            });
                                        });
                                    }
                                }
                                let active_trigger =
                                    this.context_menu.target.as_ref().and_then(|t| {
                                        match &t.trigger {
                                            ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                            ContextMenuTrigger::RowRightClick => None,
                                        }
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
                                            narrow,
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
                            &scroll_handle,
                            cx,
                            move |this, range, window, cx| {
                                let len = this.library.session.favorites.len();
                                if len > 0 && range.start < len {
                                    let bucket = range.start / LIBRARY_PREFETCH_BUCKET_SIZE;
                                    if this.library.session.favorites_last_prefetched_bucket
                                        != Some(bucket)
                                    {
                                        this.library.session.favorites_last_prefetched_bucket =
                                            Some(bucket);
                                        let anchor = range.start;
                                        let entity = cx.entity().clone();
                                        window.defer(cx, move |_, cx| {
                                            entity.update(cx, |view, cx| {
                                                view.ensure_library_thumbnails_around(
                                                    LibraryTab::Favorites,
                                                    anchor,
                                                    cx,
                                                );
                                            });
                                        });
                                    }
                                }
                                let active_trigger =
                                    this.context_menu.target.as_ref().and_then(|t| {
                                        match &t.trigger {
                                            ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                            ContextMenuTrigger::RowRightClick => None,
                                        }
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
                                            narrow,
                                        ));
                                    }
                                }
                                out
                            },
                        )
                        .size_full();
                        Some(vlist.into_any_element())
                    } else {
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
                            &scroll_handle,
                            cx,
                            move |this, range, window, cx| {
                                let len = this.library.session.watch_later.len();
                                if len > 0 && range.start < len {
                                    let bucket = range.start / LIBRARY_PREFETCH_BUCKET_SIZE;
                                    if this.library.session.watch_later_last_prefetched_bucket
                                        != Some(bucket)
                                    {
                                        this.library.session.watch_later_last_prefetched_bucket =
                                            Some(bucket);
                                        let anchor = range.start;
                                        let entity = cx.entity().clone();
                                        window.defer(cx, move |_, cx| {
                                            entity.update(cx, |view, cx| {
                                                view.ensure_library_thumbnails_around(
                                                    LibraryTab::WatchLater,
                                                    anchor,
                                                    cx,
                                                );
                                            });
                                        });
                                    }
                                }
                                let active_trigger =
                                    this.context_menu.target.as_ref().and_then(|t| {
                                        match &t.trigger {
                                            ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                            ContextMenuTrigger::RowRightClick => None,
                                        }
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
                                            narrow,
                                        ));
                                    }
                                }
                                out
                            },
                        )
                        .size_full();
                        Some(vlist.into_any_element())
                    } else {
                        None
                    }
                }
                LibraryTab::Search => {
                    let count = self.library.session.search_items.len();
                    let q_non_empty =
                        !normalize_library_search_query(&self.library.session.search_query)
                            .is_empty();
                    if q_non_empty && count > 0 {
                        let scroll_handle = self.library.search_scroll_handle.clone();
                        let row_cbs = row_callbacks;
                        let vlist = virtual_list(
                            "ytb-lib-search-vlist",
                            count,
                            &scroll_handle,
                            cx,
                            move |this, range, window, cx| {
                                let len = this.library.session.search_items.len();
                                if len > 0 && range.start < len {
                                    let bucket = range.start / LIBRARY_PREFETCH_BUCKET_SIZE;
                                    if this.library.session.search_last_prefetched_bucket
                                        != Some(bucket)
                                    {
                                        this.library.session.search_last_prefetched_bucket =
                                            Some(bucket);
                                        let anchor = range.start;
                                        let entity = cx.entity().clone();
                                        window.defer(cx, move |_, cx| {
                                            entity.update(cx, |view, cx| {
                                                view.ensure_library_thumbnails_around(
                                                    LibraryTab::Search,
                                                    anchor,
                                                    cx,
                                                );
                                            });
                                        });
                                    }
                                }
                                let active_trigger =
                                    this.context_menu.target.as_ref().and_then(|t| {
                                        match &t.trigger {
                                            ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
                                            ContextMenuTrigger::RowRightClick => None,
                                        }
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
                                            narrow,
                                        ));
                                    }
                                }
                                out
                            },
                        )
                        .size_full();
                        Some(vlist.into_any_element())
                    } else {
                        None
                    }
                }
                LibraryTab::Playlists | LibraryTab::Stats => None,
            };

        let e_tab = cx.entity().clone();
        let e_stats = cx.entity().clone();
        render_library_page(
            &self.library,
            list_element,
            stats_narrow,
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
            },
        )
    }
}
