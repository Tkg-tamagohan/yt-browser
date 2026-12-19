//! コアイベント処理（`handle_core_event`）および deep link 処理（`handle_open_url_item`）。

use std::collections::HashMap;
use std::sync::Arc;

use gpui::{Context, SharedString};
use ytb_core::deep_link::OpenUrlItem;
use ytb_core::ports::{emit_event, AppEvent};
use ytb_core::sponsor::SETTING_SHOW_SEGMENTS;
use ytb_core::util::setting_off_disabled;
use ytb_core::workflow;

use crate::components::toast::{ToastAction, ToastKind};
use crate::i18n::{sponsor_category_label, t, t_fmt, Language, SETTING_UI_LANGUAGE};
use crate::logic::deeplink::{
    plan_open_url_dispatch, plan_open_url_playlist_completion, plan_open_url_video_completion,
    OpenUrlDispatch, OpenUrlPlaylistOutcome, OpenUrlTargetTab, OpenUrlToastKind,
    OpenUrlVideoOutcome,
};
use crate::logic::feed::{player_navigate_on_play, SETTING_PLAYER_NAVIGATE_ON_PLAY};
use crate::logic::livewait::format_wait_status_toast;
use crate::logic::playback_error::{
    resolve_playback_error_notice, PlaybackErrorActionKind, PLAYBACK_ERROR_TOAST_DURATION,
};
use crate::logic::queue::should_emit_player_ended_toast;
use crate::logic::seek::SponsorSegment;
use crate::logic::settings::{ui_confirm_unsaved_enabled, SETTING_UI_CONFIRM_UNSAVED};
use crate::logic::shell_notify::{plan_core_event_ui_effect, CoreEventKind, EventToastPolicy};
use crate::logic::shortcuts::{shortcuts_enabled, SETTING_UI_SHORTCUTS};
use crate::theme::{
    Density, ThemeMode, UiFontFamily, SETTING_UI_DENSITY, SETTING_UI_FONT_FAMILY, SETTING_UI_THEME,
};

use super::{NavTab, ShellView};

/// イベントバッチの `AppEvent::PlayerState` 連続更新を順序厳守で畳み込む（`GPUI-OPT-13` / `CORE-OPT-10`）。
///
/// 同一 `instance_id` かつ同一 `video_id` であり、間に当該 `instance_id` の境界イベント
/// （`PlayerEnded`・`PlayerClosed`・`PlayerRestarted`・`SponsorSegments`・
/// `SponsorSkipped`・`ChatOpenPanel` 等）やグローバルイベントを一切跨がない
/// 連続更新のみ最新ペイロードへ畳み込む。
pub(super) fn coalesce_event_batch(batch: Vec<Arc<AppEvent>>) -> Vec<Arc<AppEvent>> {
    if batch.len() <= 1 {
        return batch;
    }
    let mut out: Vec<Arc<AppEvent>> = Vec::with_capacity(batch.len());
    // instance_id -> (out 内インデックス, video_id)
    let mut active_state_slots: HashMap<u32, (usize, String)> = HashMap::new();

    for ev in batch {
        match ev.as_ref() {
            AppEvent::PlayerState(st) => {
                if let Some((slot_idx, prev_vid)) = active_state_slots.get(&st.instance_id) {
                    if prev_vid == &st.video_id {
                        out[*slot_idx] = ev;
                        continue;
                    }
                }
                let idx = out.len();
                let inst_id = st.instance_id;
                let video_id_owned = st.video_id.clone();
                out.push(ev);
                active_state_slots.insert(inst_id, (idx, video_id_owned));
            }
            AppEvent::PlayerEnded(e) => {
                active_state_slots.remove(&e.instance_id);
                out.push(ev);
            }
            AppEvent::PlayerClosed { instance_id }
            | AppEvent::PlayerRestarted { instance_id, .. }
            | AppEvent::PlayerMediaAction { instance_id, .. }
            | AppEvent::ChatOpenPanel { instance_id, .. } => {
                active_state_slots.remove(instance_id);
                out.push(ev);
            }
            AppEvent::SponsorSegments(s) => {
                active_state_slots.remove(&s.instance_id);
                out.push(ev);
            }
            AppEvent::SponsorSkipped(s) => {
                active_state_slots.remove(&s.instance_id);
                out.push(ev);
            }
            // グローバルイベントは全スロットを無効化する
            AppEvent::OpenUrl(_)
            | AppEvent::LiveWaitChanged(_)
            | AppEvent::LiveWaitStatus(_)
            | AppEvent::LibraryPlaylistsChanged(_)
            | AppEvent::FeedNewItems(_)
            | AppEvent::FeedStatus(_)
            | AppEvent::FeedKindUpdated(_)
            | AppEvent::FeedReadUpdated(_)
            | AppEvent::ChatMessage(_)
            | AppEvent::ChatStatus(_)
            | AppEvent::ChatReset(_)
            | AppEvent::SettingsChanged(_) => {
                active_state_slots.clear();
                out.push(ev);
            }
        }
    }

    out
}

fn to_nav_tab(tab: OpenUrlTargetTab) -> NavTab {
    match tab {
        OpenUrlTargetTab::Play => NavTab::Play,
        OpenUrlTargetTab::Library => NavTab::Library,
    }
}

fn to_toast_kind(kind: OpenUrlToastKind) -> ToastKind {
    match kind {
        OpenUrlToastKind::Info => ToastKind::Info,
        OpenUrlToastKind::Success => ToastKind::Success,
        OpenUrlToastKind::Danger => ToastKind::Danger,
    }
}

/// `AppEvent::SettingsChanged` のキーが依存コマンド状態（`refresh_deps_status`）の
/// 再評価対象かを判定する純粋述語。
pub(super) fn should_refresh_deps_on_setting_changed(key: &str) -> bool {
    matches!(
        key,
        ytb_core::yt::SETTING_YTDLP_PATH
            | ytb_core::yt::SETTING_DENO_PATH
            | ytb_core::mpv::SETTING_PLAYER_BACKEND
    )
}

impl ShellView {
    // =========================================================================
    // コアイベント処理
    // =========================================================================

    /// 単一コアイベントを反映し、`ShellView::cx.notify()` が必要なら `true` を返す。
    pub(super) fn handle_core_event(&mut self, event: &AppEvent, cx: &mut Context<Self>) -> bool {
        match event {
            AppEvent::OpenUrl(item) => {
                self.handle_open_url_item(item.clone(), cx);
                false
            }
            AppEvent::PlayerState(state) => self.upsert_player_state(state.clone(), cx),
            AppEvent::PlayerEnded(ev) => {
                let end_loop_mode = self.queue_store.loop_mode(ev.instance_id);
                if ev.reason == "error" {
                    let notice = resolve_playback_error_notice(
                        self.lang,
                        &ev.video_id,
                        ev.error_kind.as_deref(),
                        ev.error_detail.as_deref(),
                    );
                    let action = notice.action_kind.map(|k| match k {
                        PlaybackErrorActionKind::OpenDeps => ToastAction::OpenDeps,
                        PlaybackErrorActionKind::OpenLogs => ToastAction::OpenLogs,
                    });
                    let action_label = notice
                        .action_label_key
                        .map(|k| SharedString::from(t(self.lang, k).to_string()));
                    self.push_toast_with_action(
                        notice.msg,
                        ToastKind::Danger,
                        action_label,
                        action,
                        PLAYBACK_ERROR_TOAST_DURATION,
                        cx,
                    );
                } else if should_emit_player_ended_toast(ev, end_loop_mode) {
                    self.push_toast(
                        t_fmt(self.lang, "player.ended", &[("reason", &ev.reason)]),
                        ToastKind::Info,
                        cx,
                    );
                }
                // 動画終了・継続遷移とも mpv 側で A-B は解除される
                self.ab_store.drop_instance(ev.instance_id);
                let q_fx = self.queue_store.on_player_ended(ev);
                self.apply_queue_effects_inner(q_fx, ev.closed.then_some(ev.instance_id), cx);
                self.smtc_sync.remove(ev.instance_id);
                if ev.closed {
                    self.cleanup_chat_panel(ev.instance_id, Some(&ev.video_id), cx);
                    self.cards.remove(&ev.instance_id);
                    self.cancel_autoscroll(cx);
                    self.format_overrides.remove(&ev.instance_id);
                    self.sponsor_segments.remove(&ev.instance_id);
                    self.close_context_menu_if_source_card(ev.instance_id, cx);
                    self.close_play_dropdown_on_card_removed(ev.instance_id, cx);
                    self.prune_shortcut_selection();
                } else if ev
                    .continued_video_id
                    .as_deref()
                    .is_some_and(|next| next != ev.video_id)
                {
                    self.cleanup_chat_panel(ev.instance_id, Some(&ev.video_id), cx);
                    self.close_play_dropdown_for_instance(ev.instance_id, cx);
                }
                self.refresh_resume_hint_now(cx);
                true
            }
            AppEvent::PlayerClosed { instance_id } => {
                let instance_id = *instance_id;
                self.ab_store.drop_instance(instance_id);
                let q_fx = self.queue_store.on_player_closed(instance_id);
                self.apply_queue_effects_inner(q_fx, Some(instance_id), cx);
                self.smtc_sync.remove(instance_id);
                self.cleanup_chat_panel(instance_id, None, cx);
                self.cards.remove(&instance_id);
                self.cancel_autoscroll(cx);
                self.format_overrides.remove(&instance_id);
                self.sponsor_segments.remove(&instance_id);
                self.close_context_menu_if_source_card(instance_id, cx);
                self.close_play_dropdown_on_card_removed(instance_id, cx);
                self.prune_shortcut_selection();
                self.refresh_resume_hint_now(cx);
                true
            }
            AppEvent::PlayerRestarted {
                instance_id,
                attempt,
                ..
            } => {
                self.ab_store.drop_instance(*instance_id);
                self.smtc_sync.remove(*instance_id);
                let id_str = instance_id.to_string();
                let msg = if let Some(attempt) = attempt {
                    let attempt_str = attempt.to_string();
                    t_fmt(
                        self.lang,
                        "player.restarted.attempt",
                        &[("id", &id_str), ("attempt", &attempt_str)],
                    )
                } else {
                    t_fmt(self.lang, "player.restarted", &[("id", &id_str)])
                };
                self.push_toast(msg, ToastKind::Warn, cx);
                false
            }
            AppEvent::LiveWaitChanged(_) => {
                self.refresh_live_waits(cx);
                false
            }
            AppEvent::LibraryPlaylistsChanged(changed) => {
                self.on_library_playlists_changed_event(changed.clone(), cx);
                false
            }
            AppEvent::FeedNewItems(ev) => {
                let fx = plan_core_event_ui_effect(
                    CoreEventKind::FeedNewItems,
                    self.active_tab.to_shell_tab(),
                );
                if fx.toast == EventToastPolicy::Always {
                    let count_str = ev.count.to_string();
                    self.push_toast(
                        t_fmt(self.lang, "feed.newItems", &[("count", &count_str)]),
                        ToastKind::Info,
                        cx,
                    );
                }
                if fx.reload_feed {
                    self.feed_load_items(cx);
                }
                fx.notify_shell
            }
            AppEvent::FeedStatus(ev) => {
                let fx = plan_core_event_ui_effect(
                    CoreEventKind::FeedStatus,
                    self.active_tab.to_shell_tab(),
                );
                if fx.toast == EventToastPolicy::Always {
                    let kind = match ev.level.as_str() {
                        "error" => ToastKind::Danger,
                        "warn" => ToastKind::Warn,
                        _ => ToastKind::Info,
                    };
                    self.push_toast(
                        t_fmt(self.lang, "feed.statusEvent", &[("message", &ev.message)]),
                        kind,
                        cx,
                    );
                }
                fx.notify_shell
            }
            AppEvent::FeedKindUpdated(_) => {
                let fx = plan_core_event_ui_effect(
                    CoreEventKind::FeedKindUpdated,
                    self.active_tab.to_shell_tab(),
                );
                if fx.reload_feed {
                    self.feed_load_items(cx);
                }
                fx.notify_shell
            }
            AppEvent::FeedReadUpdated(_) => {
                let fx = plan_core_event_ui_effect(
                    CoreEventKind::FeedReadUpdated,
                    self.active_tab.to_shell_tab(),
                );
                if fx.reload_feed {
                    self.feed_load_items(cx);
                }
                fx.notify_shell
            }
            AppEvent::LiveWaitStatus(ev) => {
                let kind = match ev.level.as_str() {
                    "error" => ToastKind::Danger,
                    "warn" => ToastKind::Warn,
                    _ => ToastKind::Info,
                };
                let msg = format_wait_status_toast(self.lang, &ev.message);
                self.push_toast(msg, kind, cx);
                false
            }
            AppEvent::SponsorSegments(ev) => {
                let segments: Vec<SponsorSegment> = ev
                    .segments
                    .iter()
                    .map(|s| SponsorSegment {
                        category: s.category.clone(),
                        start: s.start,
                        end: s.end,
                        action: s.action.to_string(),
                    })
                    .collect();
                // player://state より先に届いた場合でも欠落させないよう独立マップへ保持する
                self.sponsor_segments
                    .insert(ev.instance_id, (ev.video_id.clone(), segments.clone()));
                if let Some(entry) = self.cards.get(&ev.instance_id) {
                    if entry.state.video_id == ev.video_id {
                        entry.seek_bar.update(cx, |sb, cx| {
                            sb.set_segments(segments, cx);
                        });
                    }
                }
                false
            }
            AppEvent::SponsorSkipped(ev) => {
                let key = if ev.action == "notify" {
                    "player.sponsor.notify"
                } else {
                    "player.sponsor.skipped"
                };
                let cat_label = sponsor_category_label(self.lang, &ev.category);
                self.push_toast(
                    t_fmt(self.lang, key, &[("category", cat_label)]),
                    ToastKind::Info,
                    cx,
                );
                false
            }
            AppEvent::ChatMessage(evs) => {
                self.handle_chat_messages(evs.clone(), cx);
                false
            }
            AppEvent::ChatStatus(st) => {
                let fx = plan_core_event_ui_effect(
                    CoreEventKind::ChatStatus,
                    self.active_tab.to_shell_tab(),
                );
                self.handle_chat_status(st.clone(), cx);
                fx.notify_shell
            }
            AppEvent::ChatReset(rst) => {
                self.handle_chat_reset(rst.clone(), cx);
                false
            }
            AppEvent::ChatOpenPanel {
                instance_id,
                video_id,
            } => {
                self.handle_chat_open_panel(*instance_id, video_id.clone(), cx);
                false
            }
            AppEvent::PlayerMediaAction {
                instance_id,
                action,
            } => {
                self.handle_player_media_action(*instance_id, *action, cx);
                false
            }
            AppEvent::SettingsChanged(ev) => {
                if ev.key == SETTING_SHOW_SEGMENTS {
                    self.sponsor_show_segments_req = self.sponsor_show_segments_req.wrapping_add(1);
                    self.apply_sponsor_show_segments(
                        setting_off_disabled(Some(ev.value.clone())),
                        cx,
                    );
                } else if ev.key == SETTING_UI_SHORTCUTS {
                    self.shortcuts_req = self.shortcuts_req.wrapping_add(1);
                    self.shortcuts_enabled = shortcuts_enabled(Some(&ev.value));
                    if !self.shortcuts_enabled {
                        self.shortcut_selected = None;
                    }
                    return true;
                } else if ev.key == SETTING_PLAYER_NAVIGATE_ON_PLAY {
                    self.navigate_on_play_req = self.navigate_on_play_req.wrapping_add(1);
                    self.navigate_on_play = player_navigate_on_play(Some(&ev.value));
                } else if ev.key == SETTING_UI_THEME {
                    self.ui_theme_req = self.ui_theme_req.wrapping_add(1);
                    self.apply_theme_mode(ThemeMode::from_setting(Some(&ev.value)), cx);
                } else if ev.key == SETTING_UI_DENSITY {
                    self.ui_density_req = self.ui_density_req.wrapping_add(1);
                    self.apply_density(Density::from_setting(Some(&ev.value)), cx);
                } else if ev.key == SETTING_UI_FONT_FAMILY {
                    self.ui_font_req = self.ui_font_req.wrapping_add(1);
                    self.apply_ui_font(UiFontFamily::from_setting(Some(&ev.value)), cx);
                } else if ev.key == SETTING_UI_LANGUAGE {
                    self.ui_lang_req = self.ui_lang_req.wrapping_add(1);
                    self.apply_language(Language::from_setting(Some(&ev.value)), cx);
                } else if ev.key == SETTING_UI_CONFIRM_UNSAVED {
                    self.confirm_unsaved_req = self.confirm_unsaved_req.wrapping_add(1);
                    self.confirm_unsaved = ui_confirm_unsaved_enabled(Some(&ev.value));
                    return true;
                } else if ev.key == ytb_core::yt::SETTING_QUALITY_CUSTOM_FORMAT {
                    self.custom_quality_req = self.custom_quality_req.wrapping_add(1);
                    let trimmed = ev.value.trim();
                    self.custom_quality_format = (!trimmed.is_empty()).then(|| trimmed.to_string());
                    return true;
                } else if ev.key == ytb_core::yt::SETTING_QUALITY_FORMAT {
                    if let Some(cf) =
                        crate::logic::format::resolve_saved_custom_quality(None, Some(&ev.value))
                    {
                        self.custom_quality_req = self.custom_quality_req.wrapping_add(1);
                        self.custom_quality_format = Some(cf);
                        return true;
                    }
                } else if should_refresh_deps_on_setting_changed(&ev.key) {
                    self.refresh_deps_status(cx);
                    if ev.key == ytb_core::yt::SETTING_YTDLP_PATH {
                        self.refresh_ytdlp_status(cx);
                    }
                }
                false
            }
        }
    }

    // =========================================================================
    // deep link 処理
    // =========================================================================

    pub(super) fn handle_open_url_item(&mut self, item: OpenUrlItem, cx: &mut Context<Self>) {
        match plan_open_url_dispatch(
            &mut self.deeplink_dedup,
            item.seq,
            &item.url,
            self.queue_init_done,
        ) {
            OpenUrlDispatch::IgnoreDuplicate => {}
            OpenUrlDispatch::PlayVideo {
                video_id,
                start_sec,
            } => {
                let players = Arc::clone(&self.players);
                let db = self.db.clone();
                let rt = self.rt_handle.clone();
                let vid_for_msg = video_id.clone();
                cx.spawn(async move |this, cx| {
                    let res = rt
                        .spawn(async move {
                            workflow::player::play_video(
                                &video_id, false, None, start_sec, &players, &db,
                            )
                            .await
                        })
                        .await;
                    let _ = this.update(cx, |view, cx| match res {
                        Ok(Ok(_)) => {
                            let plan = plan_open_url_video_completion(
                                OpenUrlVideoOutcome::Ok,
                                view.navigate_on_play,
                            );
                            if let Some(target_tab) = plan.navigate_to {
                                view.switch_tab_respecting_unsaved(to_nav_tab(target_tab), cx);
                            }
                            view.push_toast(
                                t_fmt(view.lang, plan.toast_key, &[("videoId", &vid_for_msg)]),
                                to_toast_kind(plan.toast_kind),
                                cx,
                            );
                        }
                        Ok(Err(e)) => {
                            let plan = plan_open_url_video_completion(
                                OpenUrlVideoOutcome::WorkflowError,
                                view.navigate_on_play,
                            );
                            if plan.use_play_error_toast {
                                view.push_play_error_toast(&e, plan.toast_key, cx);
                            } else {
                                let msg = e.to_string();
                                view.push_toast(
                                    t_fmt(view.lang, plan.toast_key, &[("message", &msg)]),
                                    to_toast_kind(plan.toast_kind),
                                    cx,
                                );
                            }
                        }
                        Err(e) => {
                            let plan = plan_open_url_video_completion(
                                OpenUrlVideoOutcome::JoinError,
                                view.navigate_on_play,
                            );
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, plan.toast_key, &[("message", &msg)]),
                                to_toast_kind(plan.toast_kind),
                                cx,
                            );
                        }
                    });
                })
                .detach();
            }
            OpenUrlDispatch::ImportPlaylist { url } => {
                let ytapi = Arc::clone(&self.ytapi);
                let resolver = self.ytdlp_resolver.clone();
                let db = self.db.clone();
                let meta_resolver = Arc::clone(&self.meta_resolver);
                let event_sink = Arc::clone(&self.event_sink);
                let rt = self.rt_handle.clone();
                cx.spawn(async move |this, cx| {
                    let res = rt
                        .spawn(async move {
                            let pl = workflow::playlist::import_playlist(
                                &url, None, &ytapi, &resolver, &db,
                            )
                            .await?;
                            if pl.item_count > 0 {
                                meta_resolver.wake_now();
                            }
                            emit_event(
                                event_sink.as_ref(),
                                AppEvent::LibraryPlaylistsChanged(Some(pl.clone())),
                            );
                            Ok::<_, workflow::WorkflowError>(pl)
                        })
                        .await;
                    let _ = this.update(cx, |view, cx| match res {
                        Ok(Ok(pl)) => {
                            let plan =
                                plan_open_url_playlist_completion(OpenUrlPlaylistOutcome::Ok);
                            let count_s = pl.item_count.to_string();
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    plan.toast_key,
                                    &[("name", &pl.name), ("count", &count_s)],
                                ),
                                to_toast_kind(plan.toast_kind),
                                cx,
                            );
                            if let Some(target_tab) = plan.navigate_to {
                                view.switch_tab_respecting_unsaved(to_nav_tab(target_tab), cx);
                            }
                        }
                        Ok(Err(e)) => {
                            let plan = plan_open_url_playlist_completion(
                                OpenUrlPlaylistOutcome::WorkflowError,
                            );
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, plan.toast_key, &[("message", &msg)]),
                                to_toast_kind(plan.toast_kind),
                                cx,
                            );
                        }
                        Err(e) => {
                            let plan = plan_open_url_playlist_completion(
                                OpenUrlPlaylistOutcome::JoinError,
                            );
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, plan.toast_key, &[("message", &msg)]),
                                to_toast_kind(plan.toast_kind),
                                cx,
                            );
                        }
                    });
                })
                .detach();
            }
            OpenUrlDispatch::DispatchQueueTarget(target) => {
                self.dispatch_queue_or_playlist_add(target, cx);
            }
            OpenUrlDispatch::BufferPendingQueueTarget(target) => {
                self.pending_queue_deeplinks.push(target);
            }
            OpenUrlDispatch::Unsupported => {
                self.push_toast(
                    t(self.lang, "deeplink.unsupported").to_string(),
                    ToastKind::Warn,
                    cx,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ytb_core::model::{PlayStatus, PlayerEnded, PlayerState, SegmentsPayload, SettingChanged};
    use ytb_core::ports::AppEvent;

    use super::coalesce_event_batch;

    fn state_ev(instance_id: u32, video_id: &str, position: f64) -> Arc<AppEvent> {
        Arc::new(AppEvent::PlayerState(PlayerState {
            instance_id,
            video_id: video_id.to_string(),
            pause: false,
            position,
            duration: 300.0,
            fps: 30.0,
            state: PlayStatus::Playing,
            volume: 100.0,
            mute: false,
            speed: 1.0,
            media_title: String::new(),
            format: "best".to_string(),
            audio_device: "auto".to_string(),
            sub_tracks: Arc::from([]),
            sid: "no".to_string(),
            is_live: false,
        }))
    }

    fn as_state(ev: &AppEvent) -> &PlayerState {
        match ev {
            AppEvent::PlayerState(st) => st,
            other => panic!("expected PlayerState, got {other:?}"),
        }
    }

    /// GPUI-OPT-13: 同一インスタンス・同一動画の連続 `player://state` は畳み込まれ、
    /// 別インスタンスの `player://state` が挟まっても独立して畳み込まれること。
    #[test]
    fn gpui_opt_13_coalesces_same_instance_same_video_across_other_instances() {
        let batch = vec![
            state_ev(1, "vidA", 1.0),
            state_ev(2, "vidB", 5.0),
            state_ev(1, "vidA", 1.25),
            state_ev(2, "vidB", 5.5),
            state_ev(1, "vidA", 1.5),
        ];
        let out = coalesce_event_batch(batch);
        assert_eq!(out.len(), 2);
        assert_eq!(as_state(&out[0]).instance_id, 1);
        assert_eq!(as_state(&out[0]).position, 1.5);
        assert_eq!(as_state(&out[1]).instance_id, 2);
        assert_eq!(as_state(&out[1]).position, 5.5);
    }

    /// GPUI-OPT-13: `videoId` 遷移および境界イベント（`player://ended` / `player://closed` /
    /// `sponsor://segments` / `settings://changed`）を跨ぐ `player://state` は絶対に畳み込まないこと。
    #[test]
    fn gpui_opt_13_does_not_coalesce_across_video_change_or_boundary_events() {
        // 1) videoId 切替は別エントリとして保持
        let switch_batch = vec![
            state_ev(1, "vidA", 10.0),
            state_ev(1, "vidA", 10.25),
            state_ev(1, "vidB", 0.0),
            state_ev(1, "vidB", 0.25),
        ];
        let out = coalesce_event_batch(switch_batch);
        assert_eq!(out.len(), 2);
        assert_eq!(as_state(&out[0]).video_id, "vidA");
        assert_eq!(as_state(&out[0]).position, 10.25);
        assert_eq!(as_state(&out[1]).video_id, "vidB");
        assert_eq!(as_state(&out[1]).position, 0.25);

        // 2) player://ended を跨ぐ同一動画の state は畳み込まない
        let ended_batch = vec![
            state_ev(1, "vidA", 99.0),
            Arc::new(AppEvent::PlayerEnded(PlayerEnded {
                instance_id: 1,
                video_id: "vidA".to_string(),
                reason: "eof".to_string(),
                continued: false,
                continued_video_id: None,
                continued_uid: None,
                armed_seq: 0,
                closed: false,
                error_kind: None,
                error_detail: None,
            })),
            state_ev(1, "vidA", 0.0),
        ];
        let out = coalesce_event_batch(ended_batch);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].event_name(), "player://state");
        assert_eq!(out[1].event_name(), "player://ended");
        assert_eq!(out[2].event_name(), "player://state");

        // 3) player://closed を跨ぐ場合も畳み込まない
        let closed_batch = vec![
            state_ev(1, "vidA", 12.0),
            Arc::new(AppEvent::PlayerClosed { instance_id: 1 }),
            state_ev(1, "vidA", 0.0),
        ];
        assert_eq!(coalesce_event_batch(closed_batch).len(), 3);

        // 4) sponsor://segments を跨ぐ場合も畳み込まない（他インスタンスには影響しない）
        let sponsor_batch = vec![
            state_ev(1, "vidA", 1.0),
            state_ev(2, "vidB", 2.0),
            Arc::new(AppEvent::SponsorSegments(SegmentsPayload {
                instance_id: 1,
                video_id: "vidA".to_string(),
                segments: Vec::new(),
            })),
            state_ev(1, "vidA", 1.5),
            state_ev(2, "vidB", 2.5),
        ];
        let out = coalesce_event_batch(sponsor_batch);
        assert_eq!(out.len(), 4);
        assert_eq!(as_state(&out[0]).instance_id, 1);
        assert_eq!(as_state(&out[0]).position, 1.0);
        assert_eq!(as_state(&out[1]).instance_id, 2);
        assert_eq!(as_state(&out[1]).position, 2.5);
        assert_eq!(out[2].event_name(), "sponsor://segments");
        assert_eq!(as_state(&out[3]).instance_id, 1);
        assert_eq!(as_state(&out[3]).position, 1.5);

        // 5) グローバルイベント（settings://changed 等）を跨ぐ場合は全インスタンスで畳み込まない
        let global_batch = vec![
            state_ev(1, "vidA", 1.0),
            Arc::new(AppEvent::SettingsChanged(SettingChanged {
                key: "sponsor.show_segments".to_string(),
                value: "false".to_string(),
            })),
            state_ev(1, "vidA", 1.5),
        ];
        assert_eq!(coalesce_event_batch(global_batch).len(), 3);
    }

    #[test]
    fn settings_changed_triggers_deps_refresh_for_deno_path_and_related_keys() {
        assert!(super::should_refresh_deps_on_setting_changed(
            ytb_core::yt::SETTING_DENO_PATH
        ));
        assert!(super::should_refresh_deps_on_setting_changed(
            ytb_core::yt::SETTING_YTDLP_PATH
        ));
        assert!(super::should_refresh_deps_on_setting_changed(
            ytb_core::mpv::SETTING_PLAYER_BACKEND
        ));
        assert!(!super::should_refresh_deps_on_setting_changed("ui.theme"));
        assert!(!super::should_refresh_deps_on_setting_changed(
            ytb_core::yt::SETTING_PO_TOKEN
        ));
    }
}
