//! 再生画面 `/`・プレイヤーカード管理・操作・再生窓整列・購読・概要欄・描画。

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{div, prelude::*, px, Context, IntoElement, SharedString};
use ytb_core::model::{normalize_video_id, PlayStatus, PlayerAction, PlayerState, PlayingChannel};
use ytb_core::workflow;

use crate::components::button::{button, ButtonVariant};
use crate::components::dropdown::dropdown_trigger_button;
use crate::components::related_panel::{
    render_related_panel, RelatedPanelCallbacks, RelatedPanelState,
};
use crate::components::scrollbar::ScrollTargetKey;
use crate::components::seek_bar::{SeekBar, SeekBarEvent};
use crate::components::select::{select_group, SelectOption};
use crate::components::toast::{ToastAction, ToastKind};
use crate::components::tooltip::text_tooltip;
use crate::components::video_context_menu::{ContextMenuSource, ContextMenuTrigger};
use crate::i18n::{t, t_fmt};
use crate::logic::ab::AbState;
use crate::logic::deeplink::parse_time_param_from_str;
use crate::logic::desc::{parse_description, DescSegment};
use crate::logic::format::{
    fmt_duration, link_copy_text, quality_label, sanitize_media_title, selected_audio_device_label,
    selected_sub_label, SPEED_PRESETS,
};
use crate::logic::pip_tile::{pip_tile_monitor, plan_tile_geometries};
use crate::logic::playback_error::PLAYBACK_ERROR_TOAST_DURATION;
use crate::logic::queue::LoopMode;
use crate::platform;

use super::overlays::PlayDropdownKind;
use super::{
    CachedDescLine, CachedDescSegment, NavTab, PlayerCardEntry, ShellView, NORMAL_TOAST_DURATION,
    SETTING_WINDOW_SCREEN,
};

impl ShellView {
    // =========================================================================
    // 再生画面 `/`（150ms デバウンス＋世代管理レジュームヒント・再生開始）
    // =========================================================================

    pub(super) fn schedule_resume_hint(&mut self, cx: &mut Context<Self>) {
        let query = self.play_input.read(cx).text().trim().to_string();
        self.resume_req = self.resume_req.saturating_add(1);
        let req = self.resume_req;
        if query.is_empty() {
            self.resume_hint = None;
            cx.notify();
            return;
        }
        // 入力の動画 ID が既存の resume_hint と一致しなくなったらデバウンス完了を待たず即クリアする
        if let Some(hint) = &self.resume_hint {
            if normalize_video_id(&query).as_deref() != Some(hint.video_id.as_str()) {
                self.resume_hint = None;
                cx.notify();
            }
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.resume_req == req {
                    view.fetch_resume_hint(req, query, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_resume_hint_now(&mut self, cx: &mut Context<Self>) {
        let query = self.play_input.read(cx).text().trim().to_string();
        self.resume_req = self.resume_req.saturating_add(1);
        let req = self.resume_req;
        if query.is_empty() {
            self.resume_hint = None;
            return;
        }
        self.fetch_resume_hint(req, query, cx);
    }

    fn fetch_resume_hint(&mut self, req: u64, query: String, cx: &mut Context<Self>) {
        let Some(video_id) = normalize_video_id(&query) else {
            self.resume_hint = None;
            cx.notify();
            return;
        };
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || db.history_get(&video_id))
                .await
                .ok()
                .and_then(|r| r.ok())
                .flatten();
            let _ = this.update(cx, |view, cx| {
                if view.resume_req != req {
                    return;
                }
                let current_query = view.play_input.read(cx).text().trim().to_string();
                if current_query != query {
                    return;
                }
                view.resume_hint = res.filter(|h| !h.completed && h.position_sec > 0);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn trigger_play_from_input(&mut self, resume: bool, cx: &mut Context<Self>) {
        let query = self.play_input.read(cx).text().trim().to_string();
        if query.is_empty() {
            return;
        }
        let query_video_id = normalize_video_id(&query);
        let resume_pos_if_applied = if resume && parse_time_param_from_str(&query).is_none() {
            self.resume_hint
                .as_ref()
                .filter(|h| query_video_id.as_deref() == Some(h.video_id.as_str()))
                .map(|h| h.position_sec as f64)
        } else {
            None
        };
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::play_video(&query, resume, None, None, &players, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(_)) => {
                    if let Some(pos) = resume_pos_if_applied {
                        let pos_str = fmt_duration(pos);
                        view.push_toast(
                            t_fmt(view.lang, "player.resumeApplied", &[("position", &pos_str)]),
                            ToastKind::Info,
                            cx,
                        );
                    }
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

    // =========================================================================
    // プレイヤーカード管理・操作・再生窓整列・購読・概要欄
    // =========================================================================

    /// `player://state` を反映し、`ShellView` の再描画通知（`cx.notify()`）が必要かを返す。
    ///
    /// - `GPUI-OPT-14`: 既存カードと `PlayerState` が完全同値なら更新・通知をスキップする
    ///   （チャットパネル整合 `reconcile_chat_panel_on_player_state` のみ維持）。
    /// - `GPUI-OPT-04 第 1 段`: 非表示タブ（`active_tab != NavTab::Play`）時は内部状態更新・
    ///   `reconcile_chat_panel_on_player_state`・`ab_store.drop_instance`・`SeekBar` 無通知同期を
    ///   維持しつつ `false` を返して `ShellView::cx.notify()` をスキップする。
    ///   `NavTab::Play` 時もカード表示項目（整数秒・一時停止・タイトル等）が不変なら `false` を返し
    ///   `SeekBar` 側のみ更新する。毎ティックの `sponsor_segments` クローンも行わない。
    pub(super) fn upsert_player_state(
        &mut self,
        state: PlayerState,
        cx: &mut Context<Self>,
    ) -> bool {
        let instance_id = state.instance_id;
        let video_id = state.video_id.clone();
        let theme = self.theme;
        let show_segments = self.sponsor_show_segments;
        let on_play_tab = self.active_tab == NavTab::Play;

        let mut need_channel_fetch = false;
        let mut need_desc_fetch = false;
        let mut prev_video_for_chat: Option<String> = None;

        let mut should_notify_shell = if let Some(entry) = self.cards.get_mut(&instance_id) {
            if player_state_unchanged(&entry.state, &state) {
                let had_panel = self.chat_panels.contains_key(&instance_id);
                self.reconcile_chat_panel_on_player_state(instance_id, None, &video_id, cx);
                let panel_changed = had_panel != self.chat_panels.contains_key(&instance_id);
                return on_play_tab && panel_changed;
            }
            let video_changed = entry.state.video_id != video_id;
            let display_changed = player_card_display_changed(&entry.state, &state);
            if video_changed {
                prev_video_for_chat = Some(entry.state.video_id.clone());
                self.ab_store.drop_instance(instance_id);
            }
            let segments_on_change = if video_changed {
                Some(
                    self.sponsor_segments
                        .get(&instance_id)
                        .filter(|(vid, _)| vid == &video_id)
                        .map(|(_, segs)| segs.clone())
                        .unwrap_or_default(),
                )
            } else {
                None
            };
            let pos = state.position;
            let dur = state.duration;
            entry.state = state;
            entry.seek_bar.update(cx, |sb, cx| {
                if on_play_tab {
                    sb.update_state(pos, dur, theme, show_segments, cx);
                    if let Some(segs) = segments_on_change {
                        sb.set_segments(segs, cx);
                    }
                } else {
                    sb.update_state_silent(pos, dur, theme, show_segments);
                    if let Some(segs) = segments_on_change {
                        sb.set_segments_silent(segs);
                    }
                }
            });
            if entry.channel_video_id != video_id {
                entry.channel_video_id = video_id.clone();
                entry.channel = None;
                entry.subscribing = false;
                need_channel_fetch = true;
            }
            if entry.desc_open && entry.desc_video_id != video_id {
                need_desc_fetch = true;
            }
            on_play_tab && display_changed
        } else {
            let cached_segments = self
                .sponsor_segments
                .get(&instance_id)
                .filter(|(vid, _)| vid == &video_id)
                .map(|(_, segs)| segs.clone());
            let pos = state.position;
            let dur = state.duration;
            let seek_bar = cx.new(|cx| SeekBar::new(cx, theme, self.lang, show_segments));
            seek_bar.update(cx, |sb, cx| {
                if on_play_tab {
                    sb.update_state(pos, dur, theme, show_segments, cx);
                    if let Some(segs) = cached_segments {
                        sb.set_segments(segs, cx);
                    }
                } else {
                    sb.update_state_silent(pos, dur, theme, show_segments);
                    if let Some(segs) = cached_segments {
                        sb.set_segments_silent(segs);
                    }
                }
            });
            cx.subscribe(
                &seek_bar,
                move |this, _, event: &SeekBarEvent, cx| match *event {
                    SeekBarEvent::Seek(seconds) => {
                        this.send_player_action(instance_id, PlayerAction::Seek { seconds }, cx);
                    }
                    SeekBarEvent::Focus => {
                        this.close_video_context_menu(cx);
                        this.close_play_dropdown(cx);
                    }
                },
            )
            .detach();

            self.cards.insert(
                instance_id,
                PlayerCardEntry {
                    state,
                    seek_bar,
                    channel: None,
                    channel_video_id: video_id.clone(),
                    channel_req: 0,
                    subscribing: false,
                    desc_open: false,
                    desc_loading: false,
                    desc_text: None,
                    desc_parsed: None,
                    desc_error: None,
                    desc_req: 0,
                    desc_video_id: String::new(),
                    related: RelatedPanelState::new_with_scrollbar(cx),
                },
            );
            need_channel_fetch = true;
            if !self.audio_devices_loaded && !self.audio_devices_loading {
                self.refresh_audio_devices(cx);
            }
            on_play_tab
        };

        let had_panel = self.chat_panels.contains_key(&instance_id);
        self.reconcile_chat_panel_on_player_state(
            instance_id,
            prev_video_for_chat.as_deref(),
            &video_id,
            cx,
        );
        if on_play_tab && had_panel != self.chat_panels.contains_key(&instance_id) {
            should_notify_shell = true;
        }
        if prev_video_for_chat.is_some() {
            self.close_play_dropdown_for_instance(instance_id, cx);
        }

        if need_channel_fetch {
            self.fetch_playing_channel(instance_id, video_id.clone(), cx);
        }
        if need_desc_fetch {
            self.fetch_description_for_card(instance_id, video_id, cx);
        }

        // フォールバック表示のキュー項目を、再生で届いた実タイトルで補完する（仕様決定 BD）
        if let Some(entry) = self.cards.get(&instance_id) {
            let vid = entry.state.video_id.clone();
            let title = entry.state.media_title.clone();
            let (q_fx, queue_panel_title_updated) =
                apply_player_media_title_to_queue(&mut self.queue_store, &vid, &title);
            if queue_panel_title_updated {
                should_notify_shell = true;
            }
            self.apply_queue_effects(q_fx, cx);
        }

        should_notify_shell
    }

    /// 再生開始エラー（`WorkflowError`）をトースト通知する。
    /// バックエンド未検出・起動失敗・IPC タイムアウト時は FR-95 診断トースト（12 秒・設定誘導）を出す。
    pub(super) fn push_play_error_toast(
        &mut self,
        err: &workflow::WorkflowError,
        fallback_key: &str,
        cx: &mut Context<Self>,
    ) {
        let msg = err.to_string();
        if let workflow::WorkflowError::Mpv(mpv_err) = err {
            if mpv_err.is_backend_startup_error() {
                self.push_toast_with_action(
                    t_fmt(self.lang, "player.backendFailed", &[("message", &msg)]),
                    ToastKind::Danger,
                    Some(SharedString::from(
                        t(self.lang, "player.failed.action.openDeps").to_string(),
                    )),
                    Some(ToastAction::OpenDeps),
                    PLAYBACK_ERROR_TOAST_DURATION,
                    cx,
                );
                return;
            }
        }
        self.push_toast(
            t_fmt(self.lang, fallback_key, &[("message", &msg)]),
            ToastKind::Danger,
            cx,
        );
    }

    pub(super) fn refresh_audio_devices(&mut self, cx: &mut Context<Self>) {
        self.audio_devices_req = self.audio_devices_req.wrapping_add(1);
        let req = self.audio_devices_req;
        self.audio_devices_loading = true;
        let backend = ytb_core::mpv::player_backend(
            self.db
                .setting_get(ytb_core::mpv::SETTING_PLAYER_BACKEND)
                .ok()
                .flatten(),
        );
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { ytb_core::mpv::list_audio_devices_for(backend).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.audio_devices_req != req {
                    return;
                }
                view.audio_devices_loading = false;
                match res {
                    Ok(Ok(devs)) => {
                        view.audio_devices = devs;
                        view.audio_devices_loaded = true;
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        tracing::warn!(%backend, error = %msg, "音声出力デバイス一覧の取得に失敗");
                        if e.is_backend_startup_error() {
                            view.push_toast_with_action(
                                t_fmt(view.lang, "player.audioDevice.failed", &[("message", &msg)]),
                                ToastKind::Warn,
                                Some(SharedString::from(
                                    t(view.lang, "player.failed.action.openDeps").to_string(),
                                )),
                                Some(ToastAction::OpenDeps),
                                PLAYBACK_ERROR_TOAST_DURATION,
                                cx,
                            );
                        } else {
                            view.push_toast(
                                t_fmt(view.lang, "player.audioDevice.failed", &[("message", &msg)]),
                                ToastKind::Warn,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        tracing::warn!(error = %msg, "mpv 音声出力デバイス取得タスクに失敗");
                        view.push_toast(
                            t_fmt(view.lang, "player.audioDevice.failed", &[("message", &msg)]),
                            ToastKind::Warn,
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

    pub(super) fn send_player_action(
        &mut self,
        instance_id: u32,
        action: PlayerAction,
        cx: &mut Context<Self>,
    ) {
        let is_quality_override = matches!(action, PlayerAction::Quality { .. });
        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { players.control(instance_id, &action).await })
                .await;
            match res {
                Ok(Ok(())) if is_quality_override => {
                    let _ = this.update(cx, |view, _| {
                        view.format_overrides.insert(instance_id);
                    });
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    let _ = this.update(cx, |view, cx| {
                        view.push_toast(
                            t_fmt(view.lang, "player.error", &[("message", &msg)]),
                            ToastKind::Danger,
                            cx,
                        );
                    });
                }
                _ => {}
            }
        })
        .detach();
    }

    fn close_player(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let _ = rt
                .spawn(async move { players.close(instance_id).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.cards.remove(&instance_id);
                view.cancel_autoscroll(cx);
                view.format_overrides.remove(&instance_id);
                view.sponsor_segments.remove(&instance_id);
                view.close_context_menu_if_source_card(instance_id, cx);
                view.close_play_dropdown_on_card_removed(instance_id, cx);
                view.prune_shortcut_selection();
                view.refresh_resume_hint_now(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn take_screenshot(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let db = self.db.clone();
        let dir = self.paths.data_dir.join("screenshots");
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::player::player_screenshot(instance_id, &dir, &players, &db).await
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(path)) => {
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("screenshot.png")
                        .to_string();
                    let label = SharedString::from(
                        t(view.lang, "player.screenshot.openFolder").to_string(),
                    );
                    view.push_toast_with_action(
                        t_fmt(view.lang, "player.screenshot.saved", &[("name", &name)]),
                        ToastKind::Success,
                        Some(label),
                        Some(ToastAction::OpenFolder(path)),
                        NORMAL_TOAST_DURATION,
                        cx,
                    );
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

    fn tile_pip_windows(&mut self, cx: &mut Context<Self>) {
        if self.pip_tile_busy {
            return;
        }
        let tile_ids: Vec<u32> = self.cards.values().map(|c| c.state.instance_id).collect();
        if tile_ids.is_empty() {
            return;
        }
        self.pip_tile_busy = true;
        let monitor_provider = Arc::clone(&self.monitor_provider);
        let db = self.db.clone();
        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let total = tile_ids.len();
            let outcome = rt
                .spawn(async move {
                    let monitors = monitor_provider.list_monitors();
                    let saved = db.setting_get(SETTING_WINDOW_SCREEN).ok().flatten();
                    let fallback = pip_tile_monitor(&monitors, saved.as_deref());
                    let mut entries = Vec::with_capacity(tile_ids.len());
                    for id in tile_ids {
                        let current_monitor = match players.tile_window_id(id).await {
                            Some(wid) => monitor_provider.monitor_for_window_id(wid),
                            None => None,
                        };
                        entries.push((id, current_monitor));
                    }
                    let plan = plan_tile_geometries(&entries, fallback);
                    if plan.is_empty() {
                        return Err::<(usize, Option<String>), &'static str>("no_monitor");
                    }
                    let mut ok_count = 0usize;
                    let mut first_err: Option<String> = None;
                    for (id, geometry) in plan {
                        match players.control(id, &PlayerAction::Tile { geometry }).await {
                            Ok(()) => ok_count += 1,
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(e.to_string());
                                }
                            }
                        }
                    }
                    Ok((ok_count, first_err))
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                view.pip_tile_busy = false;
                match outcome {
                    Ok(Err("no_monitor")) => {
                        view.push_toast(
                            t(view.lang, "player.pipTile.noMonitor").to_string(),
                            ToastKind::Warn,
                            cx,
                        );
                    }
                    Ok(Ok((ok, None))) => {
                        let count_s = ok.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "player.pipTile.done", &[("count", &count_s)]),
                            ToastKind::Success,
                            cx,
                        );
                    }
                    Ok(Ok((ok, Some(err)))) if ok > 0 => {
                        let ok_s = ok.to_string();
                        let total_s = total.to_string();
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "player.pipTile.partial",
                                &[("ok", &ok_s), ("total", &total_s), ("message", &err)],
                            ),
                            ToastKind::Warn,
                            cx,
                        );
                    }
                    Ok(Ok((_, Some(err)))) => {
                        view.push_toast(
                            t_fmt(view.lang, "player.pipTile.failed", &[("message", &err)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Ok(Err(other)) => {
                        view.push_toast(
                            t_fmt(view.lang, "player.pipTile.failed", &[("message", other)]),
                            ToastKind::Danger,
                            cx,
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        view.push_toast(
                            t_fmt(view.lang, "player.pipTile.failed", &[("message", &msg)]),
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

    pub(super) fn fetch_playing_channel(
        &mut self,
        instance_id: u32,
        video_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.cards.get_mut(&instance_id) else {
            return;
        };
        entry.channel_req = entry.channel_req.saturating_add(1);
        let req = entry.channel_req;
        let db = self.db.clone();
        let ytapi = Arc::clone(&self.ytapi);
        let innertube = Arc::clone(&self.innertube);
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();
        let vid_clone = video_id.clone();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::channel::playing_channel(
                        &vid_clone, &db, &ytapi, &innertube, &resolver,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Some(entry) = view.cards.get_mut(&instance_id) {
                    if entry.channel_req == req && entry.state.video_id == video_id {
                        if let Ok(Ok(ch)) = res {
                            entry.channel = Some(ch);
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn subscribe_card_channel(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let Some(entry) = self.cards.get_mut(&instance_id) else {
            return;
        };
        if entry.subscribing {
            return;
        }
        let Some(input) = entry.channel.as_ref().and_then(|c| c.input.clone()) else {
            return;
        };
        let target_video_id = entry.channel_video_id.clone();
        let raw_input = input.clone();
        entry.subscribing = true;
        let db = self.db.clone();
        let poller = Arc::clone(&self.feed_poller);
        let ytapi = Arc::clone(&self.ytapi);
        let resolver = self.ytdlp_resolver.clone();
        let rt = self.rt_handle.clone();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let sub = workflow::channel::subscribe_channel(
                        &input, None, &db, &poller, &ytapi, &resolver,
                    )
                    .await?;
                    Ok::<_, workflow::WorkflowError>(sub.channel)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Some(entry) = view.cards.get_mut(&instance_id) {
                    if entry.channel_video_id == target_video_id {
                        entry.subscribing = false;
                        if let Ok(Ok(ch)) = &res {
                            entry.channel = Some(PlayingChannel {
                                input: Some(ch.channel_id.clone()),
                                title: Some(ch.title.clone()),
                                subscribed: true,
                            });
                        }
                    }
                }
                if let Ok(Ok(ch)) = &res {
                    view.sync_subscribed_channel(ch, &raw_input, cx);
                }
                match res {
                    Ok(Ok(ch)) => {
                        view.push_toast(
                            t_fmt(
                                view.lang,
                                "player.channel.subscribeDone",
                                &[("title", &ch.title)],
                            ),
                            ToastKind::Success,
                            cx,
                        );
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
        cx.notify();
    }

    fn toggle_description(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let Some(entry) = self.cards.get_mut(&instance_id) else {
            return;
        };
        entry.desc_open = !entry.desc_open;
        if entry.desc_open {
            let video_id = entry.state.video_id.clone();
            self.fetch_description_for_card(instance_id, video_id, cx);
        } else {
            // キャッシュしない（FR-33: 開くたびに再取得）
            entry.desc_req = entry.desc_req.saturating_add(1);
            entry.desc_loading = false;
            entry.desc_text = None;
            entry.desc_parsed = None;
            entry.desc_error = None;
            entry.desc_video_id.clear();
            cx.notify();
        }
    }

    fn fetch_description_for_card(
        &mut self,
        instance_id: u32,
        video_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.cards.get_mut(&instance_id) else {
            return;
        };
        entry.desc_req = entry.desc_req.saturating_add(1);
        let req = entry.desc_req;
        entry.desc_loading = true;
        entry.desc_text = None;
        entry.desc_parsed = None;
        entry.desc_error = None;
        entry.desc_video_id = video_id.clone();

        let ytapi = Arc::clone(&self.ytapi);
        let innertube = Arc::clone(&self.innertube);
        let rt = self.rt_handle.clone();
        let vid_clone = video_id.clone();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    workflow::discovery::get_description(&vid_clone, &ytapi, &innertube).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Some(entry) = view.cards.get_mut(&instance_id) {
                    if !entry.desc_open || entry.desc_req != req || entry.state.video_id != video_id
                    {
                        return;
                    }
                    entry.desc_loading = false;
                    match res {
                        Ok(Ok(text)) => {
                            entry.desc_parsed = Some(parse_description_lines(&text));
                            entry.desc_text = Some(text);
                        }
                        Ok(Err(e)) => entry.desc_error = Some(e.to_string()),
                        Err(e) => entry.desc_error = Some(e.to_string()),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_play_tab(
        &self,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();

        let mut action_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(button(
                "play-btn-start",
                t(lang, "play.btn.play"),
                ButtonVariant::Primary,
                false,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.trigger_play_from_input(false, cx);
                }),
            ));

        if let Some(hint) = &self.resume_hint {
            let pos = fmt_duration(hint.position_sec as f64);
            action_row = action_row.child(button(
                "play-btn-resume",
                t_fmt(lang, "play.btn.resume", &[("position", &pos)]),
                ButtonVariant::Default,
                false,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.trigger_play_from_input(true, cx);
                }),
            ));
        }

        action_row = action_row.child(button(
            "play-btn-queue-add",
            t(lang, "queue.add"),
            ButtonVariant::Default,
            false,
            theme,
            cx.listener(|this, _, _, cx| {
                this.trigger_queue_add_from_input(cx);
            }),
        ));

        // ステータス行（DB + yt-dlp + 更新ボタン）
        let db_text = match (self.db_schema_version, &self.db_error) {
            (Some(v), _) => {
                let vs = v.to_string();
                t_fmt(lang, "play.dbStatus", &[("version", &vs)])
            }
            (None, Some(err)) => t_fmt(lang, "play.dbError", &[("message", err)]),
            (None, None) => "...".to_string(),
        };

        let ytdlp_text = if self.ytdlp_checking {
            t(lang, "play.ytdlp.checking").to_string()
        } else if let Some(st) = &self.ytdlp_status {
            match (&st.path, &st.version) {
                (Some(p), Some(v)) => {
                    t_fmt(lang, "play.ytdlp.found", &[("version", v), ("path", p)])
                }
                (Some(p), None) => {
                    t_fmt(lang, "play.ytdlp.found", &[("version", "?"), ("path", p)])
                }
                (None, _) => t(lang, "play.ytdlp.missing").to_string(),
            }
        } else {
            t(lang, "play.ytdlp.missing").to_string()
        };

        let ytdlp_ready = self
            .ytdlp_status
            .as_ref()
            .is_some_and(|st| is_ytdlp_ready(st.path.as_deref(), st.version.as_deref()));
        let ytdlp_version = self
            .ytdlp_status
            .as_ref()
            .and_then(|st| st.version.as_deref())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("?");
        let expand_diag = should_expand_play_diag(
            self.db_schema_version,
            self.db_error.as_deref(),
            self.ytdlp_checking,
            self.ytdlp_updating,
            ytdlp_ready,
        );
        let narrow_play = player_is_narrow_layout(viewport_width, self.queue_store.panel_open);
        let diag_status_el = if expand_diag {
            let db_color = if self.db_error.is_some() {
                theme.danger
            } else {
                theme.fg_muted
            };
            let ytdlp_color = if !self.ytdlp_checking && !self.ytdlp_updating && !ytdlp_ready {
                theme.warn
            } else {
                theme.fg_muted
            };
            div()
                .when(narrow_play, |el| el.w_full().min_w_0())
                .when(!narrow_play, |el| el.flex_1().min_w(px(140.0)))
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x_3()
                .gap_y_1()
                .text_xs()
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .truncate()
                        .text_color(db_color)
                        .child(db_text),
                )
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .truncate()
                        .text_color(ytdlp_color)
                        .child(ytdlp_text),
                )
                .into_any_element()
        } else {
            let ready_label = t_fmt(lang, "play.diag.ready", &[("version", ytdlp_version)]);
            let detail_tooltip = format!(
                "{db_text}\n{ytdlp_text}\n{}",
                t(lang, "play.diag.tooltipHint")
            );
            div()
                .id("play-diag-status")
                .min_w_0()
                .max_w_full()
                .flex()
                .items_center()
                .gap_1p5()
                .text_xs()
                .text_color(theme.fg_muted)
                .tooltip(text_tooltip(detail_tooltip, theme))
                .child(
                    div()
                        .w(px(7.0))
                        .h(px(7.0))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(theme.success),
                )
                .child(div().min_w_0().truncate().child(ready_label))
                .into_any_element()
        };

        let play_form = div()
            .min_w_0()
            .p(px(metrics.row_pad_y + 4.0))
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(theme.fg)
                    .child(t(lang, "play.title").to_string()),
            )
            .child(self.play_input.clone())
            .when_some(self.resume_hint.as_ref(), |el, hint| {
                let pos = fmt_duration(hint.position_sec as f64);
                let title = if hint.title.trim().is_empty() {
                    hint.video_id.as_str()
                } else {
                    hint.title.as_str()
                };
                el.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.accent)
                        .child(t_fmt(
                            lang,
                            "play.resumeHint",
                            &[("position", &pos), ("title", title)],
                        )),
                )
            })
            .child(action_row)
            .child(
                div()
                    .min_w_0()
                    .pt_1()
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(diag_status_el)
                    .child(
                        button(
                            "play-ytdlp-update",
                            if self.ytdlp_updating {
                                t(lang, "play.ytdlp.updating")
                            } else {
                                t(lang, "play.ytdlp.update")
                            },
                            ButtonVariant::Ghost,
                            self.ytdlp_updating,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.run_ytdlp_update(cx);
                            }),
                        )
                        .flex_shrink_0(),
                    ),
            );

        // プレイヤーカードセクション
        let window_count = self.cards.len();
        let window_count_s = window_count.to_string();

        let mut cards_section = div().flex().flex_col().gap_3().child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.fg)
                        .child(t(lang, "player.section.title").to_string()),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                            lang,
                            "player.pipTile.count",
                            &[("count", &window_count_s)],
                        )))
                        .child(button(
                            "player-pip-tile",
                            t(lang, "player.pipTile"),
                            ButtonVariant::Default,
                            self.pip_tile_busy || window_count == 0,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.tile_pip_windows(cx);
                            }),
                        )),
                ),
        );

        if self.cards.is_empty() {
            cards_section = cards_section.child(
                div()
                    .p(px(metrics.row_pad_y + 4.0))
                    .rounded_md()
                    .bg(theme.bg_panel)
                    .border_1()
                    .border_color(theme.border)
                    .text_sm()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.empty").to_string()),
            );
        } else {
            for (&instance_id, entry) in &self.cards {
                cards_section = cards_section.child(self.render_player_card(
                    instance_id,
                    entry,
                    viewport_width,
                    cx,
                ));
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(px(metrics.row_gap + 4.0))
            .child(play_form)
            .child(cards_section)
    }

    fn render_player_card(
        &self,
        instance_id: u32,
        entry: &PlayerCardEntry,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let metrics = self.density.metrics();
        let st = &entry.state;

        let display_title = {
            let clean = sanitize_media_title(&st.media_title);
            if clean.is_empty() {
                st.video_id.clone()
            } else {
                clean.to_string()
            }
        };
        let status_label = match st.state {
            PlayStatus::Idle => "IDLE",
            PlayStatus::Playing => "PLAYING",
            PlayStatus::Paused => "PAUSED",
            PlayStatus::Buffering => "BUFFERING",
            PlayStatus::Ended => "ENDED",
        };

        // チャンネル名＋購読ボタン
        let channel_title = entry
            .channel
            .as_ref()
            .and_then(|c| c.title.clone())
            .unwrap_or_default();
        let can_subscribe = entry
            .channel
            .as_ref()
            .is_some_and(|c| c.input.is_some() && !c.subscribed);
        let is_subscribed = entry.channel.as_ref().is_some_and(|c| c.subscribed);

        let pause_next = !st.pause;
        let vol_down = (st.volume - 10.0).clamp(0.0, 130.0);
        let vol_up = (st.volume + 10.0).clamp(0.0, 130.0);
        let vol_pct = st.volume.round() as i64;
        let video_id_copy = st.video_id.clone();
        let media_title_copy = st.media_title.clone();

        // 速度切替（セグメント選択）
        let speed_options: Vec<SelectOption> = SPEED_PRESETS
            .iter()
            .map(|&spd| SelectOption::new(format!("{spd}"), format!("{spd}x")))
            .collect();
        let selected_speed = selected_speed_preset(st.speed);
        let e_speed = cx.entity().clone();
        let speed_row = select_group(
            format!("p-{instance_id}-spd"),
            format!("{}:", t(lang, "player.speed")),
            &speed_options,
            &selected_speed,
            theme,
            move |val, _, _, cx| {
                if let Ok(value) = val.parse::<f64>() {
                    e_speed.update(cx, |this, cx| {
                        this.send_player_action(instance_id, PlayerAction::Speed { value }, cx);
                    });
                }
            },
        );

        // 画質・字幕・音声出力先 プルダウン群
        let open_dd = self
            .play_dropdown
            .filter(|d| d.instance_id == instance_id)
            .map(|d| d.kind);

        let (std_dd_max_w, audio_dd_max_w) =
            player_dropdown_max_widths(viewport_width, self.queue_store.panel_open);

        let e_q_dd = cx.entity().clone();
        let quality_group = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .min_w_0()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(format!("{}:", t(lang, "player.quality"))),
            )
            .child(dropdown_trigger_button(
                SharedString::from(format!("p-{instance_id}-q-dd")),
                quality_label(lang, &st.format),
                open_dd == Some(PlayDropdownKind::Quality),
                Some(std_dd_max_w),
                theme,
                move |x, y, win, cx| {
                    e_q_dd.update(cx, |this, cx| {
                        this.toggle_play_dropdown(
                            instance_id,
                            PlayDropdownKind::Quality,
                            x,
                            y,
                            win,
                            cx,
                        );
                    });
                },
            ));

        let e_sub_dd = cx.entity().clone();
        let sub_group = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .min_w_0()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(format!("{}:", t(lang, "player.subtitle"))),
            )
            .child(dropdown_trigger_button(
                SharedString::from(format!("p-{instance_id}-sub-dd")),
                selected_sub_label(lang, &st.sid, &st.sub_tracks),
                open_dd == Some(PlayDropdownKind::Subtitle),
                Some(std_dd_max_w),
                theme,
                move |x, y, win, cx| {
                    e_sub_dd.update(cx, |this, cx| {
                        this.toggle_play_dropdown(
                            instance_id,
                            PlayDropdownKind::Subtitle,
                            x,
                            y,
                            win,
                            cx,
                        );
                    });
                },
            ));

        let current_audio = if st.audio_device.is_empty() {
            "auto"
        } else {
            st.audio_device.as_str()
        };
        let e_audio_dd = cx.entity().clone();
        let audio_group = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .min_w_0()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(format!("{}:", t(lang, "player.audioDevice"))),
            )
            .child(dropdown_trigger_button(
                SharedString::from(format!("p-{instance_id}-adev-dd")),
                selected_audio_device_label(lang, current_audio, &self.audio_devices),
                open_dd == Some(PlayDropdownKind::AudioDevice),
                Some(audio_dd_max_w),
                theme,
                move |x, y, win, cx| {
                    e_audio_dd.update(cx, |this, cx| {
                        this.toggle_play_dropdown(
                            instance_id,
                            PlayDropdownKind::AudioDevice,
                            x,
                            y,
                            win,
                            cx,
                        );
                    });
                },
            ))
            .child(
                button(
                    SharedString::from(format!("p-{instance_id}-adev-refresh")),
                    if self.audio_devices_loading {
                        t(lang, "player.audioDevice.loading")
                    } else {
                        t(lang, "player.audioDevice.refresh")
                    },
                    ButtonVariant::Ghost,
                    self.audio_devices_loading,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.refresh_audio_devices(cx);
                    }),
                )
                .tooltip(text_tooltip(
                    t(lang, "player.audioDevice.refresh.tooltip"),
                    theme,
                )),
            );

        let selectors_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_3()
            .min_w_0()
            .child(quality_group)
            .child(sub_group)
            .child(audio_group);

        // プレイヤーカード拡張ボタン群（キュー・ループ・A-B・ブックマーク・関連動画・ライブチャット）
        let loop_mode = self.queue_store.loop_mode(instance_id);
        let ab_state = self.ab_store.state_for(instance_id, &st.video_id);
        let ab_busy = self.ab_in_flight.contains(&instance_id);
        let carrying_queue = self.queue_store.queue_key_of_instance(instance_id);
        let vid_for_ab = st.video_id.clone();
        let vid_for_bm = st.video_id.clone();
        let vid_for_chat = st.video_id.clone();
        let vid_for_popout = st.video_id.clone();
        let pos_for_bm = st.position;
        let chat_open = self.is_chat_panel_open(instance_id, &st.video_id);
        let chat_popup_open = self.has_open_chat_popup(&st.video_id);

        let extra_actions_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(
                button(
                    SharedString::from(format!("p-{instance_id}-queue")),
                    t(lang, "queue.show"),
                    if carrying_queue.is_some() {
                        ButtonVariant::Selected
                    } else {
                        ButtonVariant::Default
                    },
                    false,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        let target_key = this
                            .queue_store
                            .queue_key_of_instance(instance_id)
                            .unwrap_or(None);
                        this.open_queue_panel_for_key(target_key, cx);
                        cx.notify();
                    }),
                )
                .tooltip(text_tooltip(t(lang, "player.queue.tooltip"), theme)),
            )
            .child(
                button(
                    SharedString::from(format!("p-{instance_id}-ab")),
                    t(lang, ab_state.label_key()),
                    if ab_state != AbState::Off {
                        ButtonVariant::Selected
                    } else {
                        ButtonVariant::Default
                    },
                    ab_busy,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.cycle_player_ab(instance_id, vid_for_ab.clone(), cx);
                    }),
                )
                .tooltip(text_tooltip(t(lang, "player.ab.tooltip"), theme)),
            )
            .child(button(
                SharedString::from(format!("p-{instance_id}-bookmark")),
                t(lang, "bookmark.add"),
                ButtonVariant::Default,
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.add_bookmark(vid_for_bm.clone(), pos_for_bm, cx);
                }),
            ))
            .child(
                button(
                    SharedString::from(format!("p-{instance_id}-related")),
                    if entry.related.open {
                        t(lang, "related.hide")
                    } else {
                        t(lang, "related.show")
                    },
                    if entry.related.open {
                        ButtonVariant::Selected
                    } else {
                        ButtonVariant::Default
                    },
                    false,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_related_panel(instance_id, cx);
                    }),
                )
                .tooltip(text_tooltip(t(lang, "player.related.tooltip"), theme)),
            )
            .child(
                button(
                    SharedString::from(format!("p-{instance_id}-chat")),
                    if chat_open {
                        t(lang, "chat.hide")
                    } else {
                        t(lang, "chat.show")
                    },
                    if chat_open {
                        ButtonVariant::Selected
                    } else {
                        ButtonVariant::Default
                    },
                    false,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_chat_panel(instance_id, vid_for_chat.clone(), cx);
                    }),
                )
                .tooltip(text_tooltip(t(lang, "player.chat.tooltip"), theme)),
            );

        let narrow_card = player_is_narrow_layout(viewport_width, self.queue_store.panel_open);
        let card_title_col = div()
            .when(narrow_card, |el| el.w_full())
            .when(!narrow_card, |el| el.flex_1())
            .flex()
            .flex_col()
            .min_w_0()
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(theme.fg)
                    .child(format!("#{instance_id} {display_title}")),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(status_label)
                    .when(st.fps.is_finite() && st.fps > 0.0, |el| {
                        el.child(format!("{:.0} fps", st.fps))
                    })
                    .when(!channel_title.is_empty(), |el| {
                        el.child(div().min_w_0().truncate().child(channel_title))
                    }),
            );
        let card_header_actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .min_w_0()
            .child(
                button(
                    SharedString::from(format!("p-{instance_id}-loop")),
                    t(lang, loop_mode.label_key()),
                    if loop_mode != LoopMode::None {
                        ButtonVariant::Selected
                    } else {
                        ButtonVariant::Default
                    },
                    false,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.cycle_player_loop(instance_id, cx);
                    }),
                )
                .tooltip(text_tooltip(t(lang, "player.loop.tooltip"), theme)),
            )
            .when(can_subscribe || is_subscribed || entry.subscribing, |el| {
                let label = if entry.subscribing {
                    t(lang, "player.channel.subscribing")
                } else if is_subscribed {
                    t(lang, "player.channel.subscribed")
                } else {
                    t(lang, "player.channel.subscribe")
                };
                el.child(button(
                    SharedString::from(format!("p-{instance_id}-subch")),
                    label,
                    ButtonVariant::Default,
                    is_subscribed || entry.subscribing,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.subscribe_card_channel(instance_id, cx);
                    }),
                ))
            })
            .child(button(
                SharedString::from(format!("p-{instance_id}-close")),
                t(lang, "player.close"),
                ButtonVariant::Danger,
                false,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.close_player(instance_id, cx);
                }),
            ));
        let card_header = if narrow_card {
            div()
                .flex()
                .flex_col()
                .items_stretch()
                .gap_2()
                .min_w_0()
                .child(card_title_col)
                .child(card_header_actions)
        } else {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .min_w_0()
                .child(card_title_col)
                .child(card_header_actions)
        };

        let mut card = div()
            .id(("ytb-player-card", instance_id as usize))
            .min_w_0()
            .p(px(metrics.row_pad_y + 4.0))
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            // タイトル + 状態バッジ + チャンネル購読
            .child(card_header)
            // 自前シークバー
            .child(entry.seek_bar.clone())
            // トランスポート・音量・コマ送り
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(button(
                        SharedString::from(format!("p-{instance_id}-pause")),
                        if st.pause {
                            t(lang, "player.resume")
                        } else {
                            t(lang, "player.pause")
                        },
                        ButtonVariant::Primary,
                        false,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.send_player_action(
                                instance_id,
                                PlayerAction::Pause { value: pause_next },
                                cx,
                            );
                        }),
                    ))
                    .when(should_show_jump_to_live_button(st), |el| {
                        el.child(button(
                            SharedString::from(format!("p-{instance_id}-live")),
                            t(lang, "player.jumpToLive"),
                            ButtonVariant::Default,
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.send_player_action(instance_id, PlayerAction::JumpToLive, cx);
                            }),
                        ))
                    })
                    .child(
                        button(
                            SharedString::from(format!("p-{instance_id}-chat-popout")),
                            t(lang, "player.chatPopout"),
                            if chat_popup_open {
                                ButtonVariant::Selected
                            } else {
                                ButtonVariant::Default
                            },
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.open_chat_popup(instance_id, vid_for_popout.clone(), cx);
                            }),
                        )
                        .tooltip(text_tooltip(t(lang, "player.chatPopout.tooltip"), theme)),
                    )
                    .child(
                        button(
                            SharedString::from(format!("p-{instance_id}-fb")),
                            t(lang, "player.frameBack"),
                            ButtonVariant::Default,
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.send_player_action(
                                    instance_id,
                                    PlayerAction::FrameBackStep,
                                    cx,
                                );
                            }),
                        )
                        .tooltip(text_tooltip(t(lang, "player.frameBack.tooltip"), theme)),
                    )
                    .child(
                        button(
                            SharedString::from(format!("p-{instance_id}-ff")),
                            t(lang, "player.frameForward"),
                            ButtonVariant::Default,
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.send_player_action(instance_id, PlayerAction::FrameStep, cx);
                            }),
                        )
                        .tooltip(text_tooltip(t(lang, "player.frameForward.tooltip"), theme)),
                    )
                    .child(
                        button(
                            SharedString::from(format!("p-{instance_id}-vdown")),
                            format!("{} -10", t(lang, "player.volume")),
                            ButtonVariant::Ghost,
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.send_player_action(
                                    instance_id,
                                    PlayerAction::Volume { value: vol_down },
                                    cx,
                                );
                            }),
                        )
                        .tooltip(text_tooltip(t(lang, "player.volumeDown.tooltip"), theme)),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .text_xs()
                            .text_color(theme.fg)
                            .child(format!("{vol_pct}%")),
                    )
                    .child(
                        button(
                            SharedString::from(format!("p-{instance_id}-vup")),
                            "+10",
                            ButtonVariant::Ghost,
                            false,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.send_player_action(
                                    instance_id,
                                    PlayerAction::Volume { value: vol_up },
                                    cx,
                                );
                            }),
                        )
                        .tooltip(text_tooltip(t(lang, "player.volumeUp.tooltip"), theme)),
                    ),
            )
            // 再生設定とセレクタ
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border_row)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(speed_row)
                    .child(selectors_row),
            )
            // ウィンドウと補助操作（前面化・スクショ・リンクコピー・概要欄・拡張アクション）
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border_row)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(button(
                                SharedString::from(format!("p-{instance_id}-focus")),
                                t(lang, "player.focus"),
                                ButtonVariant::Default,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.send_player_action(
                                        instance_id,
                                        PlayerAction::FocusWindow,
                                        cx,
                                    );
                                }),
                            ))
                            .child(button(
                                SharedString::from(format!("p-{instance_id}-shot")),
                                t(lang, "player.screenshot"),
                                ButtonVariant::Default,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.take_screenshot(instance_id, cx);
                                }),
                            ))
                            .child(button(
                                SharedString::from(format!("p-{instance_id}-copy")),
                                t(lang, "player.copyLink"),
                                ButtonVariant::Default,
                                false,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    let text = link_copy_text(&video_id_copy, &media_title_copy);
                                    platform::write_clipboard_text(cx, text);
                                    this.push_toast(
                                        t(this.lang, "player.copyLink.done").to_string(),
                                        ToastKind::Success,
                                        cx,
                                    );
                                }),
                            ))
                            .child(
                                button(
                                    SharedString::from(format!("p-{instance_id}-desc")),
                                    if entry.desc_open {
                                        t(lang, "player.desc.close")
                                    } else {
                                        t(lang, "player.desc.open")
                                    },
                                    if entry.desc_open {
                                        ButtonVariant::Selected
                                    } else {
                                        ButtonVariant::Default
                                    },
                                    false,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        this.toggle_description(instance_id, cx);
                                    }),
                                )
                                .tooltip(text_tooltip(t(lang, "player.desc.tooltip"), theme)),
                            ),
                    )
                    .child(extra_actions_row),
            );

        if entry.desc_open {
            card = card.child(self.render_desc_panel(instance_id, entry, cx));
        }

        if entry.related.open {
            let active_trigger = match self.context_menu.target().map(|t| &t.trigger) {
                Some(ContextMenuTrigger::ActionButton(k)) => Some(k.as_str()),
                _ => None,
            };
            let selected_row = self.selected_related_row_for_instance(instance_id);
            let source = ContextMenuSource::RelatedPanel { instance_id };

            let e_play = cx.entity().clone();
            let e_block = cx.entity().clone();
            let e_fav = cx.entity().clone();
            let e_pl_menu = cx.entity().clone();
            let e_ctx = cx.entity().clone();
            let e_wl = cx.entity().clone();
            let e_qadd = cx.entity().clone();
            let e_qnext = cx.entity().clone();
            let e_lw = cx.entity().clone();

            let related_actions_placement = if narrow_card {
                crate::components::video_row::ActionsPlacement::FullWidthBelow
            } else {
                crate::components::video_row::ActionsPlacement::Below
            };
            card = card.child(render_related_panel(
                instance_id,
                &entry.related,
                &self.image_cache,
                &self.thumbs,
                &self.live_wait_ids,
                active_trigger,
                selected_row,
                related_actions_placement,
                metrics,
                theme,
                lang,
                RelatedPanelCallbacks {
                    on_play: Rc::new(move |vid, _, cx| {
                        e_play.update(cx, |this, cx| this.play_related_video(vid, cx));
                    }),
                    on_block: Rc::new(move |ch_id, ch_title, _, cx| {
                        e_block.update(cx, |this, cx| {
                            this.block_related_channel(instance_id, ch_id, ch_title, cx);
                        });
                    }),
                    on_toggle_fav: Rc::new(move |video, faved, _, cx| {
                        e_fav.update(cx, |this, cx| {
                            this.toggle_favorite_for_source(source, video, faved, cx);
                        });
                    }),
                    on_toggle_playlist_menu: Rc::new(move |trigger_key, video, x, y, win, cx| {
                        e_pl_menu.update(cx, |this, cx| {
                            this.toggle_video_context_menu_from_button(
                                trigger_key,
                                video,
                                (x, y),
                                source,
                                win,
                                cx,
                            );
                        });
                    }),
                    on_open_context_menu: Rc::new(move |video, x, y, win, cx| {
                        e_ctx.update(cx, |this, cx| {
                            this.open_video_context_menu(video, x, y, source, win, cx);
                        });
                    }),
                    on_toggle_watch_later: Rc::new(move |video, wl, _, cx| {
                        e_wl.update(cx, |this, cx| {
                            this.toggle_watch_later_for_source(source, video, wl, cx);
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
                    autoscroll: Some(self.autoscroll_bind(
                        ScrollTargetKey::RelatedPanel(u64::from(instance_id)),
                        cx,
                    )),
                },
                cx,
            ));
        }

        if chat_open {
            card = card.child(self.render_chat_panel(instance_id, &st.video_id, cx));
        }

        card
    }

    fn render_desc_panel(
        &self,
        instance_id: u32,
        entry: &PlayerCardEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;

        let mut panel = div()
            .p_3()
            .rounded_md()
            .bg(theme.bg_inset)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_1();

        if entry.desc_loading {
            return panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.desc.loading").to_string()),
            );
        }

        if let Some(err) = &entry.desc_error {
            return panel.child(div().text_xs().text_color(theme.danger).child(t_fmt(
                lang,
                "player.desc.failed",
                &[("message", err)],
            )));
        }

        let Some(text) = &entry.desc_text else {
            return panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.desc.empty").to_string()),
            );
        };

        if text.trim().is_empty() {
            return panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "player.desc.empty").to_string()),
            );
        }

        let lines = entry.desc_parsed.as_deref().unwrap_or(&[]);
        for (line_idx, cached_line) in lines.iter().enumerate() {
            let segs = match cached_line {
                CachedDescLine::Blank => {
                    panel = panel.child(div().h(px(6.0)));
                    continue;
                }
                CachedDescLine::Segments(segs) => segs,
            };
            let mut row = div().flex().flex_wrap().items_center().gap_1().text_xs();
            for (seg_idx, seg) in segs.iter().enumerate() {
                match seg {
                    CachedDescSegment::Text(s) => {
                        row = row.child(div().text_color(theme.fg).child(s.clone()));
                    }
                    CachedDescSegment::Url { text: label, url } => {
                        let url = url.clone();
                        row = row.child(
                            div()
                                .id((
                                    "ytb-desc-url",
                                    (instance_id as usize) * 10000 + line_idx * 100 + seg_idx,
                                ))
                                .text_color(theme.accent)
                                .cursor_pointer()
                                .hover(move |s| s.bg(theme.bg_hover))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Err(e) = platform::open_url(&url) {
                                        this.push_toast(e, ToastKind::Danger, cx);
                                    }
                                }))
                                .child(label.clone()),
                        );
                    }
                    CachedDescSegment::Seek {
                        text: label,
                        seconds,
                    } => {
                        let seconds = *seconds;
                        row = row.child(
                            div()
                                .id((
                                    "ytb-desc-seek",
                                    (instance_id as usize) * 10000 + line_idx * 100 + seg_idx,
                                ))
                                .px_1()
                                .rounded_sm()
                                .bg(theme.bg_highlight)
                                .text_color(theme.fg)
                                .cursor_pointer()
                                .hover(move |s| s.bg(theme.accent).text_color(theme.on_accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.send_player_action(
                                        instance_id,
                                        PlayerAction::Seek { seconds },
                                        cx,
                                    );
                                }))
                                .child(label.clone()),
                        );
                    }
                }
            }
            panel = panel.child(row);
        }

        panel
    }
}

/// `PlayerState` がビット単位で完全同値か判定する（`GPUI-OPT-14`）。
fn player_state_unchanged(prev: &PlayerState, next: &PlayerState) -> bool {
    prev.instance_id == next.instance_id
        && prev.video_id == next.video_id
        && prev.pause == next.pause
        && prev.position.to_bits() == next.position.to_bits()
        && prev.duration.to_bits() == next.duration.to_bits()
        && prev.fps.to_bits() == next.fps.to_bits()
        && prev.state == next.state
        && prev.volume.to_bits() == next.volume.to_bits()
        && prev.mute == next.mute
        && prev.speed.to_bits() == next.speed.to_bits()
        && prev.media_title == next.media_title
        && prev.format == next.format
        && prev.audio_device == next.audio_device
        && (Arc::ptr_eq(&prev.sub_tracks, &next.sub_tracks) || prev.sub_tracks == next.sub_tracks)
        && prev.sid == next.sid
        && prev.is_live == next.is_live
}

/// プレイヤーカード本体の描画項目（整数秒・再生状態・タイトル・音量・速度・画質/字幕/音声先・ライブ判定等）が
/// 変化したかを判定する（`GPUI-OPT-04 第 1 段`: 4 Hz の小数秒更新でカード全体を再描画しない）。
fn player_card_display_changed(prev: &PlayerState, next: &PlayerState) -> bool {
    let prev_sec = prev
        .position
        .is_finite()
        .then(|| prev.position.floor() as i64);
    let next_sec = next
        .position
        .is_finite()
        .then(|| next.position.floor() as i64);
    prev_sec != next_sec
        || prev.video_id != next.video_id
        || prev.pause != next.pause
        || prev.duration.to_bits() != next.duration.to_bits()
        || prev.fps.to_bits() != next.fps.to_bits()
        || prev.state != next.state
        || prev.volume.to_bits() != next.volume.to_bits()
        || prev.mute != next.mute
        || prev.speed.to_bits() != next.speed.to_bits()
        || prev.media_title != next.media_title
        || prev.format != next.format
        || prev.audio_device != next.audio_device
        || (!Arc::ptr_eq(&prev.sub_tracks, &next.sub_tracks) && prev.sub_tracks != next.sub_tracks)
        || prev.sid != next.sid
        || prev.is_live != next.is_live
}

fn should_show_jump_to_live_button(state: &PlayerState) -> bool {
    state.is_live
}

fn parse_description_lines(text: &str) -> Vec<CachedDescLine> {
    text.split('\n')
        .map(|raw_line| {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line.is_empty() {
                CachedDescLine::Blank
            } else {
                let segs = parse_description(line)
                    .into_iter()
                    .map(|seg| match seg {
                        DescSegment::Text(s) => CachedDescSegment::Text(SharedString::from(s)),
                        DescSegment::Url { text, url } => CachedDescSegment::Url {
                            text: SharedString::from(text),
                            url: SharedString::from(url),
                        },
                        DescSegment::Seek { text, seconds } => CachedDescSegment::Seek {
                            text: SharedString::from(text),
                            seconds,
                        },
                    })
                    .collect();
                CachedDescLine::Segments(segs)
            }
        })
        .collect()
}

/// `yt-dlp` のパス解決と `--version` 応答取得の双方が成功しているか判定する。
fn is_ytdlp_ready(path: Option<&str>, version: Option<&str>) -> bool {
    path.is_some_and(|p| !p.trim().is_empty()) && version.is_some_and(|v| !v.trim().is_empty())
}

/// 再生入力カード下部診断行を詳細前面表示へ展開すべきか判定する。
///
/// DB スキーマ初期化済み・DB エラーなし・`yt-dlp` 確認/更新中でない・`yt-dlp` 実行確認済み
/// （パス解決かつバージョン応答取得済み）をすべて満たす正常時のみ `false`（コンパクト 1 行表示）を返す。
fn should_expand_play_diag(
    db_schema_version: Option<u32>,
    db_error: Option<&str>,
    ytdlp_checking: bool,
    ytdlp_updating: bool,
    ytdlp_ready: bool,
) -> bool {
    !(db_schema_version.is_some()
        && db_error.is_none()
        && !ytdlp_checking
        && !ytdlp_updating
        && ytdlp_ready)
}

/// 現在再生速度に一致するプリセット値文字列を返す（該当なし時は空文字）。
fn selected_speed_preset(speed: f64) -> String {
    SPEED_PRESETS
        .iter()
        .find(|&&spd| (speed - spd).abs() < 0.01)
        .map(|spd| format!("{spd}"))
        .unwrap_or_default()
}

/// 再生タブの実効幅計算で差し引くキューパネル幅（px）。
const PLAYER_QUEUE_PANEL_WIDTH_PX: f32 = 340.0;

/// 再生カード内ドロップダウントリガーを狭幅上限へ切り替える実効幅閾値（px）。
const PLAYER_NARROW_CONTROLS_BREAKPOINT_PX: f32 = 420.0;

/// ビューポート幅とキューパネル開閉状態から再生タブの実効幅（px）を算出する。
fn player_effective_width(viewport_width: f32, queue_open: bool) -> f32 {
    if queue_open {
        (viewport_width - PLAYER_QUEUE_PANEL_WIDTH_PX).max(0.0)
    } else {
        viewport_width.max(0.0)
    }
}

/// 再生タブ内の各カードヘッダ・診断フッタ・関連パネルを狭幅レイアウトで描画すべきか判定する。
///
/// 最小幅 `600px` かつ `QueuePanel` 展開時（実効幅 `260px`）の横溢れ・極小潰れを防ぐため、
/// 実効幅 `420px` 未満を狭幅と判定する。
fn player_is_narrow_layout(viewport_width: f32, queue_open: bool) -> bool {
    player_effective_width(viewport_width, queue_open) < PLAYER_NARROW_CONTROLS_BREAKPOINT_PX
}

/// 再生カードの画質／字幕および音声出力先ドロップダウントリガーの最大ラベル幅（px）を返す。
///
/// 最小幅 `600px` かつ `QueuePanel` 展開時（実効幅 `260px`）でも横溢れしないよう、
/// 実効幅 `420px` 未満では `(120.0, 140.0)` へ縮小する。
fn player_dropdown_max_widths(viewport_width: f32, queue_open: bool) -> (f32, f32) {
    if player_is_narrow_layout(viewport_width, queue_open) {
        (120.0, 140.0)
    } else {
        (160.0, 200.0)
    }
}

/// 再生で届いた `media_title` をキューのフォールバック項目へ補完し、
/// 統合 `QueuePanel` のキュー一覧が開口中でタイトルが実際に更新された場合は `true` を返す。
fn apply_player_media_title_to_queue(
    queue_store: &mut crate::logic::queue::QueueStore,
    video_id: &str,
    media_title: &str,
) -> (crate::logic::queue::QueueEffects, bool) {
    let queue_list_visible = queue_store.panel_open && queue_store.panel_side_tab.is_none();
    let prev_title = queue_list_visible.then(|| queue_store.meta_of(video_id).title);
    let fx = queue_store.on_player_media_title(video_id, media_title);
    let title_updated = prev_title
        .as_deref()
        .is_some_and(|prev| queue_store.meta_of(video_id).title != prev);
    (fx, title_updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logic::format::SPEED_PRESETS;

    fn sample_player_state(is_live: bool, state: PlayStatus) -> PlayerState {
        PlayerState {
            instance_id: 1,
            video_id: "dQw4w9WgXcQ".to_string(),
            pause: false,
            position: 42.0,
            duration: 0.0,
            fps: 60.0,
            state,
            volume: 100.0,
            mute: false,
            speed: 1.0,
            media_title: "Live Stream".to_string(),
            format: "best".to_string(),
            audio_device: "auto".to_string(),
            sub_tracks: Arc::from([]),
            sid: "no".to_string(),
            is_live,
        }
    }

    #[test]
    fn jtl_ui_01_should_show_jump_to_live_button_only_when_live() {
        assert!(should_show_jump_to_live_button(&sample_player_state(
            true,
            PlayStatus::Playing
        )));
        assert!(should_show_jump_to_live_button(&sample_player_state(
            true,
            PlayStatus::Paused
        )));
        assert!(!should_show_jump_to_live_button(&sample_player_state(
            false,
            PlayStatus::Playing
        )));
        assert!(!should_show_jump_to_live_button(&sample_player_state(
            false,
            PlayStatus::Idle
        )));
    }

    /// PL-01: 正常時は診断行をコンパクト表示（`false`）にすること。
    #[test]
    fn pl_01_should_expand_play_diag_ready_is_compact() {
        assert!(!should_expand_play_diag(Some(10), None, false, false, true));
    }

    /// PL-02: DB エラー時および DB スキーマ未取得時は詳細展開（`true`）すること。
    #[test]
    fn pl_02_should_expand_play_diag_db_error_or_unready() {
        assert!(should_expand_play_diag(
            None,
            Some("sqlite open error"),
            false,
            false,
            true
        ));
        assert!(should_expand_play_diag(
            Some(10),
            Some("migration warning"),
            false,
            false,
            true
        ));
        assert!(should_expand_play_diag(None, None, false, false, true));
    }

    /// PL-03: `yt-dlp` 未検出時は詳細展開（`true`）すること。
    #[test]
    fn pl_03_should_expand_play_diag_ytdlp_missing() {
        assert!(should_expand_play_diag(Some(10), None, false, false, false));
    }

    /// PL-04: `yt-dlp` 確認中および更新中は詳細展開（`true`）すること。
    #[test]
    fn pl_04_should_expand_play_diag_ytdlp_busy() {
        assert!(should_expand_play_diag(Some(10), None, true, false, true));
        assert!(should_expand_play_diag(Some(10), None, false, true, true));
    }

    /// PL-05: 速度プリセット一致時は値文字列、非一致時は空文字を返すこと。
    #[test]
    fn pl_05_selected_speed_preset_matching_and_non_matching() {
        for &spd in SPEED_PRESETS {
            assert_eq!(selected_speed_preset(spd), format!("{spd}"));
        }
        // 0.01 未満の誤差は最も近いプリセットへ一致する
        assert_eq!(selected_speed_preset(1.004), "1");
        assert_eq!(selected_speed_preset(1.249), "1.25");
        // プリセット外・NaN は空文字を返す
        assert_eq!(selected_speed_preset(0.9), "");
        assert_eq!(selected_speed_preset(1.1), "");
        assert_eq!(selected_speed_preset(3.0), "");
        assert_eq!(selected_speed_preset(f64::NAN), "");
    }

    /// PL-06: `ytdlp.path` に不正パスや起動不能バイナリ（`path: Some`, `version: None`/空）がある場合は正常縮約せず展開すること。
    #[test]
    fn pl_06_invalid_ytdlp_path_without_version_is_not_ready_and_expands() {
        assert!(!is_ytdlp_ready(Some("/invalid/yt-dlp"), None));
        assert!(!is_ytdlp_ready(Some("/invalid/yt-dlp"), Some("")));
        assert!(!is_ytdlp_ready(Some("/invalid/yt-dlp"), Some("   ")));
        assert!(!is_ytdlp_ready(Some(""), Some("2025.01.01")));
        assert!(!is_ytdlp_ready(None, Some("2025.01.01")));
        assert!(should_expand_play_diag(
            Some(10),
            None,
            false,
            false,
            is_ytdlp_ready(Some("/invalid/yt-dlp"), None)
        ));

        let ready = is_ytdlp_ready(Some("/usr/bin/yt-dlp"), Some("2025.01.01"));
        assert!(ready);
        assert!(!should_expand_play_diag(
            Some(10),
            None,
            false,
            false,
            ready
        ));
    }

    /// PL-07: 最小幅 600px × キュー開閉で狭幅縦積み判定とプレイヤーカード内プルダウン最大幅が切り替わること。
    #[test]
    fn pl_07_player_dropdown_max_widths_handle_min_window_and_queue_panel() {
        assert_eq!(player_effective_width(600.0, false), 600.0);
        assert_eq!(player_effective_width(600.0, true), 260.0);
        assert_eq!(player_effective_width(200.0, true), 0.0);

        // 狭幅レイアウト判定（カードヘッダ 2 段化・診断フッタ折り返し・関連動画アクション配置）
        assert!(!player_is_narrow_layout(600.0, false));
        assert!(player_is_narrow_layout(600.0, true));
        assert!(player_is_narrow_layout(419.9, false));
        assert!(!player_is_narrow_layout(420.0, false));
        assert!(player_is_narrow_layout(759.9, true));
        assert!(!player_is_narrow_layout(760.0, true));

        // 最小幅 600px + キュー閉（実効 600px >= 420px）は通常上限
        assert_eq!(player_dropdown_max_widths(600.0, false), (160.0, 200.0));
        // 最小幅 600px + キュー開（実効 260px < 420px）は狭幅上限
        assert_eq!(player_dropdown_max_widths(600.0, true), (120.0, 140.0));
        // 境界 420px（キュー開時は 760px）
        assert_eq!(player_dropdown_max_widths(759.9, true), (120.0, 140.0));
        assert_eq!(player_dropdown_max_widths(760.0, true), (160.0, 200.0));
        assert_eq!(player_dropdown_max_widths(1280.0, true), (160.0, 200.0));
    }

    /// GPUI-OPT-04 / GPUI-OPT-14: `PlayerState` 同値ガードおよび整数秒カード描画ガードを検証する。
    #[test]
    fn gpui_opt_04_and_14_player_state_equality_and_card_display_guard() {
        let base = sample_player_state(false, PlayStatus::Playing);
        assert!(player_state_unchanged(&base, &base));
        assert!(!player_card_display_changed(&base, &base));

        // 同一整数秒内の小数秒更新（12.0 -> 12.25 -> 12.75）は state 変化あり・カード表示変化なし
        let mut tick_subsec = base.clone();
        tick_subsec.position = base.position.floor() + 0.25;
        let mut tick_subsec2 = base.clone();
        tick_subsec2.position = base.position.floor() + 0.75;
        assert!(!player_state_unchanged(&tick_subsec, &tick_subsec2));
        assert!(!player_card_display_changed(&tick_subsec, &tick_subsec2));

        // 整数秒が跨いだ瞬間（12.75 -> 13.0）はカード表示変化あり
        let mut next_sec = tick_subsec2.clone();
        next_sec.position = base.position.floor() + 1.0;
        assert!(player_card_display_changed(&tick_subsec2, &next_sec));

        // paused / title / volume / speed / is_live 変化時は同一秒でもカード表示変化あり
        let mut paused = tick_subsec.clone();
        paused.pause = !paused.pause;
        assert!(player_card_display_changed(&tick_subsec, &paused));

        let mut titled = tick_subsec.clone();
        titled.media_title = "別のタイトル".to_string();
        assert!(player_card_display_changed(&tick_subsec, &titled));

        let mut vol = tick_subsec.clone();
        vol.volume += 5.0;
        assert!(player_card_display_changed(&tick_subsec, &vol));

        let mut spd = tick_subsec.clone();
        spd.speed = 1.5;
        assert!(player_card_display_changed(&tick_subsec, &spd));

        let mut live = tick_subsec.clone();
        live.is_live = true;
        assert!(player_card_display_changed(&tick_subsec, &live));
    }

    /// GPUI-OPT-04 回帰: 非 `NavTab::Play` タブで統合 `QueuePanel` 開口中に
    /// `on_player_media_title` がフォールバックタイトルを実タイトルへ補完したときは
    /// 再描画通知フラグ `true` を返し、パネル閉鎖・他サイドタブ・既補完時は `false` を返す。
    #[test]
    fn gpui_opt_04_queue_panel_title_enrichment_notifies_off_play_tab() {
        use crate::logic::queue::{QueuePanelSideTab, QueueStore};
        use ytb_core::model::VideoRef;

        let mut store = QueueStore::new();
        let _ = store.remember_meta(&VideoRef {
            video_id: "dQw4w9WgXcQ".to_string(),
            title: "dQw4w9WgXcQ".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        });

        // 1) パネル閉鎖中は補完が起きてもシェル再描画不要
        store.panel_open = false;
        let (_fx, notify) =
            apply_player_media_title_to_queue(&mut store, "dQw4w9WgXcQ", "Real Title 1");
        assert!(!notify);
        assert_eq!(store.meta_of("dQw4w9WgXcQ").title, "Real Title 1");

        // 2) パネル開口かつキュー一覧表示中にフォールバック項目が実タイトル補完されたら通知必須
        let _ = store.remember_meta(&VideoRef {
            video_id: "aqz-KE-bpKQ".to_string(),
            title: "aqz-KE-bpKQ".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        });
        store.panel_open = true;
        store.panel_side_tab = None;
        let (_fx, notify) =
            apply_player_media_title_to_queue(&mut store, "aqz-KE-bpKQ", "Big Buck Bunny");
        assert!(notify);
        assert_eq!(store.meta_of("aqz-KE-bpKQ").title, "Big Buck Bunny");

        // 3) 既に実タイトル補完済みの 2 回目以降は再描画不要
        let (_fx, notify_again) =
            apply_player_media_title_to_queue(&mut store, "aqz-KE-bpKQ", "Big Buck Bunny");
        assert!(!notify_again);

        // 4) 他サイドタブ表示中（キュー一覧非表示）は再描画不要
        let _ = store.remember_meta(&VideoRef {
            video_id: "LXb3EKWsInQ".to_string(),
            title: "LXb3EKWsInQ".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        });
        store.panel_side_tab = Some(QueuePanelSideTab::Waits);
        let (_fx, notify_other_tab) =
            apply_player_media_title_to_queue(&mut store, "LXb3EKWsInQ", "Costa Rica 4K");
        assert!(!notify_other_tab);
    }
}
