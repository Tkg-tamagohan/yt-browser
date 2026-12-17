//! コアイベント処理（`handle_core_event`）および deep link 処理（`handle_open_url_item`）。

use std::collections::HashMap;
use std::sync::Arc;

use gpui::{Context, SharedString};
use ytb_core::deep_link::OpenUrlItem;
use ytb_core::model::{
    ChatEvent, ChatReset, ChatStatus, FeedNewItems, FeedReadUpdated, FeedStatus, LiveWaitStatus,
    PlayerEnded, PlayerState, SettingChanged,
};
use ytb_core::sponsor::SETTING_SHOW_SEGMENTS;
use ytb_core::util::setting_off_disabled;
use ytb_core::workflow;

use crate::components::toast::{ToastAction, ToastKind};
use crate::i18n::{sponsor_category_label, t, t_fmt, Language, SETTING_UI_LANGUAGE};
use crate::logic::deeplink::{parse_open_url, OpenTarget};
use crate::logic::feed::{player_navigate_on_play, SETTING_PLAYER_NAVIGATE_ON_PLAY};
use crate::logic::livewait::format_wait_status_toast;
use crate::logic::playback_error::{
    resolve_playback_error_notice, PlaybackErrorActionKind, PLAYBACK_ERROR_TOAST_DURATION,
};
use crate::logic::queue::should_emit_player_ended_toast;
use crate::logic::settings::{ui_confirm_unsaved_enabled, SETTING_UI_CONFIRM_UNSAVED};
use crate::logic::shortcuts::{shortcuts_enabled, SETTING_UI_SHORTCUTS};
use crate::theme::{
    Density, ThemeMode, UiFontFamily, SETTING_UI_DENSITY, SETTING_UI_FONT_FAMILY, SETTING_UI_THEME,
};

use super::{
    ChatOpenPanelEvent, NavTab, PlayerIdEvent, PlayerRestartedEvent, ShellView,
    SponsorSegmentsEvent, SponsorSkippedEvent,
};

/// イベントバッチの `player://state` 連続更新を順序厳守で畳み込む（`GPUI-OPT-13 第 1 段`）。
///
/// 同一 `instanceId` かつ同一 `videoId` であり、間に当該 `instanceId` の境界イベント
/// （`player://ended`・`player://closed`・`player://restarted`・`sponsor://segments`・
/// `sponsor://skipped`・`chat://open_panel` 等）やグローバル/未知イベントを一切跨がない
/// 連続更新のみ最新ペイロードへ畳み込む。
pub(super) fn coalesce_event_batch(
    batch: Vec<(String, serde_json::Value)>,
) -> Vec<(String, serde_json::Value)> {
    if batch.len() <= 1 {
        return batch;
    }
    let mut out: Vec<(String, serde_json::Value)> = Vec::with_capacity(batch.len());
    // instance_id -> (out 内インデックス, video_id)
    let mut active_state_slots: HashMap<u64, (usize, String)> = HashMap::new();

    for (event, payload) in batch {
        if event == "player://state" {
            let inst = payload.get("instanceId").and_then(|v| v.as_u64());
            let vid = payload.get("videoId").and_then(|v| v.as_str());
            if let (Some(inst_id), Some(video_id)) = (inst, vid) {
                if let Some((slot_idx, prev_vid)) = active_state_slots.get(&inst_id) {
                    if prev_vid == video_id {
                        out[*slot_idx] = (event, payload);
                        continue;
                    }
                }
                let idx = out.len();
                let video_id_owned = video_id.to_string();
                out.push((event, payload));
                active_state_slots.insert(inst_id, (idx, video_id_owned));
                continue;
            }
            // 不正ペイロードは畳み込まず境界扱いとする
            active_state_slots.clear();
            out.push((event, payload));
            continue;
        }

        // インスタンス固有の境界イベントは対象インスタンスの畳み込みスロットを無効化する。
        // インスタンスを特定できないイベント・グローバルイベントは全スロットを無効化する。
        if let Some(inst_id) = payload.get("instanceId").and_then(|v| v.as_u64()) {
            active_state_slots.remove(&inst_id);
        } else {
            active_state_slots.clear();
        }
        out.push((event, payload));
    }

    out
}

impl ShellView {
    // =========================================================================
    // コアイベント処理
    // =========================================================================

    /// 単一コアイベントを反映し、`ShellView::cx.notify()` が必要なら `true` を返す。
    pub(super) fn handle_core_event(
        &mut self,
        event: &str,
        payload: serde_json::Value,
        cx: &mut Context<Self>,
    ) -> bool {
        match event {
            "app://open_url" => {
                if let Ok(item) = serde_json::from_value::<OpenUrlItem>(payload) {
                    self.handle_open_url_item(item, cx);
                }
                false
            }
            "player://state" => {
                if let Ok(state) = serde_json::from_value::<PlayerState>(payload) {
                    return self.upsert_player_state(state, cx);
                }
                false
            }
            "player://ended" => {
                if let Ok(ev) = serde_json::from_value::<PlayerEnded>(payload) {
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
                    } else if should_emit_player_ended_toast(&ev, end_loop_mode) {
                        self.push_toast(
                            t_fmt(self.lang, "player.ended", &[("reason", &ev.reason)]),
                            ToastKind::Info,
                            cx,
                        );
                    }
                    // 動画終了・継続遷移とも mpv 側で A-B は解除される
                    self.ab_store.drop_instance(ev.instance_id);
                    let q_fx = self.queue_store.on_player_ended(&ev);
                    self.apply_queue_effects(q_fx, cx);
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
                    return true;
                }
                false
            }
            "player://closed" => {
                if let Ok(ev) = serde_json::from_value::<PlayerIdEvent>(payload) {
                    self.ab_store.drop_instance(ev.instance_id);
                    let q_fx = self.queue_store.on_player_closed(ev.instance_id);
                    self.apply_queue_effects(q_fx, cx);
                    self.cleanup_chat_panel(ev.instance_id, None, cx);
                    self.cards.remove(&ev.instance_id);
                    self.cancel_autoscroll(cx);
                    self.format_overrides.remove(&ev.instance_id);
                    self.sponsor_segments.remove(&ev.instance_id);
                    self.close_context_menu_if_source_card(ev.instance_id, cx);
                    self.close_play_dropdown_on_card_removed(ev.instance_id, cx);
                    self.prune_shortcut_selection();
                    self.refresh_resume_hint_now(cx);
                    return true;
                }
                false
            }
            "player://restarted" => {
                if let Ok(ev) = serde_json::from_value::<PlayerRestartedEvent>(payload) {
                    self.ab_store.drop_instance(ev.instance_id);
                    let id_str = ev.instance_id.to_string();
                    let msg = if let Some(attempt) = ev.attempt {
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
                }
                false
            }
            "livewait://changed" => {
                self.refresh_live_waits(cx);
                false
            }
            "library://playlists_changed" => {
                let changed = serde_json::from_value::<ytb_core::model::Playlist>(payload).ok();
                self.on_library_playlists_changed_event(changed, cx);
                false
            }
            "feed://new_items" => {
                if self.active_tab == NavTab::Feed {
                    if let Ok(ev) = serde_json::from_value::<FeedNewItems>(payload) {
                        let count_str = ev.count.to_string();
                        self.push_toast(
                            t_fmt(self.lang, "feed.newItems", &[("count", &count_str)]),
                            ToastKind::Info,
                            cx,
                        );
                        self.feed_load_items(cx);
                    }
                }
                false
            }
            "feed://status" => {
                if self.active_tab == NavTab::Feed {
                    if let Ok(ev) = serde_json::from_value::<FeedStatus>(payload) {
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
                }
                false
            }
            "feed://kind_updated" => {
                if self.active_tab == NavTab::Feed {
                    self.feed_load_items(cx);
                }
                false
            }
            "feed://read_updated" => {
                if self.active_tab == NavTab::Feed {
                    let _ = serde_json::from_value::<FeedReadUpdated>(payload);
                    self.feed_load_items(cx);
                }
                false
            }
            "livewait://status" => {
                if let Ok(ev) = serde_json::from_value::<LiveWaitStatus>(payload) {
                    let kind = match ev.level.as_str() {
                        "error" => ToastKind::Danger,
                        "warn" => ToastKind::Warn,
                        _ => ToastKind::Info,
                    };
                    let msg = format_wait_status_toast(self.lang, &ev.message);
                    self.push_toast(msg, kind, cx);
                }
                false
            }
            "sponsor://segments" => {
                if let Ok(ev) = serde_json::from_value::<SponsorSegmentsEvent>(payload) {
                    // player://state より先に届いた場合でも欠落させないよう独立マップへ保持する
                    self.sponsor_segments
                        .insert(ev.instance_id, (ev.video_id.clone(), ev.segments.clone()));
                    if let Some(entry) = self.cards.get(&ev.instance_id) {
                        if entry.state.video_id == ev.video_id {
                            entry.seek_bar.update(cx, |sb, cx| {
                                sb.set_segments(ev.segments, cx);
                            });
                        }
                    }
                }
                false
            }
            "sponsor://skipped" => {
                if let Ok(ev) = serde_json::from_value::<SponsorSkippedEvent>(payload) {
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
                }
                false
            }
            "chat://message" => {
                if let Ok(evs) = serde_json::from_value::<Vec<ChatEvent>>(payload) {
                    self.handle_chat_messages(evs, cx);
                }
                false
            }
            "chat://status" => {
                if let Ok(st) = serde_json::from_value::<ChatStatus>(payload) {
                    self.handle_chat_status(st, cx);
                }
                false
            }
            "chat://reset" => {
                if let Ok(rst) = serde_json::from_value::<ChatReset>(payload) {
                    self.handle_chat_reset(rst, cx);
                }
                false
            }
            "chat://open_panel" => {
                if let Ok(ev) = serde_json::from_value::<ChatOpenPanelEvent>(payload) {
                    self.handle_chat_open_panel(ev.instance_id, ev.video_id, cx);
                }
                false
            }
            "settings://changed" => {
                if let Ok(ev) = serde_json::from_value::<SettingChanged>(payload) {
                    if ev.key == SETTING_SHOW_SEGMENTS {
                        self.sponsor_show_segments_req =
                            self.sponsor_show_segments_req.wrapping_add(1);
                        self.apply_sponsor_show_segments(setting_off_disabled(Some(ev.value)), cx);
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
                        self.custom_quality_format =
                            (!trimmed.is_empty()).then(|| trimmed.to_string());
                        return true;
                    } else if ev.key == ytb_core::yt::SETTING_QUALITY_FORMAT {
                        if let Some(cf) = crate::logic::format::resolve_saved_custom_quality(
                            None,
                            Some(&ev.value),
                        ) {
                            self.custom_quality_req = self.custom_quality_req.wrapping_add(1);
                            self.custom_quality_format = Some(cf);
                            return true;
                        }
                    } else if ev.key == ytb_core::yt::SETTING_YTDLP_PATH {
                        self.refresh_deps_status(cx);
                        self.refresh_ytdlp_status(cx);
                    }
                }
                false
            }
            _ => false,
        }
    }

    // =========================================================================
    // deep link 処理
    // =========================================================================

    pub(super) fn handle_open_url_item(&mut self, item: OpenUrlItem, cx: &mut Context<Self>) {
        if !self.deeplink_dedup.accept(item.seq) {
            return;
        }
        match parse_open_url(&item.url) {
            Some(OpenTarget::Video {
                video_id,
                start_sec,
            }) => {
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
                            if view.navigate_on_play {
                                view.switch_tab_respecting_unsaved(NavTab::Play, cx);
                            }
                            view.push_toast(
                                t_fmt(view.lang, "deeplink.playing", &[("videoId", &vid_for_msg)]),
                                ToastKind::Info,
                                cx,
                            );
                        }
                        Ok(Err(e)) => {
                            view.push_play_error_toast(&e, "deeplink.failed", cx);
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "deeplink.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    });
                })
                .detach();
            }
            Some(OpenTarget::Playlist { url }) => {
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
                            if let Ok(val) = serde_json::to_value(&pl) {
                                event_sink.emit_json("library://playlists_changed", val);
                            }
                            Ok::<_, workflow::WorkflowError>(pl)
                        })
                        .await;
                    let _ = this.update(cx, |view, cx| match res {
                        Ok(Ok(pl)) => {
                            let count_s = pl.item_count.to_string();
                            view.push_toast(
                                t_fmt(
                                    view.lang,
                                    "deeplink.imported",
                                    &[("name", &pl.name), ("count", &count_s)],
                                ),
                                ToastKind::Success,
                                cx,
                            );
                            view.switch_tab_respecting_unsaved(NavTab::Library, cx);
                        }
                        Ok(Err(e)) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "deeplink.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            view.push_toast(
                                t_fmt(view.lang, "deeplink.failed", &[("message", &msg)]),
                                ToastKind::Danger,
                                cx,
                            );
                        }
                    });
                })
                .detach();
            }
            Some(target @ (OpenTarget::Queue { .. } | OpenTarget::PlaylistAdd { .. })) => {
                if self.queue_init_done {
                    self.dispatch_queue_or_playlist_add(target, cx);
                } else {
                    self.pending_queue_deeplinks.push(target);
                }
            }
            None => {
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
    use serde_json::json;

    use super::coalesce_event_batch;

    fn state_ev(instance_id: u32, video_id: &str, position: f64) -> (String, serde_json::Value) {
        (
            "player://state".to_string(),
            json!({
                "instanceId": instance_id,
                "videoId": video_id,
                "position": position,
            }),
        )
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
        assert_eq!(out[0].1["instanceId"], 1);
        assert_eq!(out[0].1["position"], 1.5);
        assert_eq!(out[1].1["instanceId"], 2);
        assert_eq!(out[1].1["position"], 5.5);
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
        assert_eq!(out[0].1["videoId"], "vidA");
        assert_eq!(out[0].1["position"], 10.25);
        assert_eq!(out[1].1["videoId"], "vidB");
        assert_eq!(out[1].1["position"], 0.25);

        // 2) player://ended を跨ぐ同一動画の state は畳み込まない
        let ended_batch = vec![
            state_ev(1, "vidA", 99.0),
            (
                "player://ended".to_string(),
                json!({ "instanceId": 1, "videoId": "vidA", "closed": false }),
            ),
            state_ev(1, "vidA", 0.0),
        ];
        let out = coalesce_event_batch(ended_batch);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].0, "player://state");
        assert_eq!(out[1].0, "player://ended");
        assert_eq!(out[2].0, "player://state");

        // 3) player://closed を跨ぐ場合も畳み込まない
        let closed_batch = vec![
            state_ev(1, "vidA", 12.0),
            ("player://closed".to_string(), json!({ "instanceId": 1 })),
            state_ev(1, "vidA", 0.0),
        ];
        assert_eq!(coalesce_event_batch(closed_batch).len(), 3);

        // 4) sponsor://segments を跨ぐ場合も畳み込まない（他インスタンスには影響しない）
        let sponsor_batch = vec![
            state_ev(1, "vidA", 1.0),
            state_ev(2, "vidB", 2.0),
            (
                "sponsor://segments".to_string(),
                json!({ "instanceId": 1, "videoId": "vidA", "segments": [] }),
            ),
            state_ev(1, "vidA", 1.5),
            state_ev(2, "vidB", 2.5),
        ];
        let out = coalesce_event_batch(sponsor_batch);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].1["instanceId"], 1);
        assert_eq!(out[0].1["position"], 1.0);
        assert_eq!(out[1].1["instanceId"], 2);
        assert_eq!(out[1].1["position"], 2.5);
        assert_eq!(out[2].0, "sponsor://segments");
        assert_eq!(out[3].1["instanceId"], 1);
        assert_eq!(out[3].1["position"], 1.5);

        // 5) グローバルイベント（settings://changed 等）を跨ぐ場合は全インスタンスで畳み込まない
        let global_batch = vec![
            state_ev(1, "vidA", 1.0),
            (
                "settings://changed".to_string(),
                json!({ "key": "sponsor.show_segments", "value": "false" }),
            ),
            state_ev(1, "vidA", 1.5),
        ];
        assert_eq!(coalesce_event_batch(global_batch).len(), 3);
    }
}
