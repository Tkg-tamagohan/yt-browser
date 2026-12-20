//! キュー更新・追加ディスパッチ・ループ・A-B・キュー再生開始・プレイリスト保存操作。

use std::sync::Arc;

use gpui::Context;
use tokio::sync::oneshot;
use ytb_core::model::{normalize_video_id, VideoRef};
use ytb_core::workflow;

use crate::components::toast::ToastKind;
use crate::i18n::{t, t_fmt};
use crate::logic::ab::ab_advance;
use crate::logic::deeplink::OpenTarget;
use crate::logic::queue::{
    is_pending_queue_add_current, pop_valid_pending_queue_add, queue_clear_gen_for,
    PendingQueueAdd, QueueKey, MAX_QUEUE_ITEMS,
};

use super::super::{NavTab, ShellView};
use super::QUEUE_START_RESUME;

impl ShellView {
    /// `data_import` 連携用: プレイリストキューを破棄して DB から再復元する（一時キューは保持）。
    pub(in crate::shell) fn refresh_queues(&mut self, cx: &mut Context<Self>) {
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
                    let mut failed = Vec::new();
                    for s in states {
                        match workflow::playlist::playlist_items(s.playlist_id, &db).await {
                            Ok(entries) => restored.push((s, entries)),
                            Err(e) => {
                                let err_msg = e.to_string();
                                tracing::warn!(
                                    playlist_id = s.playlist_id,
                                    error = %err_msg,
                                    "プレイリストキューの復元項目取得に失敗"
                                );
                                failed.push((s.playlist_id, err_msg));
                            }
                        }
                    }
                    Ok::<_, workflow::WorkflowError>((restored, failed))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok((restored, failed))) => {
                        for (state, entries) in restored {
                            let fx = view
                                .queue_store
                                .apply_restored_playlist_queue(&state, &entries);
                            view.apply_queue_effects(fx, cx);
                        }
                        if let Some(msg) = super::format_playlist_restore_failures(&failed) {
                            view.push_toast(
                                t_fmt(view.lang, "queue.restoreFailed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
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
    pub(in crate::shell) fn dispatch_queue_or_playlist_add(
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

    pub(in crate::shell) fn trigger_queue_add_from_input(&mut self, cx: &mut Context<Self>) {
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

    pub(in crate::shell) fn cycle_player_loop(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let fx = self.queue_store.cycle_loop(instance_id);
        self.apply_queue_effects(fx, cx);
        cx.notify();
    }

    pub(in crate::shell) fn cycle_player_ab(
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

    pub(super) fn queue_play_start(&mut self, key: QueueKey, cx: &mut Context<Self>) {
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

    pub(in crate::shell) fn submit_save_queue_as_playlist(&mut self, cx: &mut Context<Self>) {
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
}
