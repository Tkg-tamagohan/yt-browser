//! プレイヤー操作・音声デバイス取得・再生窓整列・チャンネル購読・概要欄取得。

use std::sync::Arc;

use gpui::{Context, SharedString};
use ytb_core::model::{PlayerAction, PlayerBackend, PlayingChannel};
use ytb_core::workflow;

use crate::components::toast::{ToastAction, ToastKind};
use crate::i18n::{t, t_fmt};
use crate::logic::desc::{parse_description, DescSegment};
use crate::logic::pip_tile::{pip_tile_monitor, plan_tile_geometries};
use crate::logic::playback_error::PLAYBACK_ERROR_TOAST_DURATION;

use super::super::{
    CachedDescLine, CachedDescSegment, ShellView, NORMAL_TOAST_DURATION, SETTING_WINDOW_SCREEN,
};

/// 品質オーバーライドを記録すべきか（対象プレイヤーカードが生存中か）を判定する。
fn should_record_format_override(card_exists: bool) -> bool {
    card_exists
}

impl ShellView {
    /// 設定変更やインポート後に音声デバイス一覧キャッシュを破棄し、
    /// 稼働中の `mpv` カードがあるときだけ即時再取得する。
    pub(in crate::shell) fn reset_audio_devices_for_active_mpv(&mut self, cx: &mut Context<Self>) {
        let has_mpv_card = self
            .cards
            .values()
            .any(|entry| entry.state.backend == PlayerBackend::Mpv);
        self.audio_devices.clear();
        self.audio_devices_loaded = false;
        if has_mpv_card {
            self.refresh_audio_devices(cx);
        } else {
            self.audio_devices_req = self.audio_devices_req.wrapping_add(1);
            self.audio_devices_loading = false;
        }
    }

    pub(in crate::shell) fn refresh_audio_devices(&mut self, cx: &mut Context<Self>) {
        self.audio_devices_req = self.audio_devices_req.wrapping_add(1);
        let req = self.audio_devices_req;
        self.audio_devices_loading = true;
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { ytb_core::mpv::list_audio_devices().await })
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
                        tracing::warn!(backend = "mpv", error = %msg, "音声出力デバイス一覧の取得に失敗");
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

    /// 指定インスタンスのタイトル付き視聴 URL をクリップボードへコピーして通知する。
    pub(in crate::shell) fn copy_player_link(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let Some(entry) = self.cards.get(&instance_id) else {
            return;
        };
        let text =
            crate::logic::format::link_copy_text(&entry.state.video_id, &entry.state.media_title);
        crate::platform::write_clipboard_text(cx, text);
        self.push_toast(
            t(self.lang, "player.copyLink.done").to_string(),
            ToastKind::Success,
            cx,
        );
    }

    pub(in crate::shell) fn send_player_action(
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
                        if should_record_format_override(view.cards.contains_key(&instance_id)) {
                            view.format_overrides.insert(instance_id);
                        }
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

    pub(super) fn close_player(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let _ = rt
                .spawn(async move { players.close(instance_id).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.cards.remove(&instance_id);
                view.overlay_meta_sync.remove(instance_id);
                view.overlay_meta_pending.remove(&instance_id);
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

    pub(in crate::shell) fn take_screenshot(&mut self, instance_id: u32, cx: &mut Context<Self>) {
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

    pub(super) fn tile_pip_windows(&mut self, cx: &mut Context<Self>) {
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

    pub(in crate::shell) fn fetch_playing_channel(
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
                            view.sync_smtc_meta_for_instance(instance_id, cx);
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn subscribe_card_channel(&mut self, instance_id: u32, cx: &mut Context<Self>) {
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
        let twitch = Arc::clone(&self.twitch_session);
        let rt = self.rt_handle.clone();

        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move {
                    let sub = workflow::channel::subscribe_channel_with_twitch(
                        &input,
                        None,
                        &db,
                        &poller,
                        &ytapi,
                        &resolver,
                        Some(twitch.as_ref()),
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
                            view.sync_smtc_meta_for_instance(instance_id, cx);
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

    pub(super) fn toggle_description(&mut self, instance_id: u32, cx: &mut Context<Self>) {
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

    pub(in crate::shell) fn fetch_description_for_card(
        &mut self,
        instance_id: u32,
        video_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.cards.get_mut(&instance_id) else {
            return;
        };
        let supports_desc =
            crate::logic::player::resolve_media_panel_guards(&video_id).desc_resolve;
        entry.desc_req = entry.desc_req.saturating_add(1);
        let req = entry.desc_req;
        entry.desc_text = None;
        entry.desc_parsed = None;
        entry.desc_error = None;
        entry.desc_video_id = video_id.clone();
        if !supports_desc {
            entry.desc_loading = false;
            cx.notify();
            return;
        }
        entry.desc_loading = true;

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

#[cfg(test)]
mod tests {
    /// GU-08: 閉鎖済みカードへの品質オーバーライド応答を `format_overrides` へ再登録しない。
    #[test]
    fn should_record_format_override_only_for_live_card() {
        assert!(super::should_record_format_override(true));
        assert!(!super::should_record_format_override(false));
    }
}
