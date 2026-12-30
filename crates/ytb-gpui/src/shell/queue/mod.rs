//! キュー・直列化武装/永続化・ループ・A-B・ブックマーク・ライブ待機・統合 QueuePanel。

mod bookmarks_and_waits;
mod operations;
mod render;

use std::collections::VecDeque;
use std::sync::Arc;

use gpui::{Context, Focusable, UniformListScrollHandle, Window};
use tokio::sync::oneshot;
use ytb_core::workflow;

use crate::components::toast::ToastKind;
use crate::i18n::t_fmt;
use crate::logic::bookmark::bookmark_compare;
use crate::logic::livewait::live_wait_compare;
use crate::logic::queue::{
    apply_invalidated_add_targets, is_fallback_title, ArmTarget, PersistJob, PlaylistPersistOp,
    QueueEffects, QueueKey,
};
use crate::logic::smtc::SmtcMetaSnapshot;

use super::ShellView;

/// プレイリストキュー復元で個別 `playlist_items` 取得に失敗したエラー一覧を通知文面へ要約する。
pub(super) fn format_playlist_restore_failures(failures: &[(i64, String)]) -> Option<String> {
    if failures.is_empty() {
        return None;
    }
    const MAX_SHOWN: usize = 3;
    let shown: Vec<String> = failures
        .iter()
        .take(MAX_SHOWN)
        .map(|(playlist_id, err)| format!("#{playlist_id}: {err}"))
        .collect();
    if failures.len() > MAX_SHOWN {
        Some(format!(
            "{} (+{})",
            shown.join(", "),
            failures.len() - MAX_SHOWN
        ))
    } else {
        Some(shown.join(", "))
    }
}

/// キュー連続再生開始時のレジューム設定（Issue #426: 常に先頭 0.0 秒から開始する）。
pub(super) const QUEUE_START_RESUME: bool = false;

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
                    let mut failed_pls = Vec::new();
                    let pl_err = match pl_states {
                        Ok(states) => {
                            for state in states {
                                match workflow::playlist::playlist_items(state.playlist_id, &db)
                                    .await
                                {
                                    Ok(entries) => restored_pls.push((state, entries)),
                                    Err(e) => {
                                        let err_msg = e.to_string();
                                        tracing::warn!(
                                            playlist_id = state.playlist_id,
                                            error = %err_msg,
                                            "プレイリストキューの復元項目取得に失敗"
                                        );
                                        failed_pls.push((state.playlist_id, err_msg));
                                    }
                                }
                            }
                            format_playlist_restore_failures(&failed_pls)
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

    fn open_save_playlist_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sel_key = self.queue_store.selected_queue_key();
        if !self.save_playlist.open(sel_key) {
            return;
        }
        self.save_playlist_input
            .update(cx, |inp, cx| inp.set_text("", cx));
        let fh = self.save_playlist_input.read(cx).focus_handle(cx);
        window.focus(&fh, cx);
    }

    fn toggle_save_playlist_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.save_playlist.open {
            self.close_save_playlist_input(cx);
        } else {
            self.open_save_playlist_input(window, cx);
        }
    }

    fn begin_bookmark_label_edit(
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

    fn close_queue_panel(&mut self, cx: &mut Context<Self>) {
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

    fn select_queue_panel_tab(&mut self, target_key: QueueKey, cx: &mut Context<Self>) {
        self.queue_items_scroll_handle = UniformListScrollHandle::new();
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
        self.apply_queue_effects_inner(fx, None, cx);
    }

    pub(super) fn apply_queue_effects_inner(
        &mut self,
        fx: QueueEffects,
        excluded_smtc_instance: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        apply_invalidated_add_targets(&fx, &mut self.queue_add_pending, &mut self.queue_clear_gens);
        if fx.selected_queue_invalidated {
            self.queue_items_scroll_handle = UniformListScrollHandle::new();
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
        self.sync_smtc_meta_for_active_cards(excluded_smtc_instance, cx);
        self.sync_overlay_meta_for_active_cards(excluded_smtc_instance, cx);
    }

    /// 稼働中インスタンスの `(title, artist, can_next, can_previous)` を差分キャッシュ経由で
    /// `set-smtc-meta` へ同期する（変化なし時は IPC 送信ゼロ、`M5 == 0.0` 維持）。
    pub(in crate::shell) fn sync_smtc_meta_for_instance(
        &mut self,
        instance_id: u32,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.cards.get(&instance_id) else {
            return;
        };
        let video_id = entry.state.video_id.as_str();
        let media_title = entry.state.media_title.as_str();
        let channel_title = entry.channel.as_ref().and_then(|c| c.title.as_deref());
        let meta = self.queue_store.meta_ref(video_id);
        let title = if !media_title.trim().is_empty() {
            Some(media_title)
        } else {
            meta.filter(|m| !m.title.trim().is_empty() && !is_fallback_title(&m.title, video_id))
                .map(|m| m.title.as_str())
        };
        let artist = channel_title.filter(|s| !s.trim().is_empty()).or_else(|| {
            meta.and_then(|m| m.channel_title.as_deref())
                .filter(|s| !s.trim().is_empty())
        });
        let (can_next, can_previous) = self.queue_store.smtc_nav_availability(instance_id);
        let snapshot = SmtcMetaSnapshot::normalized(title, artist, can_next, can_previous);
        let Some(update) = self.smtc_sync.prepare_update(instance_id, snapshot) else {
            return;
        };
        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |_, _| {
            let _ = rt
                .spawn(async move {
                    if let Err(e) = players.set_smtc_meta(instance_id, update).await {
                        tracing::debug!(instance_id, error = %e, "set-smtc-meta の送信をスキップ");
                    }
                })
                .await;
        })
        .detach();
    }

    fn sync_smtc_meta_for_active_cards(
        &mut self,
        excluded_instance: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let ids: Vec<u32> = self
            .cards
            .keys()
            .copied()
            .filter(|id| Some(*id) != excluded_instance)
            .collect();
        for id in ids {
            self.sync_smtc_meta_for_instance(id, cx);
        }
    }

    /// Windows SMTC の次曲・前曲要求をキュー項目切替パイプライン（再生切替・arm・永続化）へ接続する。
    /// 単発再生時や端到達時は何もせず無視する。
    pub(in crate::shell) fn handle_player_media_action(
        &mut self,
        instance_id: u32,
        action: ytb_core::ports::MediaTransportAction,
        cx: &mut Context<Self>,
    ) {
        if self.player_switch_in_flight.contains(&instance_id) {
            return;
        }
        let Some(step) = self.queue_store.smtc_step_target(instance_id, action) else {
            return;
        };
        self.player_switch_in_flight.insert(instance_id);
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        let target_vid = step.target_video_id.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::player_switch(
                        instance_id,
                        &target_vid,
                        QUEUE_START_RESUME,
                        None,
                        &players,
                        &db,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.player_switch_in_flight.remove(&instance_id);
                match res {
                    Ok(Ok(())) => {
                        let fx = view.queue_store.apply_smtc_step_switched(
                            step.key,
                            instance_id,
                            step.target_uid,
                            &step.target_video_id,
                        );
                        view.apply_queue_effects(fx, cx);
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
                }
                cx.notify();
            });
        })
        .detach();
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
}

#[cfg(test)]
mod tests {
    use super::super::queue_panel_surface_of;
    use crate::logic::bookmark::BookmarkEditState;
    use crate::logic::deeplink::{plan_open_url_dispatch, OpenTarget, OpenUrlDispatch, SeqDeduper};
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

    /// GU-13: プレイリスト復元失敗の要約文面が空・単一・複数・上限超過を正しく扱うことを確認する。
    #[test]
    fn format_playlist_restore_failures_summarizes_errors() {
        assert_eq!(super::format_playlist_restore_failures(&[]), None);

        let single = vec![(10, "io error".to_string())];
        assert_eq!(
            super::format_playlist_restore_failures(&single),
            Some("#10: io error".to_string())
        );

        let many = vec![
            (1, "e1".to_string()),
            (2, "e2".to_string()),
            (3, "e3".to_string()),
            (4, "e4".to_string()),
            (5, "e5".to_string()),
        ];
        assert_eq!(
            super::format_playlist_restore_failures(&many),
            Some("#1: e1, #2: e2, #3: e3 (+2)".to_string())
        );
    }
}
