//! ライブラリ画面 `/library` のプレイリスト一覧管理（作成・インポート・改名・削除・並替・外部同期）。

use std::sync::Arc;

use gpui::{Context, Focusable, Window};
use ytb_core::model::Playlist;
use ytb_core::workflow;

use crate::components::toast::ToastKind;
use crate::components::video_context_menu::{
    should_close_context_menu_on_library_reload, should_close_context_menu_on_library_reset,
};
use crate::i18n::{t, t_fmt};
use crate::logic::feed::DEFAULT_PREFETCH_VISIBLE_COUNT;
use crate::logic::library::{
    append_playlist_if_absent, normalize_library_search_query, normalize_optional_playlist_name,
    replace_playlist_in_snapshot, update_playlist_synced_at_in_snapshot, LibraryTab,
};
use crate::logic::playlist::{ListRefreshDecision, ListRefreshStep};
use crate::logic::shortcuts::ShortcutRowKey;

use super::super::{NavTab, ShellView};

impl ShellView {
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
    pub(in crate::shell) fn reconcile_playlists_snapshot(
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
                    && should_close_context_menu_on_library_reset(self.context_menu.target())
                {
                    self.close_video_context_menu(cx);
                }
                self.prune_shortcut_selection();
            }
        }
        self.propagate_playlists_to_other_views(playlists);
    }

    /// 権威あるプレイリスト一覧スナップショットを `/library` および全画面へ反映する。
    pub(super) fn apply_authoritative_playlists_snapshot(
        &mut self,
        playlists: Vec<Playlist>,
        cx: &mut Context<Self>,
    ) {
        self.reconcile_playlists_snapshot(&playlists, cx);
        self.library.session.video_actions.playlists = playlists;
    }

    /// プレイリスト一覧の直列化再取得（`refreshPlaylists` 準拠）。
    pub(in crate::shell) fn library_refresh_playlists(&mut self, cx: &mut Context<Self>) {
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
                            let updated = update_playlist_synced_at_in_snapshot(
                                &view.library.session.video_actions.playlists,
                                pl_id,
                                synced_at.as_deref(),
                            );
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
                            let updated = update_playlist_synced_at_in_snapshot(
                                &view.library.session.video_actions.playlists,
                                pl_id,
                                synced_at.as_deref(),
                            );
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
    pub(in crate::shell) fn on_library_playlists_changed_event(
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
                    if should_close_context_menu_on_library_reset(self.context_menu.target()) {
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

    pub(in crate::shell) fn library_playlist_create(&mut self, cx: &mut Context<Self>) {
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
                        view.cancel_autoscroll(cx);
                        let next = append_playlist_if_absent(
                            &view.library.session.video_actions.playlists,
                            pl,
                        );
                        view.apply_authoritative_playlists_snapshot(next, cx);
                        if view.library.session.active_tab == LibraryTab::Playlists
                            && should_close_context_menu_on_library_reset(
                                view.context_menu.target(),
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

    pub(in crate::shell) fn library_playlist_import(&mut self, cx: &mut Context<Self>) {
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
        let name = normalize_optional_playlist_name(
            self.library.playlist_import_name_input.read(cx).text(),
        );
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
                        let next = append_playlist_if_absent(
                            &view.library.session.video_actions.playlists,
                            pl,
                        );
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

    pub(in crate::shell) fn library_select_playlist(
        &mut self,
        playlist_id: i64,
        cx: &mut Context<Self>,
    ) {
        if self.library.session.active_tab == LibraryTab::Playlists {
            self.clear_protected_thumbnail_keys();
            if should_close_context_menu_on_library_reset(self.context_menu.target()) {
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

    pub(in crate::shell) fn library_playlist_begin_rename(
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
        fh.focus(window, cx);
        cx.notify();
    }

    pub(in crate::shell) fn library_playlist_cancel_rename(&mut self, cx: &mut Context<Self>) {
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

    pub(in crate::shell) fn library_playlist_commit_rename(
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
        let edit_gen = self.library.session.playlist.renaming_edit_gen.current();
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
                    && view
                        .library
                        .session
                        .playlist
                        .renaming_edit_gen
                        .is_current(edit_gen);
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

    pub(in crate::shell) fn library_playlist_delete(
        &mut self,
        playlist_id: i64,
        cx: &mut Context<Self>,
    ) {
        let Some(permit) = self
            .library
            .session
            .playlist
            .deleting_playlist_ids
            .try_acquire(playlist_id)
        else {
            return;
        };
        cx.notify();

        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::playlist::playlist_delete(playlist_id, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                permit.release();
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
                                    view.context_menu.target(),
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

    pub(in crate::shell) fn library_playlist_move_list(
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

    pub(in crate::shell) fn library_playlist_sync(&mut self, cx: &mut Context<Self>) {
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
                        let next = replace_playlist_in_snapshot(
                            &view.library.session.video_actions.playlists,
                            &outcome.playlist,
                        );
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
                        let svc = view.library.session.service_filter;
                        let service_param = svc.as_db_filter().map(str::to_string);
                        view.library.session.playlist.items_service_filtered =
                            svc != crate::logic::library::LibraryServiceFilter::All;
                        view.library.session.playlist_loaded_service = Some(svc);
                        let req = view.library.session.playlist.items_req.issue();
                        view.library.session.playlist.sync_reloading = true;
                        let db_reload = view.db.clone();
                        let rt_reload = view.rt_handle.clone();
                        cx.spawn(async move |this2, cx2| {
                            let reload_res = rt_reload
                                .spawn(async move {
                                    workflow::playlist::playlist_items_page_for_service(
                                        pl_id,
                                        None,
                                        page_limit,
                                        service_param,
                                        &db_reload,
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
                                            v.context_menu.target(),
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
                                } else if v.library.session.playlist.items_req.is_current(req) {
                                    v.library.session.playlist_loaded_service = None;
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
}
