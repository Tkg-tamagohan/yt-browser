//! ライブラリ画面 `/library` のタブ切替・初期同期・コールバック配線・描画接続。

mod bookmarks;
mod history;
mod playlist_items;
mod playlists;
mod search_and_stats;

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{prelude::*, AnyElement, Context, IntoElement, Window};
use ytb_core::workflow;

use crate::components::scrollbar::{wrap_scroll_size_full, ScrollTargetKey, ScrollbarSource};
use crate::components::toast::ToastKind;
use crate::components::video_context_menu::{
    should_close_context_menu_on_library_reset, ContextMenuSource, ContextMenuTrigger,
};
use crate::components::virtual_list::virtual_list;
use crate::i18n::t_fmt;
use crate::logic::feed::{
    ordered_prefetch_indices, prefetch_window_for_visible, PrefetchGuard,
    DEFAULT_PREFETCH_VISIBLE_COUNT,
};
use crate::logic::library::{
    clamped_library_visible_range, normalize_library_search_query, LibraryServiceFilter, LibraryTab,
};
use crate::logic::playlist::BulkPlaylistOp;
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
};

fn filtered_indices<T>(
    items: &[T],
    service: LibraryServiceFilter,
    video_id: impl Fn(&T) -> &str,
) -> Vec<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, it)| service.matches_video_id(video_id(it)))
        .map(|(i, _)| i)
        .collect()
}

fn collect_library_prefetch_targets<T>(
    items: &[T],
    service: LibraryServiceFilter,
    guard: &mut PrefetchGuard,
    anchor: usize,
    visible_count: usize,
    extract: impl Fn(&T) -> (String, Option<String>),
) -> Vec<(String, Option<String>)> {
    let matched: Vec<&T> = items
        .iter()
        .filter(|it| service.matches_video_id(&extract(it).0))
        .collect();
    let len = matched.len();
    let Some(visible_range) = clamped_library_visible_range(len, anchor, visible_count) else {
        return Vec::new();
    };
    let covered = prefetch_window_for_visible(
        len,
        visible_range.start,
        visible_range.len(),
        LIBRARY_THUMB_PREFETCH_WINDOW,
    );
    let indices = ordered_prefetch_indices(
        len,
        visible_range.start,
        visible_range.len(),
        LIBRARY_THUMB_PREFETCH_WINDOW,
    );
    guard.record(visible_range, LIBRARY_PREFETCH_BUCKET_SIZE, covered);
    indices
        .into_iter()
        .filter_map(|idx| matched.get(idx).map(|it| extract(it)))
        .collect()
}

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
        if should_close_context_menu_on_library_reset(self.context_menu.target()) {
            self.close_video_context_menu(cx);
        }
        if !self.library.session.switch_tab(tab) {
            return;
        }
        self.cancel_autoscroll(cx);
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
                if self.library.session.history_loaded_service
                    != Some(self.library.session.service_filter)
                {
                    self.library_load_history_initial(cx);
                } else {
                    self.library.session.history_prefetch_guard.clear();
                    self.ensure_library_thumbnails_around(
                        LibraryTab::History,
                        0,
                        DEFAULT_PREFETCH_VISIBLE_COUNT,
                        cx,
                    );
                }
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
                if self.library.session.playlist_loaded_service
                    != Some(self.library.session.service_filter)
                {
                    if let Some(pl_id) = self.library.session.playlist.selected_id {
                        self.library_load_playlist_items_initial(pl_id, true, cx);
                    }
                } else {
                    self.library.session.playlist.prefetch_guard.clear();
                    self.ensure_library_thumbnails_around(
                        LibraryTab::Playlists,
                        0,
                        DEFAULT_PREFETCH_VISIBLE_COUNT,
                        cx,
                    );
                }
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
        let s = &mut self.library.session;
        let svc = s.service_filter;
        let pending: Vec<(String, Option<String>)> = match tab {
            LibraryTab::History => collect_library_prefetch_targets(
                &s.history,
                svc,
                &mut s.history_prefetch_guard,
                anchor,
                visible_count,
                |h| (h.video_id.clone(), None),
            ),
            LibraryTab::Favorites => collect_library_prefetch_targets(
                &s.favorites,
                svc,
                &mut s.favorites_prefetch_guard,
                anchor,
                visible_count,
                |f| (f.video_id.clone(), f.thumbnail_url.clone()),
            ),
            LibraryTab::WatchLater => collect_library_prefetch_targets(
                &s.watch_later,
                svc,
                &mut s.watch_later_prefetch_guard,
                anchor,
                visible_count,
                |w| (w.video_id.clone(), w.thumbnail_url.clone()),
            ),
            LibraryTab::Search => collect_library_prefetch_targets(
                &s.search_items,
                svc,
                &mut s.search_prefetch_guard,
                anchor,
                visible_count,
                |it| (it.video_id.clone(), it.thumbnail_url.clone()),
            ),
            LibraryTab::Playlists => collect_library_prefetch_targets(
                &s.playlist.items,
                svc,
                &mut s.playlist.prefetch_guard,
                anchor,
                visible_count,
                |it| (it.video_id.clone(), it.thumbnail_url.clone()),
            ),
            LibraryTab::Stats => return,
        };
        for (video_id, thumb_url) in pending {
            self.ensure_thumbnail_fetch(&video_id, thumb_url.as_deref(), cx);
        }
    }

    /// `/library` の行アクション状態（お気に入り ID・プレイリスト一覧・あとで見る ID）を同期する。
    pub(super) fn refresh_library_video_actions(&mut self, cx: &mut Context<Self>) {
        let seq = self.library.session.video_actions.begin_load();
        let lists_req_before = self.library.session.playlist.lists_req.current();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt.spawn(fetch_video_action_snapshot(db)).await;
            if let Ok(Ok((fav_ids, playlists, wl_ids))) = res {
                let _ = this.update(cx, |view, cx| {
                    // プレイリスト一覧の先行取得応答が削除・並べ替え後の状態を巻き戻さないよう世代検査する
                    let can_replace_playlists = view
                        .library
                        .session
                        .playlist
                        .lists_req
                        .is_current(lists_req_before)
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
                    workflow::player::play_video(&video_id, resume, None, None, &players, &db).await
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
        let e_hover = cx.entity().clone();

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
            on_hover: Rc::new(move |vid, hovered, _, cx| {
                e_hover.update(cx, |this, _| this.handle_video_row_hover(&vid, hovered));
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
        let e_hover = cx.entity().clone();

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
            on_hover: Rc::new(move |vid, hovered, _, cx| {
                e_hover.update(cx, |this, _| this.handle_video_row_hover(&vid, hovered));
            }),
        }
    }

    /// 仮想リストの可視範囲に応じて該当タブのプリフェッチ予約を遅延スケジュールする。
    fn schedule_library_vlist_prefetch(
        &mut self,
        tab: LibraryTab,
        len: usize,
        range: &Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let visible_end = range.end.min(len);
        if range.start >= visible_end {
            return;
        }
        let visible_range = range.start..visible_end;
        let guard = match tab {
            LibraryTab::History => &mut self.library.session.history_prefetch_guard,
            LibraryTab::Favorites => &mut self.library.session.favorites_prefetch_guard,
            LibraryTab::WatchLater => &mut self.library.session.watch_later_prefetch_guard,
            LibraryTab::Search => &mut self.library.session.search_prefetch_guard,
            LibraryTab::Playlists => &mut self.library.session.playlist.prefetch_guard,
            LibraryTab::Stats => return,
        };
        if !guard.should_prefetch(visible_range.clone(), LIBRARY_PREFETCH_BUCKET_SIZE) {
            return;
        }
        let covered = prefetch_window_for_visible(
            len,
            visible_range.start,
            visible_range.len(),
            LIBRARY_THUMB_PREFETCH_WINDOW,
        );
        guard.record(visible_range.clone(), LIBRARY_PREFETCH_BUCKET_SIZE, covered);
        let anchor = visible_range.start;
        let visible_count = visible_range.len();
        let entity = cx.entity().clone();
        window.defer(cx, move |_, cx| {
            entity.update(cx, |view, cx| {
                view.ensure_library_thumbnails_around(tab, anchor, visible_count, cx);
            });
        });
    }

    /// 動画行描画用の `LibraryRowRenderCtx` を組み立てる。
    fn make_library_row_render_ctx<'a>(
        &'a self,
        selected_video_id: Option<&'a str>,
    ) -> LibraryRowRenderCtx<'a> {
        let active_menu_trigger_key = self.context_menu.target().and_then(|t| match &t.trigger {
            ContextMenuTrigger::ActionButton(k) => Some(k.as_str()),
            ContextMenuTrigger::RowRightClick => None,
        });
        LibraryRowRenderCtx {
            state: &self.library,
            image_cache: &self.image_cache,
            thumbs: &self.thumbs,
            fav_in_flight: &self.fav_in_flight,
            watch_later_in_flight: &self.watch_later_in_flight,
            active_menu_trigger_key,
            selected_video_id,
            tz_offset_minutes: self.tz_offset_minutes,
            metrics: self.density.metrics(),
            theme: self.theme,
            lang: self.lang,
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
                let svc = self.library.session.service_filter;
                let vis = filtered_indices(&self.library.session.history, svc, |i| &i.video_id);
                let item_count = vis.len();
                let count = item_count + usize::from(self.library.session.history_has_more);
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
                            let cur_svc = this.library.session.service_filter;
                            let indices =
                                filtered_indices(&this.library.session.history, cur_svc, |i| {
                                    &i.video_id
                                });
                            let len = indices.len();
                            this.schedule_library_vlist_prefetch(
                                LibraryTab::History,
                                len,
                                &range,
                                window,
                                cx,
                            );
                            let mut protected_urls = Vec::with_capacity(range.len());
                            for vidx in range.clone() {
                                if let Some(&real_idx) = indices.get(vidx) {
                                    if let Some(item) = this.library.session.history.get(real_idx) {
                                        push_protected_thumb_urls(
                                            &mut protected_urls,
                                            &item.video_id,
                                            None,
                                        );
                                    }
                                }
                            }
                            this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                                tab: NavTab::Library,
                                library_tab: Some(LibraryTab::History),
                                playlist_id: None,
                                range: range.clone(),
                                urls: protected_urls,
                            });
                            let selected_vid = this
                                .selected_library_video_id(LibraryShortcutTab::History)
                                .map(str::to_string);
                            let rctx = this.make_library_row_render_ctx(selected_vid.as_deref());
                            let mut out = Vec::with_capacity(range.len());
                            for vidx in range {
                                if let Some(&real_idx) = indices.get(vidx) {
                                    if let Some(item) = this.library.session.history.get(real_idx) {
                                        out.push(render_library_history_row(
                                            real_idx,
                                            item,
                                            &rctx,
                                            &row_cbs,
                                            Some(row_height),
                                            row_actions_placement,
                                        ));
                                    }
                                } else if this.library.session.history_has_more && vidx == len {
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
                    let list_source = ScrollbarSource::Uniform(scroll_handle);
                    let wrapped = wrap_scroll_size_full(
                        vlist,
                        "ytb-lib-history-vlist-scrollbar",
                        list_source,
                        self.library.history_scrollbar.clone(),
                        self.library.history_pane.clone(),
                        self.theme,
                        Some(self.autoscroll_bind(ScrollTargetKey::LibraryHistory, cx)),
                        cx,
                    );
                    Some(wrapped.into_any_element())
                } else {
                    self.clear_protected_thumbnail_keys();
                    None
                }
            }
            LibraryTab::Favorites => {
                let svc = self.library.session.service_filter;
                let count =
                    filtered_indices(&self.library.session.favorites, svc, |i| &i.video_id).len();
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
                            let cur_svc = this.library.session.service_filter;
                            let indices =
                                filtered_indices(&this.library.session.favorites, cur_svc, |i| {
                                    &i.video_id
                                });
                            this.schedule_library_vlist_prefetch(
                                LibraryTab::Favorites,
                                indices.len(),
                                &range,
                                window,
                                cx,
                            );
                            let mut protected_urls =
                                Vec::with_capacity(range.len().saturating_mul(2));
                            for vidx in range.clone() {
                                if let Some(&real_idx) = indices.get(vidx) {
                                    if let Some(item) = this.library.session.favorites.get(real_idx)
                                    {
                                        push_protected_thumb_urls(
                                            &mut protected_urls,
                                            &item.video_id,
                                            item.thumbnail_url.as_deref(),
                                        );
                                    }
                                }
                            }
                            this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                                tab: NavTab::Library,
                                library_tab: Some(LibraryTab::Favorites),
                                playlist_id: None,
                                range: range.clone(),
                                urls: protected_urls,
                            });
                            let selected_vid = this
                                .selected_library_video_id(LibraryShortcutTab::Favorites)
                                .map(str::to_string);
                            let rctx = this.make_library_row_render_ctx(selected_vid.as_deref());
                            let mut out = Vec::with_capacity(range.len());
                            for vidx in range {
                                if let Some(&real_idx) = indices.get(vidx) {
                                    if let Some(item) = this.library.session.favorites.get(real_idx)
                                    {
                                        out.push(render_library_favorite_row(
                                            real_idx,
                                            item,
                                            &rctx,
                                            &row_cbs,
                                            Some(row_height),
                                            row_actions_placement,
                                        ));
                                    }
                                }
                            }
                            out
                        },
                    )
                    .size_full();
                    let list_source = ScrollbarSource::Uniform(scroll_handle);
                    let wrapped = wrap_scroll_size_full(
                        vlist,
                        "ytb-lib-favorites-vlist-scrollbar",
                        list_source,
                        self.library.favorites_scrollbar.clone(),
                        self.library.favorites_pane.clone(),
                        self.theme,
                        Some(self.autoscroll_bind(ScrollTargetKey::LibraryFavorites, cx)),
                        cx,
                    );
                    Some(wrapped.into_any_element())
                } else {
                    self.clear_protected_thumbnail_keys();
                    None
                }
            }
            LibraryTab::WatchLater => {
                let svc = self.library.session.service_filter;
                let count =
                    filtered_indices(&self.library.session.watch_later, svc, |i| &i.video_id).len();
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
                            let cur_svc = this.library.session.service_filter;
                            let indices =
                                filtered_indices(&this.library.session.watch_later, cur_svc, |i| {
                                    &i.video_id
                                });
                            this.schedule_library_vlist_prefetch(
                                LibraryTab::WatchLater,
                                indices.len(),
                                &range,
                                window,
                                cx,
                            );
                            let mut protected_urls =
                                Vec::with_capacity(range.len().saturating_mul(2));
                            for vidx in range.clone() {
                                if let Some(&real_idx) = indices.get(vidx) {
                                    if let Some(item) =
                                        this.library.session.watch_later.get(real_idx)
                                    {
                                        push_protected_thumb_urls(
                                            &mut protected_urls,
                                            &item.video_id,
                                            item.thumbnail_url.as_deref(),
                                        );
                                    }
                                }
                            }
                            this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                                tab: NavTab::Library,
                                library_tab: Some(LibraryTab::WatchLater),
                                playlist_id: None,
                                range: range.clone(),
                                urls: protected_urls,
                            });
                            let selected_vid = this
                                .selected_library_video_id(LibraryShortcutTab::WatchLater)
                                .map(str::to_string);
                            let rctx = this.make_library_row_render_ctx(selected_vid.as_deref());
                            let mut out = Vec::with_capacity(range.len());
                            for vidx in range {
                                if let Some(&real_idx) = indices.get(vidx) {
                                    if let Some(item) =
                                        this.library.session.watch_later.get(real_idx)
                                    {
                                        out.push(render_library_watch_later_row(
                                            real_idx,
                                            item,
                                            &rctx,
                                            &row_cbs,
                                            Some(row_height),
                                            row_actions_placement,
                                        ));
                                    }
                                }
                            }
                            out
                        },
                    )
                    .size_full();
                    let list_source = ScrollbarSource::Uniform(scroll_handle);
                    let wrapped = wrap_scroll_size_full(
                        vlist,
                        "ytb-lib-watch-later-vlist-scrollbar",
                        list_source,
                        self.library.watch_later_scrollbar.clone(),
                        self.library.watch_later_pane.clone(),
                        self.theme,
                        Some(self.autoscroll_bind(ScrollTargetKey::LibraryWatchLater, cx)),
                        cx,
                    );
                    Some(wrapped.into_any_element())
                } else {
                    self.clear_protected_thumbnail_keys();
                    None
                }
            }
            LibraryTab::Search => {
                let svc = self.library.session.service_filter;
                let count =
                    filtered_indices(&self.library.session.search_items, svc, |i| &i.video_id)
                        .len();
                if count > 0 {
                    let scroll_handle = self.library.search_scroll_handle.clone();
                    let row_cbs = row_callbacks;
                    let vlist = virtual_list(
                        "ytb-lib-search-vlist",
                        count,
                        row_height,
                        &scroll_handle,
                        cx,
                        move |this, range, window, cx| {
                            let cur_svc = this.library.session.service_filter;
                            let indices = filtered_indices(
                                &this.library.session.search_items,
                                cur_svc,
                                |i| &i.video_id,
                            );
                            this.schedule_library_vlist_prefetch(
                                LibraryTab::Search,
                                indices.len(),
                                &range,
                                window,
                                cx,
                            );
                            let mut protected_urls =
                                Vec::with_capacity(range.len().saturating_mul(2));
                            for vidx in range.clone() {
                                if let Some(&real_idx) = indices.get(vidx) {
                                    if let Some(item) =
                                        this.library.session.search_items.get(real_idx)
                                    {
                                        push_protected_thumb_urls(
                                            &mut protected_urls,
                                            &item.video_id,
                                            item.thumbnail_url.as_deref(),
                                        );
                                    }
                                }
                            }
                            this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                                tab: NavTab::Library,
                                library_tab: Some(LibraryTab::Search),
                                playlist_id: None,
                                range: range.clone(),
                                urls: protected_urls,
                            });
                            let selected_vid = this
                                .selected_library_video_id(LibraryShortcutTab::Search)
                                .map(str::to_string);
                            let rctx = this.make_library_row_render_ctx(selected_vid.as_deref());
                            let mut out = Vec::with_capacity(range.len());
                            for vidx in range {
                                if let Some(&real_idx) = indices.get(vidx) {
                                    if let Some(item) =
                                        this.library.session.search_items.get(real_idx)
                                    {
                                        out.push(render_library_search_row(
                                            real_idx,
                                            item,
                                            &rctx,
                                            &row_cbs,
                                            Some(row_height),
                                            row_actions_placement,
                                        ));
                                    }
                                }
                            }
                            out
                        },
                    )
                    .size_full();
                    let list_source = ScrollbarSource::Uniform(scroll_handle);
                    let wrapped = wrap_scroll_size_full(
                        vlist,
                        "ytb-lib-search-vlist-scrollbar",
                        list_source,
                        self.library.search_scrollbar.clone(),
                        self.library.search_pane.clone(),
                        self.theme,
                        Some(self.autoscroll_bind(ScrollTargetKey::LibrarySearch, cx)),
                        cx,
                    );
                    Some(wrapped.into_any_element())
                } else {
                    self.clear_protected_thumbnail_keys();
                    None
                }
            }
            LibraryTab::Playlists => {
                let svc = self.library.session.service_filter;
                let item_count =
                    filtered_indices(&self.library.session.playlist.items, svc, |i| &i.video_id)
                        .len();
                let count = item_count + usize::from(self.library.session.playlist.pl_has_more);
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
                                let cur_svc = this.library.session.service_filter;
                                let indices = filtered_indices(
                                    &this.library.session.playlist.items,
                                    cur_svc,
                                    |i| &i.video_id,
                                );
                                let len = indices.len();
                                this.schedule_library_vlist_prefetch(
                                    LibraryTab::Playlists,
                                    len,
                                    &range,
                                    window,
                                    cx,
                                );
                                let mut protected_urls =
                                    Vec::with_capacity(range.len().saturating_mul(2));
                                for vidx in range.clone() {
                                    if let Some(&real_idx) = indices.get(vidx) {
                                        if let Some(item) =
                                            this.library.session.playlist.items.get(real_idx)
                                        {
                                            push_protected_thumb_urls(
                                                &mut protected_urls,
                                                &item.video_id,
                                                item.thumbnail_url.as_deref(),
                                            );
                                        }
                                    }
                                }
                                this.sync_protected_thumbnail_keys(ProtectedThumbScope {
                                    tab: NavTab::Library,
                                    library_tab: Some(LibraryTab::Playlists),
                                    playlist_id: Some(pl_id),
                                    range: range.clone(),
                                    urls: protected_urls,
                                });
                                let selected_vid = this
                                    .selected_library_video_id(LibraryShortcutTab::Playlists)
                                    .map(str::to_string);
                                let rctx =
                                    this.make_library_row_render_ctx(selected_vid.as_deref());
                                let mut out = Vec::with_capacity(range.len());
                                for vidx in range {
                                    if let Some(&real_idx) = indices.get(vidx) {
                                        if let Some(item) =
                                            this.library.session.playlist.items.get(real_idx)
                                        {
                                            let q_playing = this
                                                .queue_store
                                                .is_playlist_playing_at(pl_id, &item.video_id);
                                            out.push(render_library_playlist_item_row(
                                                real_idx,
                                                pl_id,
                                                item,
                                                q_playing,
                                                &rctx,
                                                &row_cbs,
                                                Some(playlist_row_height),
                                                playlist_actions_placement,
                                            ));
                                        }
                                    } else if this.library.session.playlist.pl_has_more
                                        && vidx == len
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
                        let list_source = ScrollbarSource::Uniform(scroll_handle);
                        let wrapped = wrap_scroll_size_full(
                            vlist,
                            "ytb-lib-playlist-items-vlist-scrollbar",
                            list_source,
                            self.library.playlist_items_scrollbar.clone(),
                            self.library.playlist_items_pane.clone(),
                            self.theme,
                            Some(self.autoscroll_bind(ScrollTargetKey::LibraryPlaylistItems, cx)),
                            cx,
                        );
                        Some(wrapped.into_any_element())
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
        let e_svc = cx.entity().clone();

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
                on_select_service: Rc::new(move |svc, _, cx| {
                    e_svc.update(cx, |this, cx| {
                        if this.library.session.set_service_filter(svc) {
                            this.prune_shortcut_selection();
                            this.close_video_context_menu(cx);
                            let active = this.library.session.active_tab;
                            match active {
                                LibraryTab::History => {
                                    this.library_load_history_initial(cx);
                                }
                                LibraryTab::Playlists => {
                                    if let Some(pl_id) = this.library.session.playlist.selected_id {
                                        this.library_load_playlist_items_initial(pl_id, true, cx);
                                    }
                                }
                                _ => {
                                    this.ensure_library_thumbnails_around(
                                        active,
                                        0,
                                        DEFAULT_PREFETCH_VISIBLE_COUNT,
                                        cx,
                                    );
                                }
                            }
                            cx.notify();
                        }
                    });
                }),
                on_history_load_more,
                on_stats_reload: Rc::new(move |_, cx| {
                    e_stats.update(cx, |this, cx| this.library_reload_stats_manual(cx));
                }),
                stats_autoscroll: Some(self.autoscroll_bind(ScrollTargetKey::LibraryStats, cx)),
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
                    playlists_list_autoscroll: Some(
                        self.autoscroll_bind(ScrollTargetKey::LibraryPlaylists, cx),
                    ),
                },
            },
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_prefetch_targets_filter_by_service_before_indexing() {
        let items = vec![
            ("dQw4w9WgXcQ".to_string(), None),
            ("jNQXAC9IVRw".to_string(), None),
            ("tw:vod:1001".to_string(), None),
            ("tw:live:shroud".to_string(), None),
        ];
        let mut guard = PrefetchGuard::default();
        let tw_targets = collect_library_prefetch_targets(
            &items,
            LibraryServiceFilter::Twitch,
            &mut guard,
            0,
            2,
            |it| it.clone(),
        );
        assert_eq!(
            tw_targets
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["tw:vod:1001", "tw:live:shroud"]
        );

        let mut yt_guard = PrefetchGuard::default();
        let yt_targets = collect_library_prefetch_targets(
            &items,
            LibraryServiceFilter::YouTube,
            &mut yt_guard,
            0,
            2,
            |it| it.clone(),
        );
        assert_eq!(
            yt_targets
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["dQw4w9WgXcQ", "jNQXAC9IVRw"]
        );
    }
}
