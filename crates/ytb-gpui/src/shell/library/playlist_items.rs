//! ライブラリ画面 `/library` のプレイリスト項目操作（読込・並替・一括操作・連続再生キュー・削除/復元）。

use std::sync::Arc;
use std::time::Duration;

use gpui::Context;
use ytb_core::model::PlaylistEntry;
use ytb_core::workflow;

use crate::components::toast::{ToastAction, ToastKind};
use crate::components::video_context_menu::{
    should_close_context_menu_on_library_item_removal, should_close_context_menu_on_library_reload,
};
use crate::i18n::{t, t_fmt};
use crate::logic::async_guard::InFlightPermit;
use crate::logic::feed::DEFAULT_PREFETCH_VISIBLE_COUNT;
use crate::logic::library::{
    find_playlist_name, normalize_library_search_query, LibraryServiceFilter, LibraryTab,
};
use crate::logic::playlist::{
    video_ref_from_playlist_entry, BulkPlaylistOp, PLAYLIST_ITEMS_PAGE_LIMIT,
};
use crate::logic::queue::{PersistJob, QueueEffects};

use super::super::{NavTab, ShellView};

/// プレイリスト連続再生開始・切替時のレジューム設定（Issue #426: 常に先頭 0.0 秒から開始する）。
const PLAYLIST_QUEUE_RESUME: bool = false;

impl ShellView {
    /// プレイリスト項目一覧の再取得反映後に、コンテキストメニュー・ショートカット選択・先読みを整える。
    fn sync_playlist_items_after_reload(&mut self, cx: &mut Context<Self>) {
        let valid_ids: std::collections::HashSet<&str> = self
            .library
            .session
            .playlist
            .items
            .iter()
            .map(|i| i.video_id.as_str())
            .collect();
        if should_close_context_menu_on_library_reload(
            self.context_menu.target(),
            self.library.session.active_tab == LibraryTab::Playlists,
            true,
            |vid| valid_ids.contains(vid),
        ) {
            self.close_video_context_menu(cx);
        }
        self.prune_shortcut_selection();
        self.ensure_library_thumbnails_around(
            LibraryTab::Playlists,
            0,
            DEFAULT_PREFETCH_VISIBLE_COUNT,
            cx,
        );
    }
    /// 共有 `VideoContextMenu` からのプレイリスト追加完了時に一覧と選択中項目を同期する。
    pub(in crate::shell) fn library_on_playlist_item_added(
        &mut self,
        playlist_id: i64,
        cx: &mut Context<Self>,
    ) {
        self.library_refresh_playlists(cx);
        if !normalize_library_search_query(&self.library.session.search_query).is_empty() {
            self.library_refresh_search_now(cx);
        }
        if self.library.session.playlist.selected_id == Some(playlist_id) {
            let svc = self.library.session.service_filter;
            let service_param = svc.as_db_filter().map(str::to_string);
            self.library.session.playlist.items_service_filtered = svc != LibraryServiceFilter::All;
            self.library.session.playlist_loaded_service = Some(svc);
            let req = self.library.session.playlist.items_req.issue();
            let db = self.db.clone();
            let rt = self.rt_handle.clone();
            cx.spawn(async move |this, cx| {
                let res = rt
                    .spawn(async move {
                        workflow::playlist::playlist_items_page_for_service(
                            playlist_id,
                            None,
                            None,
                            service_param,
                            &db,
                        )
                        .await
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if let Ok(Ok(items)) = res {
                        if view
                            .library
                            .session
                            .playlist
                            .apply_full_items(req, playlist_id, items)
                        {
                            view.sync_playlist_items_after_reload(cx);
                            cx.notify();
                        }
                    } else if view.library.session.playlist.items_req.is_current(req) {
                        view.library.session.playlist_loaded_service = None;
                    }
                });
            })
            .detach();
        }
    }

    pub(super) fn library_load_playlist_items_initial(
        &mut self,
        playlist_id: i64,
        reset_scroll: bool,
        cx: &mut Context<Self>,
    ) {
        let svc = self.library.session.service_filter;
        let service_param = svc.as_db_filter().map(str::to_string);
        self.library.session.playlist.items_service_filtered = svc != LibraryServiceFilter::All;
        self.library.session.playlist_loaded_service = Some(svc);
        let req = self.library.session.playlist.select_playlist(playlist_id);
        if reset_scroll {
            self.library.reset_playlist_items_scroll();
            self.cancel_autoscroll(cx);
        }
        self.prune_shortcut_selection();
        cx.notify();

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_items_page_for_service(
                        playlist_id,
                        None,
                        Some(PLAYLIST_ITEMS_PAGE_LIMIT),
                        service_param,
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
                        view.sync_playlist_items_after_reload(cx);
                        cx.notify();
                    }
                }
                Ok(Err(e)) => {
                    if view.library.session.playlist.finish_items_err(req) {
                        view.library.session.playlist_loaded_service = None;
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
                        view.library.session.playlist_loaded_service = None;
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

    pub(in crate::shell) fn library_playlist_load_more_items(&mut self, cx: &mut Context<Self>) {
        let Some(pl_id) = self.library.session.playlist.selected_id else {
            return;
        };
        let Some((req, tail_pos)) = self.library.session.playlist.begin_load_more(pl_id) else {
            return;
        };
        let service_param = self
            .library
            .session
            .service_filter
            .as_db_filter()
            .map(str::to_string);
        cx.notify();

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_items_page_for_service(
                        pl_id,
                        tail_pos,
                        Some(PLAYLIST_ITEMS_PAGE_LIMIT),
                        service_param,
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

    pub(in crate::shell) fn library_playlist_move_item(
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
        if self.library.session.service_filter != LibraryServiceFilter::All {
            // 並替中にサービス絞り込みへ切り替わった場合は部分集合での上書きを中止し、
            // 直前コミット済みの順序・カーソルを現行サービス条件で再同期する（#703）。
            self.library.session.playlist.sort_pending_after_reorder = None;
            self.library.session.playlist.reorder_busy = false;
            self.library.session.playlist.reorder_again = false;
            self.library.session.playlist.sort_busy = false;
            self.reconcile_playlist_items_after_stale_mutation(pl_id, cx);
            cx.notify();
            return;
        }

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
        let req_before = self.library.session.playlist.items_req.current();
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
                        let sync_action = view
                            .library
                            .session
                            .resolve_post_playlist_mutation_sync(pl_id, req_before);
                        let started_bulk = view.finish_playlist_item_reorder(cx);
                        if !started_bulk {
                            view.apply_post_mutation_sync_action(pl_id, sync_action, cx);
                        }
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

    fn finish_playlist_item_reorder(&mut self, cx: &mut Context<Self>) -> bool {
        self.library.session.playlist.reorder_busy = false;
        self.library.session.playlist.reorder_again = false;
        if let Some((pending_pl, pending_op)) = self
            .library
            .session
            .playlist
            .sort_pending_after_reorder
            .take()
        {
            if self.library.session.service_filter != LibraryServiceFilter::All {
                self.library.session.playlist.sort_busy = false;
                cx.notify();
                return false;
            }
            self.execute_playlist_bulk_op(pending_pl, pending_op, cx);
            true
        } else {
            cx.notify();
            false
        }
    }

    fn apply_post_mutation_sync_action(
        &mut self,
        pl_id: i64,
        action: crate::pages::library::PostMutationSyncAction,
        cx: &mut Context<Self>,
    ) {
        match action {
            crate::pages::library::PostMutationSyncAction::None => {}
            crate::pages::library::PostMutationSyncAction::ReloadCurrentService => {
                self.library_load_playlist_items_initial(pl_id, false, cx);
            }
            crate::pages::library::PostMutationSyncAction::InvalidateLoadedService => {
                self.library
                    .session
                    .invalidate_playlist_items_loaded_state();
            }
        }
    }

    fn reconcile_playlist_items_after_stale_mutation(
        &mut self,
        pl_id: i64,
        cx: &mut Context<Self>,
    ) {
        if self.library.session.playlist.selected_id != Some(pl_id) {
            return;
        }
        let action = if self.library.session.active_tab == LibraryTab::Playlists {
            crate::pages::library::PostMutationSyncAction::ReloadCurrentService
        } else {
            crate::pages::library::PostMutationSyncAction::InvalidateLoadedService
        };
        self.apply_post_mutation_sync_action(pl_id, action, cx);
    }

    fn refetch_full_playlist_items(&mut self, pl_id: i64, cx: &mut Context<Self>) {
        let svc = self.library.session.service_filter;
        let service_param = svc.as_db_filter().map(str::to_string);
        self.library.session.playlist.items_service_filtered = svc != LibraryServiceFilter::All;
        self.library.session.playlist_loaded_service = Some(svc);
        let req = self.library.session.playlist.items_req.issue();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::playlist::playlist_items_page_for_service(
                        pl_id,
                        None,
                        None,
                        service_param,
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Ok(Ok(items)) = res {
                    if view
                        .library
                        .session
                        .playlist
                        .apply_full_items(req, pl_id, items)
                    {
                        view.sync_playlist_items_after_reload(cx);
                        cx.notify();
                    }
                } else if view.library.session.playlist.items_req.is_current(req) {
                    view.library.session.playlist_loaded_service = None;
                }
            });
        })
        .detach();
    }

    pub(in crate::shell) fn library_playlist_bulk_op(
        &mut self,
        op: BulkPlaylistOp,
        cx: &mut Context<Self>,
    ) {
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
        if self.library.session.service_filter != LibraryServiceFilter::All
            || self.library.session.playlist.selected_id != Some(pl_id)
            || self.library.session.playlist.syncing_id == Some(pl_id)
        {
            self.library.session.playlist.sort_busy = false;
            cx.notify();
            return;
        }
        let req = self.library.session.playlist.items_req.issue();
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
                            view.sync_playlist_items_after_reload(cx);
                            view.push_toast(t(view.lang, done_key), ToastKind::Success, cx);
                        } else {
                            let sync_action = view
                                .library
                                .session
                                .resolve_post_playlist_mutation_sync(pl_id, req);
                            if sync_action != crate::pages::library::PostMutationSyncAction::None {
                                view.apply_post_mutation_sync_action(pl_id, sync_action, cx);
                                view.push_toast(t(view.lang, done_key), ToastKind::Success, cx);
                            }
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

    pub(in crate::shell) fn library_playlist_queue_stop(
        &mut self,
        playlist_id: i64,
        cx: &mut Context<Self>,
    ) {
        let fx = self.queue_store.queue_stop(Some(playlist_id));
        self.apply_queue_effects(fx, cx);
        cx.notify();
    }

    pub(in crate::shell) fn library_playlist_play_queue(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(pl_id) = self.library.session.playlist.selected_id else {
            return;
        };
        let Some(permit) = self
            .library
            .session
            .playlist
            .play_queue_busy
            .try_acquire(())
        else {
            return;
        };
        cx.notify();

        // サービス絞り込み中は表示項目が部分集合のため、キュー再生時はフィルタ済み一覧を上書きせず
        // DB から未フィルタ全件を取得して対象動画位置から再生を開始する（#703）。
        if self.library.session.service_filter != LibraryServiceFilter::All {
            let Some(target_vid) = self
                .library
                .session
                .playlist
                .items
                .get(index)
                .map(|i| i.video_id.clone())
            else {
                permit.release();
                cx.notify();
                return;
            };
            let db = self.db.clone();
            let rt = self.rt_handle.clone();
            cx.spawn(async move |this, cx| {
                let res = rt
                    .spawn(async move { workflow::playlist::playlist_items(pl_id, &db).await })
                    .await;
                let _ = this.update(cx, |view, cx| match res {
                    Ok(Ok(full_items)) => {
                        let Some(start_idx) =
                            full_items.iter().position(|i| i.video_id == target_vid)
                        else {
                            permit.release();
                            cx.notify();
                            return;
                        };
                        view.launch_playlist_queue_from_items(
                            pl_id, full_items, start_idx, permit, cx,
                        );
                    }
                    Ok(Err(e)) => {
                        permit.release();
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                        cx.notify();
                    }
                    Err(e) => {
                        permit.release();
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
            return;
        }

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
                            view.launch_playlist_queue_from(pl_id, index, permit, cx);
                        } else {
                            permit.release();
                            cx.notify();
                        }
                    }
                    Ok(Err(e)) => {
                        permit.release();
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "library.failed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                        cx.notify();
                    }
                    Err(e) => {
                        permit.release();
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
            self.launch_playlist_queue_from(pl_id, index, permit, cx);
        }
    }

    fn launch_playlist_queue_from(
        &mut self,
        pl_id: i64,
        index: usize,
        permit: InFlightPermit<()>,
        cx: &mut Context<Self>,
    ) {
        let items = self.library.session.playlist.items.clone();
        self.launch_playlist_queue_from_items(pl_id, items, index, permit, cx);
    }

    fn launch_playlist_queue_from_items(
        &mut self,
        pl_id: i64,
        items: Vec<PlaylistEntry>,
        index: usize,
        permit: InFlightPermit<()>,
        cx: &mut Context<Self>,
    ) {
        if self.library.session.playlist.selected_id != Some(pl_id) {
            permit.release();
            cx.notify();
            return;
        }
        let Some(target) = items.get(index) else {
            permit.release();
            cx.notify();
            return;
        };
        let target_vid = target.video_id.clone();
        let pl_name = find_playlist_name(&self.library.session.video_actions.playlists, pl_id);
        let running_id = self
            .queue_store
            .queue_at(Some(pl_id))
            .and_then(|q| q.instance_id);
        if let Some(inst_id) = running_id {
            if self.player_switch_in_flight.contains(&inst_id) {
                permit.release();
                cx.notify();
                return;
            }
            self.player_switch_in_flight.insert(inst_id);
        }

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
                            PLAYLIST_QUEUE_RESUME,
                            None,
                            &players,
                            &db,
                        )
                        .await?;
                        Ok::<u32, workflow::WorkflowError>(inst_id)
                    } else {
                        workflow::player::play_video(
                            &target_vid,
                            PLAYLIST_QUEUE_RESUME,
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
                permit.release();
                if let Some(inst_id) = running_id {
                    view.player_switch_in_flight.remove(&inst_id);
                }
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
                        view.push_play_error_toast(&e, "library.playlist.queueFailed", cx);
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

    pub(in crate::shell) fn library_playlist_remove_item(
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
        let Some(permit) = self
            .library
            .session
            .playlist
            .item_mut_in_flight
            .try_acquire(key.clone())
        else {
            return;
        };
        cx.notify();

        let fallback_pos = entry.position;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::playlist::playlist_remove(pl_id, &vid, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                permit.release();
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
                                view.context_menu.target(),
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

    pub(in crate::shell) fn library_playlist_restore_item(
        &mut self,
        playlist_id: i64,
        entry: PlaylistEntry,
        lowered_tail_on_remove: bool,
        cx: &mut Context<Self>,
    ) {
        let key = (playlist_id, entry.video_id.clone());
        let Some(permit) = self
            .library
            .session
            .playlist
            .item_mut_in_flight
            .try_acquire(key.clone())
        else {
            return;
        };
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
                permit.release();
                match res {
                    Ok(Ok(restored)) => {
                        let matches_filter = view
                            .library
                            .session
                            .service_filter
                            .matches_video_id(&restored.video_id);
                        let outcome = view.library.session.playlist.apply_restored_item_local(
                            playlist_id,
                            restored,
                            removed_pos,
                            lowered_tail_on_remove,
                            snapshot_before,
                            matches_filter,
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
}

#[cfg(test)]
mod tests {
    use super::PLAYLIST_QUEUE_RESUME;
    use crate::shell::queue::QUEUE_START_RESUME;
    use ytb_core::db::Db;
    use ytb_core::workflow::player::resolve_playback_start_sec;

    /// Issue #426 回帰テスト: 未完了履歴（position_sec > 0, completed = false）が存在しても、
    /// プレイリスト連続再生（`PLAYLIST_QUEUE_RESUME`）およびキュー開始（`QUEUE_START_RESUME`）は
    /// 常に 0.0 秒から開始され、対照群である単発レジューム再生（`resume = true`）は履歴位置を
    /// 維持することを検証する。
    #[test]
    fn issue426_playlist_and_queue_launch_start_at_zero_even_with_unfinished_history() {
        let db = Db::connect_in_memory().unwrap();
        let vid = "dQw4w9WgXcQ";
        db.history_update_progress(vid, "Sample", 123.0, Some(300), false)
            .unwrap();

        let playlist_start =
            resolve_playback_start_sec(vid, PLAYLIST_QUEUE_RESUME, None, &db).unwrap();
        assert_eq!(playlist_start, 0.0);

        let queue_start = resolve_playback_start_sec(vid, QUEUE_START_RESUME, None, &db).unwrap();
        assert_eq!(queue_start, 0.0);

        // 対照群: 単発再生のレジューム指定では未完了履歴の位置が復元される
        let single_resume_start = resolve_playback_start_sec(vid, true, None, &db).unwrap();
        assert_eq!(single_resume_start, 123.0);
    }
}
