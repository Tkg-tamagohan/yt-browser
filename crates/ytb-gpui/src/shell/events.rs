//! コアイベント処理（`handle_core_event`）および deep link 処理（`handle_open_url_item`）。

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

impl ShellView {
    // =========================================================================
    // コアイベント処理
    // =========================================================================

    pub(super) fn handle_core_event(
        &mut self,
        event: &str,
        payload: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        match event {
            "app://open_url" => {
                if let Ok(item) = serde_json::from_value::<OpenUrlItem>(payload) {
                    self.handle_open_url_item(item, cx);
                }
            }
            "player://state" => {
                if let Ok(state) = serde_json::from_value::<PlayerState>(payload) {
                    self.upsert_player_state(state, cx);
                    cx.notify();
                }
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
                    cx.notify();
                }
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
                    cx.notify();
                }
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
            }
            "livewait://changed" => {
                self.refresh_live_waits(cx);
            }
            "library://playlists_changed" => {
                let changed = serde_json::from_value::<ytb_core::model::Playlist>(payload).ok();
                self.on_library_playlists_changed_event(changed, cx);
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
            }
            "feed://kind_updated" => {
                if self.active_tab == NavTab::Feed {
                    self.feed_load_items(cx);
                }
            }
            "feed://read_updated" => {
                if self.active_tab == NavTab::Feed {
                    let _ = serde_json::from_value::<FeedReadUpdated>(payload);
                    self.feed_load_items(cx);
                }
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
            }
            "chat://message" => {
                if let Ok(evs) = serde_json::from_value::<Vec<ChatEvent>>(payload) {
                    self.handle_chat_messages(evs, cx);
                }
            }
            "chat://status" => {
                if let Ok(st) = serde_json::from_value::<ChatStatus>(payload) {
                    self.handle_chat_status(st, cx);
                }
            }
            "chat://reset" => {
                if let Ok(rst) = serde_json::from_value::<ChatReset>(payload) {
                    self.handle_chat_reset(rst, cx);
                }
            }
            "chat://open_panel" => {
                if let Ok(ev) = serde_json::from_value::<ChatOpenPanelEvent>(payload) {
                    self.handle_chat_open_panel(ev.instance_id, ev.video_id, cx);
                }
            }
            "settings://changed" => {
                if let Ok(ev) = serde_json::from_value::<SettingChanged>(payload) {
                    if ev.key == SETTING_SHOW_SEGMENTS {
                        self.sponsor_show_segments_req =
                            self.sponsor_show_segments_req.wrapping_add(1);
                        self.apply_sponsor_show_segments(setting_off_disabled(Some(ev.value)), cx);
                    } else if ev.key == SETTING_UI_SHORTCUTS {
                        self.shortcuts_event_seen = true;
                        self.shortcuts_req = self.shortcuts_req.wrapping_add(1);
                        self.shortcuts_enabled = shortcuts_enabled(Some(&ev.value));
                        if !self.shortcuts_enabled {
                            self.shortcut_selected = None;
                        }
                        cx.notify();
                    } else if ev.key == SETTING_PLAYER_NAVIGATE_ON_PLAY {
                        self.navigate_on_play_event_seen = true;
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
                        cx.notify();
                    } else if ev.key == ytb_core::yt::SETTING_QUALITY_CUSTOM_FORMAT {
                        self.custom_quality_event_seen = true;
                        self.custom_quality_req = self.custom_quality_req.wrapping_add(1);
                        let trimmed = ev.value.trim();
                        self.custom_quality_format =
                            (!trimmed.is_empty()).then(|| trimmed.to_string());
                        cx.notify();
                    } else if ev.key == ytb_core::yt::SETTING_QUALITY_FORMAT {
                        if let Some(cf) = crate::logic::format::resolve_saved_custom_quality(
                            None,
                            Some(&ev.value),
                        ) {
                            self.custom_quality_event_seen = true;
                            self.custom_quality_req = self.custom_quality_req.wrapping_add(1);
                            self.custom_quality_format = Some(cf);
                            cx.notify();
                        }
                    } else if ev.key == ytb_core::yt::SETTING_YTDLP_PATH {
                        self.refresh_deps_status(cx);
                        self.refresh_ytdlp_status(cx);
                    }
                }
            }
            _ => {}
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
