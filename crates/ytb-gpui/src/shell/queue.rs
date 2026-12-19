//! キュー・直列化武装/永続化・ループ・A-B・ブックマーク・ライブ待機・統合 `QueuePanel`。

use std::collections::VecDeque;
use std::sync::Arc;

use gpui::{div, prelude::*, px, Context, Focusable, IntoElement, SharedString, Window};
use tokio::sync::oneshot;
use ytb_core::model::{normalize_video_id, VideoRef};
use ytb_core::workflow;

/// キュー連続再生開始時のレジューム設定（Issue #426: 常に先頭 0.0 秒から開始する）。
pub(super) const QUEUE_START_RESUME: bool = false;

use crate::components::button::{button, ButtonVariant};
use crate::components::scrollbar::{wrap_scroll_flex1, ScrollTargetKey, ScrollbarSource};
use crate::components::toast::ToastKind;
use crate::components::tooltip::text_tooltip;
use crate::i18n::{t, t_fmt};
use crate::logic::ab::ab_advance;
use crate::logic::bookmark::{
    bookmark_compare, bookmark_title, fmt_bookmark_sec, fmt_bookmark_sec_i64,
    normalize_bookmark_label,
};
use crate::logic::deeplink::OpenTarget;
use crate::logic::livewait::{live_wait_compare, wait_start_display};
use crate::logic::queue::{
    apply_invalidated_add_targets, is_pending_queue_add_current, next_rand_unit,
    pop_valid_pending_queue_add, queue_clear_gen_for, ArmTarget, PendingQueueAdd, PersistJob,
    PlaylistPersistOp, QueueEffects, QueueKey, QueuePanelSideTab, MAX_QUEUE_ITEMS,
};

use super::{NavTab, ShellView};

impl ShellView {
    // =========================================================================
    // Phase 4-3b キュー・ループ・A-B・ブックマーク・ライブ待機・deep link
    // =========================================================================

    /// 起動時の一時キュー・プレイリストキュー・ブックマーク・ライブ待機を単一タスクで一括復元する（`GPUI-OPT-02`）。
    /// 完了後に保留していた `queue` / `playlist_add` deep link を順次処理し、`cx.notify()` を 1 回に集約する。
    pub(super) fn hydrate_startup_state(&mut self, cx: &mut Context<Self>) {
        self.bookmarks_req = self.bookmarks_req.wrapping_add(1);
        self.live_waits_req = self.live_waits_req.wrapping_add(1);
        let bm_req = self.bookmarks_req;
        let lw_req = self.live_waits_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let temp = workflow::queue::queue_load(&db).await;
                    let pl_states = workflow::queue::queue_playlist_load(&db).await;
                    let mut restored_pls = Vec::new();
                    let pl_err = match pl_states {
                        Ok(states) => {
                            for state in states {
                                if let Ok(entries) =
                                    workflow::playlist::playlist_items(state.playlist_id, &db).await
                                {
                                    restored_pls.push((state, entries));
                                }
                            }
                            None
                        }
                        Err(e) => Some(e.to_string()),
                    };
                    let bookmarks_res = workflow::bookmark::bookmark_list(&db).await;
                    let live_waits_res = workflow::livewait::live_wait_list(&db).await;
                    (temp, restored_pls, pl_err, bookmarks_res, live_waits_res)
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                let mut fallback_ids = Vec::new();
                match res {
                    Ok((temp_res, restored_pls, pl_err, bookmarks_res, live_waits_res)) => {
                        match temp_res {
                            Ok(snap) => {
                                fallback_ids = view.queue_store.apply_restored_temp_queue(snap);
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                view.push_toast(
                                    t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
                                    ToastKind::Danger,
                                    cx,
                                );
                            }
                        }
                        if let Some(msg) = pl_err {
                            view.push_toast(
                                t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        for (state, entries) in restored_pls {
                            let fx = view
                                .queue_store
                                .apply_restored_playlist_queue(&state, &entries);
                            view.apply_queue_effects(fx, cx);
                        }

                        if view.bookmarks_req == bm_req {
                            match bookmarks_res {
                                Ok(mut list) => {
                                    list.sort_by(bookmark_compare);
                                    if view
                                        .bookmark_edit
                                        .should_cancel_for_list(list.iter().map(|b| b.id))
                                    {
                                        view.cancel_bookmark_label_edit(cx);
                                    }
                                    view.bookmarks = list;
                                }
                                Err(e) => {
                                    let msg = e.to_string();
                                    view.push_toast(
                                        t_fmt(
                                            view.lang,
                                            "bookmark.listFailed",
                                            &[("message", &msg)],
                                        ),
                                        ToastKind::Danger,
                                        cx,
                                    );
                                }
                            }
                        }

                        if view.live_waits_req == lw_req {
                            match live_waits_res {
                                Ok(mut list) => {
                                    list.sort_by(live_wait_compare);
                                    view.live_wait_ids =
                                        list.iter().map(|w| w.video_id.clone()).collect();
                                    view.live_waits = list;
                                }
                                Err(e) => {
                                    let msg = e.to_string();
                                    view.push_toast(
                                        t_fmt(
                                            view.lang,
                                            "livewait.listFailed",
                                            &[("message", &msg)],
                                        ),
                                        ToastKind::Danger,
                                        cx,
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }

                view.queue_init_done = true;
                let pending = std::mem::take(&mut view.pending_queue_deeplinks);
                for target in pending {
                    view.dispatch_queue_or_playlist_add(target, cx);
                }

                // フォールバック表示で保存されていた一時キュー項目を台帳・履歴から再補完
                if !fallback_ids.is_empty() {
                    let db_lookup = view.db.clone();
                    let rt_lookup = view.rt_handle.clone();
                    cx.spawn(async move |this, cx| {
                        let resolved = rt_lookup
                            .spawn(async move {
                                let mut out = Vec::new();
                                for id in fallback_ids {
                                    if let Ok(Some(v)) =
                                        workflow::queue::video_meta_lookup(&id, &db_lookup).await
                                    {
                                        if !v.title.is_empty() {
                                            out.push(v);
                                        }
                                    }
                                }
                                out
                            })
                            .await;
                        if let Ok(list) = resolved {
                            if !list.is_empty() {
                                let _ = this.update(cx, |view, cx| {
                                    for v in list {
                                        let fx = view.queue_store.remember_meta_if_present(&v);
                                        view.apply_queue_effects(fx, cx);
                                    }
                                    cx.notify();
                                });
                            }
                        }
                    })
                    .detach();
                }

                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn selected_queue_has_items(&self) -> bool {
        self.queue_store
            .queue_at(self.queue_store.selected_queue_key())
            .is_some_and(|q| !q.items.is_empty())
    }

    pub(super) fn close_save_playlist_input(&mut self, cx: &mut Context<Self>) {
        self.save_playlist.close();
        self.save_playlist_input
            .update(cx, |inp, cx| inp.set_text("", cx));
    }

    pub(super) fn open_save_playlist_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sel_key = self.queue_store.selected_queue_key();
        if !self.save_playlist.open(sel_key) {
            return;
        }
        self.save_playlist_input
            .update(cx, |inp, cx| inp.set_text("", cx));
        let fh = self.save_playlist_input.read(cx).focus_handle(cx);
        window.focus(&fh, cx);
    }

    pub(super) fn toggle_save_playlist_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.save_playlist.open {
            self.close_save_playlist_input(cx);
        } else {
            self.open_save_playlist_input(window, cx);
        }
    }

    pub(super) fn begin_bookmark_label_edit(
        &mut self,
        id: i64,
        initial_label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.bookmark_edit.begin_edit(id) {
            return;
        }
        self.bookmark_label_input.update(cx, |inp, cx| {
            inp.set_text(initial_label, cx);
        });
        let fh = self.bookmark_label_input.read(cx).focus_handle(cx);
        window.focus(&fh, cx);
    }

    pub(super) fn cancel_bookmark_label_edit(&mut self, cx: &mut Context<Self>) {
        self.bookmark_edit.cancel_edit();
        self.bookmark_label_input
            .update(cx, |inp, cx| inp.set_text("", cx));
    }

    pub(super) fn close_queue_panel(&mut self, cx: &mut Context<Self>) {
        self.queue_store.panel_open = false;
        self.cancel_autoscroll(cx);
        for sb in [
            &self.queue_items_scrollbar,
            &self.queue_waits_scrollbar,
            &self.queue_bookmarks_scrollbar,
        ] {
            sb.update(cx, |s, cx| {
                s.cancel_drag(cx);
            });
        }
        self.close_save_playlist_input(cx);
        self.cancel_bookmark_label_edit(cx);
    }

    pub(super) fn toggle_queue_panel(&mut self, cx: &mut Context<Self>) {
        self.cancel_autoscroll(cx);
        if self.queue_store.panel_open {
            self.close_queue_panel(cx);
        } else {
            self.queue_store.panel_open = true;
        }
    }

    pub(super) fn select_queue_panel_tab(&mut self, target_key: QueueKey, cx: &mut Context<Self>) {
        self.queue_items_scroll_handle
            .set_offset(gpui::point(px(0.0), px(0.0)));
        self.cancel_autoscroll(cx);
        self.queue_store.set_selected_panel(target_key);
        self.queue_store.panel_side_tab = None;
        self.close_save_playlist_input(cx);
        self.cancel_bookmark_label_edit(cx);
    }

    pub(super) fn open_queue_panel_for_key(
        &mut self,
        target_key: QueueKey,
        cx: &mut Context<Self>,
    ) {
        self.queue_store.panel_open = true;
        self.select_queue_panel_tab(target_key, cx);
    }

    pub(super) fn apply_queue_effects(&mut self, fx: QueueEffects, cx: &mut Context<Self>) {
        apply_invalidated_add_targets(&fx, &mut self.queue_add_pending, &mut self.queue_clear_gens);
        if fx.selected_queue_invalidated {
            self.queue_items_scroll_handle
                .set_offset(gpui::point(px(0.0), px(0.0)));
            self.cancel_autoscroll(cx);
        }
        if self.save_playlist.should_close_after_effects(
            self.queue_store.selected_queue_key(),
            fx.selected_queue_invalidated,
            self.selected_queue_has_items(),
        ) {
            self.close_save_playlist_input(cx);
        }
        for job in fx.persist_jobs {
            self.enqueue_persist(job, cx);
        }
        for target in fx.arm_targets {
            self.enqueue_arm(target, cx);
        }
    }

    /// インスタンス別 `player_set_queue` 直列化チェーンへ武装要求を投入する。
    fn enqueue_arm(&mut self, target: ArmTarget, cx: &mut Context<Self>) {
        let instance_id = match target {
            ArmTarget::Latest { instance_id, .. } | ArmTarget::Detached { instance_id } => {
                instance_id
            }
        };
        self.arm_pending
            .entry(instance_id)
            .or_default()
            .push_back(target);
        if !self.arm_in_flight.contains(&instance_id) {
            self.pump_arm_queue(instance_id, cx);
        }
    }

    fn pump_arm_queue(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        if self.arm_in_flight.contains(&instance_id) {
            return;
        }
        let next = self
            .arm_pending
            .get_mut(&instance_id)
            .and_then(VecDeque::pop_front);
        let Some(target) = next else {
            self.arm_pending.remove(&instance_id);
            return;
        };

        self.arm_in_flight.insert(instance_id);
        let playing_vid = self
            .cards
            .get(&instance_id)
            .map(|c| c.state.video_id.clone());
        let (is_cycle_loop, is_detached, override_vid) = match target {
            ArmTarget::Latest {
                is_cycle_loop,
                override_video_id,
                ..
            } => (is_cycle_loop, false, override_video_id),
            ArmTarget::Detached { .. } => (false, true, None),
        };
        let effective_vid = override_vid.as_deref().or(playing_vid.as_deref());
        let plan = self.queue_store.latest_plan(instance_id, effective_vid);
        let sent_seq = self.queue_store.armed_seq(instance_id);
        let arm_items = plan.to_arm_items();
        let loop_all = plan.loop_all;

        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::player_set_queue(
                        instance_id,
                        arm_items,
                        loop_all,
                        Some(sent_seq),
                        &players,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.arm_in_flight.remove(&instance_id);
                match res {
                    Ok(Ok(applied)) => {
                        if view
                            .queue_store
                            .on_arm_applied(instance_id, sent_seq, applied)
                        {
                            view.arm_pending.entry(instance_id).or_default().push_back(
                                ArmTarget::Latest {
                                    instance_id,
                                    is_cycle_loop: false,
                                    override_video_id: None,
                                },
                            );
                        }
                    }
                    Ok(Err(_)) | Err(_) => {
                        if !is_detached {
                            let fx = view.queue_store.on_arm_error(instance_id, is_cycle_loop);
                            view.apply_queue_effects(fx, cx);
                        }
                    }
                }
                view.pump_arm_queue(instance_id, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 一時キュー・プレイリストキューの write-through 永続化を直列実行する。
    fn enqueue_persist(&mut self, job: PersistJob, cx: &mut Context<Self>) {
        self.persist_queue.push_back(job);
        if !self.persist_in_flight {
            self.pump_persist_queue(cx);
        }
    }

    fn pump_persist_queue(&mut self, cx: &mut Context<Self>) {
        loop {
            let Some(job) = self.persist_queue.pop_front() else {
                for tx in self.persist_drain_waiters.drain(..) {
                    let _ = tx.send(());
                }
                return;
            };
            if let PersistJob::Playlist { gen, .. } = &job {
                if !self.queue_store.should_persist_playlist(*gen) {
                    continue;
                }
            }

            self.persist_in_flight = true;
            let db = self.db.clone();
            let rt = self.rt_handle.clone();
            cx.spawn(async move |this, cx| {
                let res = rt
                    .spawn(async move {
                        match job {
                            PersistJob::SaveTemp {
                                items,
                                current_index,
                            } => workflow::queue::queue_save(items, current_index, &db).await,
                            PersistJob::Playlist {
                                playlist_id,
                                op: PlaylistPersistOp::Save { current_index },
                                ..
                            } => {
                                workflow::queue::queue_playlist_save(
                                    playlist_id,
                                    current_index,
                                    &db,
                                )
                                .await
                            }
                            PersistJob::Playlist {
                                playlist_id,
                                op: PlaylistPersistOp::Clear,
                                ..
                            } => workflow::queue::queue_playlist_clear(playlist_id, &db).await,
                        }
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.persist_in_flight = false;
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "queue.persistFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "queue.persistFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                    view.pump_persist_queue(cx);
                });
            })
            .detach();
            return;
        }
    }

    /// `data_import` 連携用: 進行中永続化を出し切り、旧プレイリストキュー保存を抑止する。
    pub(super) fn begin_import_queue_guard(&mut self) -> oneshot::Receiver<()> {
        self.queue_store.begin_import_queue_guard();
        let (tx, rx) = oneshot::channel();
        if !self.persist_in_flight && self.persist_queue.is_empty() {
            let _ = tx.send(());
        } else {
            self.persist_drain_waiters.push(tx);
        }
        rx
    }

    /// `data_import` 連携用: インポートガード解除（未コミット時は保留操作を再送出）。
    pub(super) fn end_import_queue_guard(&mut self, committed: bool, cx: &mut Context<Self>) {
        let fx = self.queue_store.end_import_queue_guard(committed);
        self.apply_queue_effects(fx, cx);
        cx.notify();
    }

    /// `data_import` 連携用: プレイリストキューを破棄して DB から再復元する（一時キューは保持）。
    pub(super) fn refresh_queues(&mut self, cx: &mut Context<Self>) {
        let fx = self.queue_store.prepare_refresh_queues();
        self.apply_queue_effects(fx, cx);
        let drain_rx = if !self.persist_in_flight && self.persist_queue.is_empty() {
            None
        } else {
            let (tx, rx) = oneshot::channel();
            self.persist_drain_waiters.push(tx);
            Some(rx)
        };
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            if let Some(rx) = drain_rx {
                let _ = rx.await;
            }
            let res = rt
                .spawn(async move {
                    let states = workflow::queue::queue_playlist_load(&db).await?;
                    let mut restored = Vec::new();
                    for s in states {
                        if let Ok(entries) =
                            workflow::playlist::playlist_items(s.playlist_id, &db).await
                        {
                            restored.push((s, entries));
                        }
                    }
                    Ok::<_, workflow::WorkflowError>(restored)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(restored)) => {
                        for (state, entries) in restored {
                            let fx = view
                                .queue_store
                                .apply_restored_playlist_queue(&state, &entries);
                            view.apply_queue_effects(fx, cx);
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// deep link `queue` / `playlist_add` を実行する（`init_queue` 完了後に呼ばれる）。
    pub(super) fn dispatch_queue_or_playlist_add(
        &mut self,
        target: OpenTarget,
        cx: &mut Context<Self>,
    ) {
        match target {
            OpenTarget::Queue { video_id } => {
                self.dispatch_queue_add(video_id, cx);
            }
            OpenTarget::PlaylistAdd {
                video_id,
                playlist_id,
            } => {
                let db = self.db.clone();
                let meta_resolver = Arc::clone(&self.meta_resolver);
                let ytapi = Arc::clone(&self.ytapi);
                let innertube = Arc::clone(&self.innertube);
                let rt = self.rt_handle.clone();
                let vid_add = video_id.clone();
                let db_add = db.clone();
                let mr_add = Arc::clone(&meta_resolver);
                cx.spawn(async move |this, cx| {
                    let res = rt
                        .spawn(async move {
                            let meta = workflow::queue::video_meta_lookup(&vid_add, &db_add)
                                .await
                                .ok()
                                .flatten();
                            let needs_resolve =
                                meta.as_ref().map(|m| m.title.is_empty()).unwrap_or(true);
                            let video = VideoRef {
                                video_id: vid_add.clone(),
                                title: meta
                                    .as_ref()
                                    .filter(|m| !m.title.is_empty())
                                    .map(|m| m.title.clone())
                                    .unwrap_or_else(|| vid_add.clone()),
                                channel_id: meta.as_ref().and_then(|m| m.channel_id.clone()),
                                channel_title: meta.as_ref().and_then(|m| m.channel_title.clone()),
                                thumbnail_url: meta.as_ref().and_then(|m| m.thumbnail_url.clone()),
                            };
                            workflow::playlist::playlist_add(playlist_id, video, &db_add, &mr_add)
                                .await?;
                            let name = workflow::playlist::playlist_list(&db_add)
                                .await
                                .ok()
                                .and_then(|list| {
                                    list.into_iter()
                                        .find(|p| p.id == playlist_id)
                                        .map(|p| p.name)
                                })
                                .unwrap_or_else(|| format!("#{playlist_id}"));
                            Ok::<_, workflow::WorkflowError>((name, needs_resolve))
                        })
                        .await;
                    let mut should_resolve = false;
                    let _ = this.update(cx, |view, cx| match res {
                        Ok(Ok((name, needs_resolve))) => {
                            should_resolve = needs_resolve;
                            view.on_playlist_item_added_across_views(playlist_id, cx);
                            view.push_toast(
                                t_fmt(view.lang, "library.playlist.added", &[("name", &name)]),
                                ToastKind::Success,
                                cx,
                            );
                        }
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "library.playlist.addFailed",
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
                                    "library.playlist.addFailed",
                                    &[("message", &msg)],
                                ),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    });
                    // 遅延メタ解決は playlist_items へ再挿入せず、文字列主キー video_id の
                    // 既存 videos 行のみを補完する（import_epoch 越え誤挿入・削除済み復活を防止）。
                    if should_resolve {
                        let resolved = rt
                            .spawn(async move {
                                let v = workflow::queue::video_meta_resolve(
                                    &video_id, &ytapi, &innertube,
                                )
                                .await
                                .ok()
                                .flatten()?;
                                if v.title.is_empty() {
                                    return None;
                                }
                                let _ = workflow::queue::video_enrich_existing(
                                    v.clone(),
                                    &db,
                                    &meta_resolver,
                                )
                                .await;
                                Some(v)
                            })
                            .await
                            .ok()
                            .flatten();
                        if let Some(v) = resolved {
                            let _ = this.update(cx, |view, cx| {
                                let fx = view.queue_store.remember_meta_if_present(&v);
                                view.apply_queue_effects(fx, cx);
                                if (view.library.session.initialized
                                    || view.active_tab == NavTab::Library)
                                    && view.library.session.playlist.selected_id
                                        == Some(playlist_id)
                                {
                                    view.library_on_playlist_item_added(playlist_id, cx);
                                }
                                cx.notify();
                            });
                        }
                    }
                })
                .detach();
            }
            _ => {}
        }
    }

    /// 動画 ID をキュー追加 FIFO キューへ積み、到着順を保って
    /// `video_meta_lookup` → `queue_add` → 未解決時 `video_meta_resolve` でメタ補完する。
    fn dispatch_queue_add(&mut self, video_id: String, cx: &mut Context<Self>) {
        let target_key = self.queue_store.selected_queue_key();
        let clear_gen = queue_clear_gen_for(&self.queue_clear_gens, target_key);
        self.queue_add_pending.push_back(PendingQueueAdd {
            video_id,
            target_key,
            clear_gen,
        });
        if !self.queue_add_in_flight {
            self.pump_queue_add(cx);
        }
    }

    fn pump_queue_add(&mut self, cx: &mut Context<Self>) {
        if self.queue_add_in_flight {
            return;
        }
        let Some(PendingQueueAdd {
            video_id,
            target_key,
            clear_gen: captured_clear_gen,
        }) = pop_valid_pending_queue_add(&mut self.queue_add_pending, &self.queue_clear_gens)
        else {
            return;
        };
        self.queue_add_in_flight = true;

        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let innertube = Arc::clone(&self.innertube);
        let rt = self.rt_handle.clone();
        let vid_lookup = video_id.clone();
        cx.spawn(async move |this, cx| {
            let meta = rt
                .spawn(async move {
                    workflow::queue::video_meta_lookup(&vid_lookup, &db)
                        .await
                        .ok()
                        .flatten()
                })
                .await
                .ok()
                .flatten();

            let needs_resolve = meta.as_ref().map(|m| m.title.is_empty()).unwrap_or(true);
            let video_ref = meta.unwrap_or_else(|| VideoRef {
                video_id: video_id.clone(),
                title: String::new(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            });

            let mut added = false;
            let _ = this.update(cx, |view, cx| {
                view.queue_add_in_flight = false;
                if is_pending_queue_add_current(
                    &view.queue_clear_gens,
                    target_key,
                    captured_clear_gen,
                ) {
                    match view.queue_store.queue_add_to_target(target_key, &video_ref) {
                        Ok(Some(fx)) => {
                            added = true;
                            view.apply_queue_effects(fx, cx);
                            view.push_toast(
                                t(view.lang, "queue.added").to_string(),
                                ToastKind::Info,
                                cx,
                            );
                        }
                        Ok(None) => {}
                        Err(_) => {
                            let max_s = MAX_QUEUE_ITEMS.to_string();
                            let limit_msg =
                                t_fmt(view.lang, "queue.limitExceeded", &[("max", &max_s)]);
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "deeplink.queueFailed",
                                    &[("message", &limit_msg)],
                                ),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    }
                }
                view.pump_queue_add(cx);
                cx.notify();
            });

            // 低速な外部メタ解決は FIFO キュー解放後に非同期継続し、
            // 完了時点でいずれかのキューに現存する動画のみへ反映する。
            if added && needs_resolve {
                let resolved = rt
                    .spawn(async move {
                        workflow::queue::video_meta_resolve(&video_id, &ytapi, &innertube)
                            .await
                            .ok()
                            .flatten()
                    })
                    .await
                    .ok()
                    .flatten();
                if let Some(v) = resolved {
                    let _ = this.update(cx, |view, cx| {
                        let fx = view.queue_store.remember_meta_if_present(&v);
                        view.apply_queue_effects(fx, cx);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub(super) fn trigger_queue_add_from_input(&mut self, cx: &mut Context<Self>) {
        let query = self.play_input.read(cx).text().trim().to_string();
        if query.is_empty() {
            return;
        }
        let Some(video_id) = normalize_video_id(&query) else {
            self.push_toast(
                t(self.lang, "deeplink.unsupported").to_string(),
                ToastKind::Warn,
                cx,
            );
            return;
        };
        let target = OpenTarget::Queue { video_id };
        if self.queue_init_done {
            self.dispatch_queue_or_playlist_add(target, cx);
        } else {
            self.pending_queue_deeplinks.push(target);
        }
    }

    pub(super) fn cycle_player_loop(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let fx = self.queue_store.cycle_loop(instance_id);
        self.apply_queue_effects(fx, cx);
        cx.notify();
    }

    pub(super) fn cycle_player_ab(
        &mut self,
        instance_id: u32,
        video_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.ab_in_flight.contains(&instance_id) {
            return;
        }
        let cur = self.ab_store.state_for(instance_id, &video_id);
        let expected_gen = self.ab_store.generation(instance_id);
        let step = ab_advance(cur);
        self.ab_in_flight.insert(instance_id);

        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        let next_state = step.next;
        let action = step.action;
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { players.control(instance_id, &action).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.ab_in_flight.remove(&instance_id);
                match res {
                    Ok(Ok(())) => {
                        // 実行中に動画切替・再起動・ループ解除が起きていない場合のみ更新する
                        if view
                            .cards
                            .get(&instance_id)
                            .is_some_and(|c| c.state.video_id == video_id)
                        {
                            view.ab_store.apply_success_if_gen(
                                instance_id,
                                &video_id,
                                expected_gen,
                                next_state,
                            );
                        }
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
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn queue_play_start(&mut self, key: QueueKey, cx: &mut Context<Self>) {
        if self.queue_starting.contains(&key) {
            return;
        }
        let Some(q) = self.queue_store.queue_at(key) else {
            return;
        };
        if q.instance_id.is_some() {
            return;
        }
        let Some((launched_uid, vid)) = q.items.get(q.index).map(|e| (e.uid, e.video_id.clone()))
        else {
            return;
        };
        self.queue_starting.insert(key);
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(
                        &vid,
                        QUEUE_START_RESUME,
                        None,
                        None,
                        &players,
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.queue_starting.remove(&key);
                match res {
                    Ok(Ok(instance_id)) => {
                        let fx = view.queue_store.start_queue_from_launched(
                            key,
                            launched_uid,
                            instance_id,
                        );
                        view.apply_queue_effects(fx, cx);
                        if view.navigate_on_play {
                            view.switch_tab_respecting_unsaved(NavTab::Play, cx);
                        }
                    }
                    Ok(Err(e)) => {
                        view.push_play_error_toast(&e, "queue.startFailed", cx);
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "queue.startFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn submit_save_queue_as_playlist(&mut self, cx: &mut Context<Self>) {
        let name = self.save_playlist_input.read(cx).text().trim().to_string();
        if name.is_empty() {
            return;
        }
        let sel_key = self.queue_store.selected_queue_key();
        let Some(items) = self.queue_store.save_items_for(sel_key) else {
            return;
        };
        let Some((captured_key, save_gen)) = self.save_playlist.begin_save(sel_key) else {
            return;
        };
        cx.notify();
        let db = self.db.clone();
        let meta_resolver = Arc::clone(&self.meta_resolver);
        let event_sink = Arc::clone(&self.event_sink);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::queue::queue_save_as_playlist(
                        &name,
                        items,
                        &db,
                        &meta_resolver,
                        event_sink.as_ref(),
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                let succeeded = matches!(res, Ok(Ok(_)));
                // 対象キューとセッション世代の双方一致時のみ busy 解除・閉鎖・入力クリアを行う
                if view
                    .save_playlist
                    .finish_save(captured_key, save_gen, succeeded)
                {
                    view.save_playlist_input
                        .update(cx, |inp, cx| inp.set_text("", cx));
                }
                match res {
                    Ok(Ok(pl)) => {
                        view.push_toast(
                            t_fmt(view.lang, "queue.savedAsPlaylist", &[("name", &pl.name)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "queue.saveAsPlaylistFailed",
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
                                "queue.saveAsPlaylistFailed",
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
        cx.notify();
    }

    pub(super) fn refresh_bookmarks(&mut self, cx: &mut Context<Self>) {
        self.bookmarks_req = self.bookmarks_req.wrapping_add(1);
        let req = self.bookmarks_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::bookmark::bookmark_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.bookmarks_req != req {
                    return;
                }
                match res {
                    Ok(Ok(mut list)) => {
                        list.sort_by(bookmark_compare);
                        if view
                            .bookmark_edit
                            .should_cancel_for_list(list.iter().map(|b| b.id))
                        {
                            view.cancel_bookmark_label_edit(cx);
                        }
                        view.bookmarks = list;
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.listFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.listFailed", &[("message", &msg)]),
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

    pub(super) fn add_bookmark(
        &mut self,
        video_id: String,
        position_sec: f64,
        cx: &mut Context<Self>,
    ) {
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::bookmark::bookmark_add(&video_id, position_sec, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(Some(saved))) => {
                    let pos = fmt_bookmark_sec_i64(saved.position_sec);
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.saved", &[("position", &pos)]),
                        ToastKind::Success,
                        cx,
                    );
                    view.refresh_bookmarks(cx);
                }
                Ok(Ok(None)) => {
                    let pos = fmt_bookmark_sec(position_sec);
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.duplicate", &[("position", &pos)]),
                        ToastKind::Info,
                        cx,
                    );
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.addFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.addFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn remove_bookmark(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.bookmark_edit.should_cancel_for_removed(id) {
            self.cancel_bookmark_label_edit(cx);
        }
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::bookmark::bookmark_remove(id, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(())) => {
                    view.push_toast(
                        t(view.lang, "bookmark.removed").to_string(),
                        ToastKind::Info,
                        cx,
                    );
                    view.refresh_bookmarks(cx);
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.removeFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.removeFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(super) fn commit_bookmark_label_edit(&mut self, cx: &mut Context<Self>) {
        let Some((id, edit_gen)) = self.bookmark_edit.begin_save() else {
            return;
        };
        let pos_sec = self
            .bookmarks
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.position_sec)
            .unwrap_or(0);
        let raw = self.bookmark_label_input.read(cx).text().to_string();
        let label = normalize_bookmark_label(&raw, pos_sec);
        cx.notify();
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::bookmark::bookmark_set_label(id, &label, &db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                let succeeded = matches!(res, Ok(Ok(_)));
                // 対象 ID・編集世代の双方一致時のみ saving 解除・編集終了・入力クリアを行う
                if view.bookmark_edit.finish_save(id, edit_gen, succeeded) {
                    view.bookmark_label_input
                        .update(cx, |inp, cx| inp.set_text("", cx));
                }
                match res {
                    Ok(Ok(_)) => {
                        view.push_toast(
                            t(view.lang, "bookmark.labelSaved").to_string(),
                            ToastKind::Success,
                            cx,
                        );
                        view.refresh_bookmarks(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.labelFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "bookmark.labelFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn play_bookmark(&mut self, video_id: String, position_sec: i64, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(
                        &video_id,
                        false,
                        None,
                        Some(position_sec.max(0) as f64),
                        &players,
                        &db,
                    )
                    .await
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
                    view.push_play_error_toast(&e, "bookmark.playFailed", cx);
                }
                Err(e) => {
                    let msg = e.to_string();
                    view.push_toast(
                        t_fmt(view.lang, "bookmark.playFailed", &[("message", &msg)]),
                        ToastKind::Danger,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_live_waits(&mut self, cx: &mut Context<Self>) {
        self.live_waits_req = self.live_waits_req.wrapping_add(1);
        let req = self.live_waits_req;
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { workflow::livewait::live_wait_list(&db).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.live_waits_req != req {
                    return;
                }
                match res {
                    Ok(Ok(mut list)) => {
                        list.sort_by(live_wait_compare);
                        view.live_wait_ids = list.iter().map(|w| w.video_id.clone()).collect();
                        view.live_waits = list;
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "livewait.listFailed", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "livewait.listFailed", &[("message", &msg)]),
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

    fn remove_live_wait(&mut self, video_id: String, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let event_sink = Arc::clone(&self.event_sink);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::livewait::live_wait_remove(&video_id, &db, event_sink.as_ref()).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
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
            });
        })
        .detach();
    }

    // =========================================================================
    // 統合 QueuePanel（一時キュー・プレイリストキュー・待機タブ・ブックマークタブ）
    // =========================================================================

    pub(super) fn render_queue_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let sel_key = self.queue_store.selected_queue_key();
        let side_tab = self.queue_store.panel_side_tab;

        // 上部タブバー（一時キュー・プレイリストキュー群・待機・ブックマーク + 閉じる）
        let mut tabs = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1();

        let temp_active = side_tab.is_none() && sel_key.is_none();
        tabs = tabs.child(
            div()
                .id("qp-tab-temp")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .bg(if temp_active {
                    theme.bg_selected
                } else {
                    theme.bg
                })
                .border_1()
                .border_color(if temp_active {
                    theme.accent
                } else {
                    theme.border
                })
                .text_color(if temp_active {
                    theme.accent_bright
                } else {
                    theme.fg_muted
                })
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.select_queue_panel_tab(None, cx);
                    cx.notify();
                }))
                .child(t(lang, "queue.tab.temp").to_string()),
        );

        for (&key, q) in self.queue_store.queues() {
            let Some(pid) = key else { continue };
            let active = side_tab.is_none() && sel_key == key;
            let name = q.playlist_name.clone();
            let tooltip_name = name.clone();
            tabs = tabs.child(
                div()
                    .id(("qp-tab-pl", pid as usize))
                    .max_w(px(140.0))
                    .truncate()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .text_xs()
                    .bg(if active { theme.bg_selected } else { theme.bg })
                    .border_1()
                    .border_color(if active { theme.accent } else { theme.border })
                    .text_color(if active {
                        theme.accent_bright
                    } else {
                        theme.fg_muted
                    })
                    .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                    .active(move |s| s.bg(theme.bg_active))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_queue_panel_tab(Some(pid), cx);
                        cx.notify();
                    }))
                    .tooltip(text_tooltip(tooltip_name, theme))
                    .child(name),
            );
        }

        let waits_active = side_tab == Some(QueuePanelSideTab::Waits);
        let waits_label = if self.live_waits.is_empty() {
            t(lang, "livewait.tab").to_string()
        } else {
            format!("{} ({})", t(lang, "livewait.tab"), self.live_waits.len())
        };
        tabs = tabs.child(
            div()
                .id("qp-tab-waits")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .bg(if waits_active {
                    theme.bg_selected
                } else {
                    theme.bg
                })
                .border_1()
                .border_color(if waits_active {
                    theme.accent
                } else {
                    theme.border
                })
                .text_color(if waits_active {
                    theme.accent_bright
                } else {
                    theme.fg_muted
                })
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.cancel_autoscroll(cx);
                    this.queue_store.panel_side_tab = Some(QueuePanelSideTab::Waits);
                    this.close_save_playlist_input(cx);
                    this.cancel_bookmark_label_edit(cx);
                    cx.notify();
                }))
                .child(waits_label),
        );

        let bm_active = side_tab == Some(QueuePanelSideTab::Bookmarks);
        let bm_label = if self.bookmarks.is_empty() {
            t(lang, "bookmark.tab").to_string()
        } else {
            format!("{} ({})", t(lang, "bookmark.tab"), self.bookmarks.len())
        };
        tabs = tabs.child(
            div()
                .id("qp-tab-bookmarks")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .bg(if bm_active {
                    theme.bg_selected
                } else {
                    theme.bg
                })
                .border_1()
                .border_color(if bm_active {
                    theme.accent
                } else {
                    theme.border
                })
                .text_color(if bm_active {
                    theme.accent_bright
                } else {
                    theme.fg_muted
                })
                .hover(move |s| s.bg(theme.bg_hover).text_color(theme.fg))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.cancel_autoscroll(cx);
                    this.queue_store.panel_side_tab = Some(QueuePanelSideTab::Bookmarks);
                    this.close_save_playlist_input(cx);
                    cx.notify();
                }))
                .child(bm_label),
        );

        let top_bar = div()
            .flex()
            .items_start()
            .justify_between()
            .gap_1()
            .pb_2()
            .border_b_1()
            .border_color(theme.border)
            .child(tabs)
            .child(
                button(
                    "qp-close",
                    "×",
                    ButtonVariant::Ghost,
                    false,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.close_queue_panel(cx);
                        cx.notify();
                    }),
                )
                .flex_shrink_0()
                .tooltip(text_tooltip(t(lang, "queue.panel.close.tooltip"), theme)),
            );

        let panel_body = match side_tab {
            Some(QueuePanelSideTab::Waits) => self.render_queue_waits_body(cx).into_any_element(),
            Some(QueuePanelSideTab::Bookmarks) => {
                self.render_queue_bookmarks_body(cx).into_any_element()
            }
            None => self.render_queue_items_body(sel_key, cx).into_any_element(),
        };

        div()
            .id("ytb-queue-panel")
            .w(px(340.0))
            .flex_shrink_0()
            .h_full()
            .bg(theme.bg_panel)
            .border_l_1()
            .border_color(theme.border)
            .p(px(metrics.row_pad_y + 2.0))
            .flex()
            .flex_col()
            .gap_2()
            .child(top_bar)
            .child(panel_body)
    }

    fn render_queue_items_body(
        &self,
        sel_key: QueueKey,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let sel = self.queue_store.queue_at(sel_key);
        let item_count = sel.map_or(0, |q| q.items.len());
        let is_running = sel.is_some_and(|q| q.instance_id.is_some());
        let starting = self.queue_starting.contains(&sel_key);
        let can_shuffle = sel.is_some_and(|q| q.items.len().saturating_sub(q.index + 1) >= 2);

        let mut controls = div().flex().flex_wrap().items_center().gap_1().child(
            div()
                .text_xs()
                .text_color(theme.fg)
                .child(format!("{} ({item_count})", t(lang, "queue.panel.title"))),
        );

        if is_running {
            controls = controls.child(button(
                "qp-stop",
                t(lang, "library.playlist.queueStop"),
                ButtonVariant::Default,
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    let fx = this.queue_store.queue_stop(sel_key);
                    this.apply_queue_effects(fx, cx);
                    cx.notify();
                }),
            ));
        } else {
            controls = controls.child(button(
                "qp-play",
                t(lang, "queue.play"),
                ButtonVariant::Primary,
                item_count == 0 || starting,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.queue_play_start(sel_key, cx);
                }),
            ));
        }

        controls = controls
            .child(button(
                "qp-shuffle",
                t(lang, "queue.shuffle"),
                ButtonVariant::Default,
                !can_shuffle,
                theme,
                cx.listener(move |this, _, _, cx| {
                    let fx = this.queue_store.queue_shuffle_rest(sel_key, next_rand_unit);
                    this.apply_queue_effects(fx, cx);
                    cx.notify();
                }),
            ))
            .child(button(
                "qp-save-pl-toggle",
                t(lang, "queue.saveAsPlaylist"),
                ButtonVariant::Default,
                item_count == 0 || self.save_playlist.busy,
                theme,
                cx.listener(|this, _, window, cx| {
                    this.toggle_save_playlist_input(window, cx);
                    cx.notify();
                }),
            ))
            .child(button(
                "qp-clear",
                t(lang, "queue.clear"),
                ButtonVariant::Danger,
                item_count == 0,
                theme,
                cx.listener(move |this, _, _, cx| {
                    let fx = this.queue_store.discard_queue(sel_key);
                    this.apply_queue_effects(fx, cx);
                    cx.notify();
                }),
            ));

        let mut container = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(controls);

        if self.save_playlist.open && item_count > 0 {
            let name_empty = self.save_playlist_input.read(cx).text().trim().is_empty();
            container = container.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.save_playlist_input.clone()),
                    )
                    .child(button(
                        "qp-save-pl-submit",
                        t(lang, "library.playlist.create"),
                        ButtonVariant::Primary,
                        name_empty || self.save_playlist.busy,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.submit_save_queue_as_playlist(cx);
                        }),
                    )),
            );
        }

        if let Some(q) = sel.filter(|q| !q.items.is_empty()) {
            let mut list = div()
                .id("qp-items-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.queue_items_scroll_handle)
                // 右端スクロールバーの 10px ヒット帯と操作ボタンの物理干渉を避ける
                .pr(px(10.0))
                .flex()
                .flex_col()
                .gap_1();
            let total = q.items.len();
            for (i, item) in q.items.iter().enumerate() {
                let meta = self.queue_store.meta_of(&item.video_id);
                let is_playing = q.instance_id.is_some() && q.playing_current && i == q.index;
                let row = div()
                    .id(("qp-item", item.uid as usize))
                    .p_1p5()
                    .rounded_sm()
                    .bg(if is_playing {
                        theme.bg_selected
                    } else {
                        theme.bg
                    })
                    .border_1()
                    .border_color(if is_playing {
                        theme.accent
                    } else {
                        theme.border
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.fg_muted)
                                            .child(format!("{}.", i + 1)),
                                    )
                                    .when(is_playing, |el| {
                                        el.child(
                                            div()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(theme.accent)
                                                .text_xs()
                                                .text_color(theme.on_accent)
                                                .child(t(lang, "queue.playingBadge").to_string()),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .text_color(theme.fg)
                                            .child(meta.title),
                                    ),
                            )
                            .when_some(meta.channel_title, |el, ch| {
                                el.child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.fg_muted)
                                        .child(ch),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .flex_shrink_0()
                            .child(
                                button(
                                    SharedString::from(format!("qp-up-{}", item.uid)),
                                    "↑",
                                    ButtonVariant::Ghost,
                                    i == 0,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        if i > 0 {
                                            let fx = this.queue_store.queue_move(sel_key, i, i - 1);
                                            this.apply_queue_effects(fx, cx);
                                            cx.notify();
                                        }
                                    }),
                                )
                                .tooltip(text_tooltip(t(lang, "queue.moveUp.tooltip"), theme)),
                            )
                            .child(
                                button(
                                    SharedString::from(format!("qp-down-{}", item.uid)),
                                    "↓",
                                    ButtonVariant::Ghost,
                                    i + 1 >= total,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        let fx = this.queue_store.queue_move(sel_key, i, i + 1);
                                        this.apply_queue_effects(fx, cx);
                                        cx.notify();
                                    }),
                                )
                                .tooltip(text_tooltip(t(lang, "queue.moveDown.tooltip"), theme)),
                            )
                            .child(
                                button(
                                    SharedString::from(format!("qp-rm-{}", item.uid)),
                                    "×",
                                    ButtonVariant::Danger,
                                    false,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        let fx = this.queue_store.queue_remove_at(sel_key, i);
                                        this.apply_queue_effects(fx, cx);
                                        cx.notify();
                                    }),
                                )
                                .tooltip(text_tooltip(t(lang, "queue.remove"), theme)),
                            ),
                    );
                list = list.child(row);
            }
            let items_source = ScrollbarSource::Scroll(self.queue_items_scroll_handle.clone());
            container = container.child(wrap_scroll_flex1(
                list,
                "qp-items-scroll-scrollbar",
                items_source,
                self.queue_items_scrollbar.clone(),
                self.queue_items_pane.clone(),
                theme,
                Some(self.autoscroll_bind(ScrollTargetKey::QueueItems, cx)),
                cx,
            ));
        } else {
            container = container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "queue.empty").to_string()),
            );
        }

        container
    }

    fn render_queue_waits_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let mut container = div().flex_1().min_h_0().flex().flex_col().gap_2().child(
            div().text_xs().text_color(theme.fg).child(format!(
                "{} ({})",
                t(lang, "livewait.tab"),
                self.live_waits.len()
            )),
        );

        if self.live_waits.is_empty() {
            return container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "livewait.empty").to_string()),
            );
        }

        let mut list = div()
            .id("qp-waits-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.queue_waits_scroll_handle)
            .pr(px(10.0))
            .flex()
            .flex_col()
            .gap_1();

        for (idx, w) in self.live_waits.iter().enumerate() {
            let vid = w.video_id.clone();
            let start_text = wait_start_display(w.scheduled_start_ms, self.tz_offset_minutes, lang);
            list = list.child(
                div()
                    .id(("qp-wait", idx))
                    .p_1p5()
                    .rounded_sm()
                    .bg(theme.bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.fg)
                                    .child(w.title.clone()),
                            )
                            .when_some(w.channel_title.clone(), |el, ch| {
                                el.child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.fg_muted)
                                        .child(ch),
                                )
                            })
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.accent)
                                    .child(start_text),
                            ),
                    )
                    .child(
                        button(
                            SharedString::from(format!("qp-wait-rm-{idx}")),
                            "×",
                            ButtonVariant::Danger,
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.remove_live_wait(vid.clone(), cx);
                            }),
                        )
                        .tooltip(text_tooltip(t(lang, "livewait.remove"), theme)),
                    ),
            );
        }
        let waits_source = ScrollbarSource::Scroll(self.queue_waits_scroll_handle.clone());
        container = container.child(wrap_scroll_flex1(
            list,
            "qp-waits-scroll-scrollbar",
            waits_source,
            self.queue_waits_scrollbar.clone(),
            self.queue_waits_pane.clone(),
            theme,
            Some(self.autoscroll_bind(ScrollTargetKey::QueueWaits, cx)),
            cx,
        ));
        container
    }

    fn render_queue_bookmarks_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let mut container = div().flex_1().min_h_0().flex().flex_col().gap_2().child(
            div().text_xs().text_color(theme.fg).child(format!(
                "{} ({})",
                t(lang, "bookmark.tab"),
                self.bookmarks.len()
            )),
        );

        if self.bookmarks.is_empty() {
            return container.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "bookmark.empty").to_string()),
            );
        }

        let mut list = div()
            .id("qp-bookmarks-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.queue_bookmarks_scroll_handle)
            .pr(px(10.0))
            .flex()
            .flex_col()
            .gap_1();

        for b in &self.bookmarks {
            let id = b.id;
            let vid = b.video_id.clone();
            let pos_sec = b.position_sec;
            let pos_label = fmt_bookmark_sec_i64(pos_sec);
            let title = bookmark_title(b).to_string();
            let label = b.label.clone();
            let editing = self.bookmark_edit.editing_id == Some(id);

            let mut text_col = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().truncate().text_xs().text_color(theme.fg).child(title));
            if editing {
                text_col = text_col.child(self.bookmark_label_input.clone());
            } else {
                text_col = text_col.child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(label.clone()),
                );
            }

            let mut actions = div().flex().items_center().gap_0p5().flex_shrink_0();
            if editing {
                actions = actions.child(button(
                    SharedString::from(format!("qp-bm-save-{id}")),
                    t(lang, "bookmark.labelSave"),
                    ButtonVariant::Primary,
                    self.bookmark_edit.saving,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.commit_bookmark_label_edit(cx);
                    }),
                ));
            } else {
                let edit_label = label;
                actions = actions.child(button(
                    SharedString::from(format!("qp-bm-edit-{id}")),
                    t(lang, "bookmark.edit"),
                    ButtonVariant::Ghost,
                    self.bookmark_edit.saving,
                    theme,
                    cx.listener(move |this, _, window, cx| {
                        this.begin_bookmark_label_edit(id, edit_label.clone(), window, cx);
                        cx.notify();
                    }),
                ));
            }
            actions = actions.child(
                button(
                    SharedString::from(format!("qp-bm-rm-{id}")),
                    "×",
                    ButtonVariant::Danger,
                    false,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.remove_bookmark(id, cx);
                    }),
                )
                .tooltip(text_tooltip(t(lang, "bookmark.remove"), theme)),
            );

            list = list.child(
                div()
                    .id(("qp-bm", id as usize))
                    .p_1p5()
                    .rounded_sm()
                    .bg(theme.bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        button(
                            SharedString::from(format!("qp-bm-play-{id}")),
                            pos_label,
                            ButtonVariant::Ghost,
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.play_bookmark(vid.clone(), pos_sec, cx);
                            }),
                        )
                        .tooltip(text_tooltip(t(lang, "bookmark.play"), theme)),
                    )
                    .child(text_col)
                    .child(actions),
            );
        }

        let bm_source = ScrollbarSource::Scroll(self.queue_bookmarks_scroll_handle.clone());
        container = container.child(wrap_scroll_flex1(
            list,
            "qp-bookmarks-scroll-scrollbar",
            bm_source,
            self.queue_bookmarks_scrollbar.clone(),
            self.queue_bookmarks_pane.clone(),
            theme,
            Some(self.autoscroll_bind(ScrollTargetKey::QueueBookmarks, cx)),
            cx,
        ));
        container
    }
}

#[cfg(test)]
mod tests {
    use super::super::queue_panel_surface_of;
    use crate::logic::bookmark::BookmarkEditState;
    use crate::logic::deeplink::{
        plan_open_url_dispatch, OpenTarget, OpenUrlDispatch, SeqDeduper,
    };
    use crate::logic::queue::{
        apply_player_media_title_to_queue, QueuePanelSideTab, QueueStore, SavePlaylistInputState,
    };
    use crate::logic::shell_notify::{
        should_notify_shell_on_player_state, PlayerStateNotifyInput, QueuePanelSurface, ShellTab,
    };
    use crate::logic::shortcuts::{
        can_dispatch_shortcut, has_visible_focused_text_input, is_bookmark_label_input_visible,
        is_save_playlist_input_visible, ShortcutAction, ShortcutGuard, TextInputFocusState,
    };
    use ytb_core::model::VideoRef;

    /// QL-17: 起動時 `pending_queue_deeplinks` 保留ドレイン契約と、
    /// `QueuePanelSurface`・インライン入力欄自動閉鎖・ショートカット抑止・再描画通知の横断連動を検証する。
    #[test]
    fn ql_17_startup_deeplink_drain_and_queue_panel_surface_contracts() {
        // 1) 初期化未完了時は Queue / PlaylistAdd を FIFO 保留し、重複 seq を弾き、Video は保留しない
        let mut dedup = SeqDeduper::with_capacity(8);
        let mut pending: Vec<OpenTarget> = Vec::new();
        let queue_url = "yt-browser://queue?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw";
        let pl_add_url =
            "yt-browser://playlist_add?url=https%3A%2F%2Fyoutu.be%2Faqz-KE-bpKQ&playlist_id=7";
        let video_url = "yt-browser://open?url=https%3A%2F%2Fyoutu.be%2FLXb3EKWsInQ";

        match plan_open_url_dispatch(&mut dedup, 1, queue_url, false) {
            OpenUrlDispatch::BufferPendingQueueTarget(target) => pending.push(target),
            other => panic!("expected buffered queue target, got {other:?}"),
        }
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 1, queue_url, false),
            OpenUrlDispatch::IgnoreDuplicate
        );
        match plan_open_url_dispatch(&mut dedup, 2, pl_add_url, false) {
            OpenUrlDispatch::BufferPendingQueueTarget(target) => pending.push(target),
            other => panic!("expected buffered playlist_add target, got {other:?}"),
        }
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 3, video_url, false),
            OpenUrlDispatch::PlayVideo {
                video_id: "LXb3EKWsInQ".to_string(),
                start_sec: None,
            }
        );

        // 初期化完了後は std::mem::take で FIFO ドレインし、後続は即時 DispatchQueueTarget となる
        let drained = std::mem::take(&mut pending);
        assert!(pending.is_empty());
        assert_eq!(
            drained,
            vec![
                OpenTarget::Queue {
                    video_id: "jNQXAC9IVRw".to_string(),
                },
                OpenTarget::PlaylistAdd {
                    video_id: "aqz-KE-bpKQ".to_string(),
                    playlist_id: 7,
                },
            ]
        );
        assert_eq!(
            plan_open_url_dispatch(&mut dedup, 4, queue_url, true),
            OpenUrlDispatch::DispatchQueueTarget(OpenTarget::Queue {
                video_id: "jNQXAC9IVRw".to_string(),
            })
        );

        // ドレインされた Queue 項目を投入した直後は非空となり、保存入力欄が維持される
        let mut store = QueueStore::new();
        let mut save_state = SavePlaylistInputState::default();
        let mut bm_state = BookmarkEditState::default();
        let _ = store
            .queue_add(&VideoRef {
                video_id: "jNQXAC9IVRw".to_string(),
                title: "jNQXAC9IVRw".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            })
            .expect("queue add succeeds");
        let sel_key = store.selected_queue_key();
        assert_eq!(sel_key, None);
        assert!(save_state.open(sel_key));
        assert!(bm_state.begin_edit(42));
        assert!(!save_state.should_close_after_effects(sel_key, false, true));

        // 2) 全 4 Surface で可視判定・再描画通知契約を検証する
        for (idx, (open, side_tab, expected_surface)) in [
            (false, None, QueuePanelSurface::Closed),
            (true, None, QueuePanelSurface::QueueList),
            (
                true,
                Some(QueuePanelSideTab::Waits),
                QueuePanelSurface::Waits,
            ),
            (
                true,
                Some(QueuePanelSideTab::Bookmarks),
                QueuePanelSurface::Bookmarks,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            store.panel_open = open;
            store.panel_side_tab = side_tab;
            let surface = queue_panel_surface_of(&store);
            assert_eq!(surface, expected_surface);

            let on_queue_items = surface == QueuePanelSurface::QueueList;
            let on_bookmarks = surface == QueuePanelSurface::Bookmarks;
            let has_items = store
                .queue_at(store.selected_queue_key())
                .is_some_and(|q| !q.items.is_empty());
            assert_eq!(
                is_save_playlist_input_visible(open, on_queue_items, save_state.open, has_items),
                expected_surface == QueuePanelSurface::QueueList
            );
            assert_eq!(
                is_bookmark_label_input_visible(
                    open,
                    on_bookmarks,
                    !bm_state.should_cancel_for_list([42]),
                ),
                expected_surface == QueuePanelSurface::Bookmarks
            );

            // 非 Play タブでは QueueList 表示中の初回タイトル補完のみシェル再描画通知される
            let vid = format!("vidQl17_{idx:03}");
            let _ = store.remember_meta(&VideoRef {
                video_id: vid.clone(),
                title: vid.clone(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
            });
            let (_fx, queue_title_changed) =
                apply_player_media_title_to_queue(&mut store, &vid, "Resolved");
            assert_eq!(queue_title_changed, on_queue_items);
            assert_eq!(
                should_notify_shell_on_player_state(PlayerStateNotifyInput {
                    active_tab: ShellTab::Feed,
                    queue_surface: surface,
                    is_new_card: false,
                    state_unchanged: false,
                    display_changed: false,
                    chat_panel_changed: false,
                    queue_title_changed,
                }),
                on_queue_items
            );
        }

        // 3) 一時キュー空化と編集中ブックマーク消滅／削除後は自動閉鎖判定が true になり、
        //    残存フォーカスハンドルがショートカットを恒久抑止しない
        store.panel_open = true;
        store.panel_side_tab = None;
        let remove_fx = store.queue_remove_at(None, 0);
        let has_items_after_remove = store
            .queue_at(store.selected_queue_key())
            .is_some_and(|q| !q.items.is_empty());
        assert!(!has_items_after_remove);
        assert!(save_state.should_close_after_effects(
            store.selected_queue_key(),
            remove_fx.selected_queue_invalidated,
            has_items_after_remove,
        ));
        assert!(bm_state.should_cancel_for_list([99]));
        assert!(bm_state.should_cancel_for_removed(42));
        save_state.close();
        bm_state.cancel_edit();

        let stale_inputs = [
            TextInputFocusState {
                visible: is_save_playlist_input_visible(
                    store.panel_open,
                    true,
                    save_state.open,
                    has_items_after_remove,
                ),
                handle_focused: true,
            },
            TextInputFocusState {
                visible: is_bookmark_label_input_visible(
                    store.panel_open,
                    true,
                    bm_state.editing_id.is_some(),
                ),
                handle_focused: true,
            },
        ];
        assert!(!has_visible_focused_text_input(&stale_inputs));
        assert!(can_dispatch_shortcut(
            true,
            ShortcutAction::QueueToggle,
            ShortcutGuard {
                text_input_focused: has_visible_focused_text_input(&stale_inputs),
                ..Default::default()
            },
        ));
    }
}
