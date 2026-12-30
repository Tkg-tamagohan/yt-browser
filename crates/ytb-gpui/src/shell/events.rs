//! コアイベント処理（`handle_core_event`）および deep link 処理（`handle_open_url_item`）。

use std::collections::HashMap;
use std::sync::Arc;

use gpui::{Context, SharedString};
use ytb_core::deep_link::OpenUrlItem;
use ytb_core::ports::{emit_event, AppEvent, PlayerWindowAction};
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

/// イベントバッチの `AppEvent::PlayerState` 連続更新を順序厳守で畳み込む（`GPUI-OPT-13` / `GPUI-NEW-03` / `CORE-OPT-10`）。
///
/// `ports.rs` の全 21 バリアントを網羅分類し、同一 `instance_id` かつ同一 `video_id` であり、
/// 間に当該 `instance_id` の境界イベント 8 種（`PlayerEnded`・`PlayerClosed`・
/// `PlayerRestarted`・`PlayerMediaAction`・`PlayerWindowAction`・`ChatOpenPanel`・
/// `SponsorSegments`・`SponsorSkipped`）やグローバル境界イベント 3 種（`OpenUrl`・
/// `SettingsChanged`・`ChatReset`）を跨がない連続更新のみ最新ペイロードへ畳み込む。
/// 非境界イベント 9 種（`LiveWaitChanged`・`LiveWaitStatus`・`LibraryPlaylistsChanged`・
/// `FeedNewItems`・`FeedStatus`・`FeedKindUpdated`・`FeedReadUpdated`・`ChatMessage`・
/// `ChatStatus`）はスロットを無効化せず、順序のみ保持して通過させる。
pub(super) fn coalesce_event_batch(batch: Vec<Arc<AppEvent>>) -> Vec<Arc<AppEvent>> {
    if batch.len() <= 1 {
        return batch;
    }
    let mut out: Vec<Arc<AppEvent>> = Vec::with_capacity(batch.len());
    // instance_id -> out 内インデックス（対象要素は必ず AppEvent::PlayerState）
    let mut active_state_slots: HashMap<u32, usize> = HashMap::new();

    for ev in batch {
        match ev.as_ref() {
            AppEvent::PlayerState(st) => {
                if let Some(&slot_idx) = active_state_slots.get(&st.instance_id) {
                    if let AppEvent::PlayerState(prev) = out[slot_idx].as_ref() {
                        if prev.video_id.as_str() == st.video_id.as_str() {
                            out[slot_idx] = ev;
                            continue;
                        }
                    }
                }
                let idx = out.len();
                let inst_id = st.instance_id;
                out.push(ev);
                active_state_slots.insert(inst_id, idx);
            }
            AppEvent::PlayerEnded(e) => {
                active_state_slots.remove(&e.instance_id);
                out.push(ev);
            }
            AppEvent::PlayerClosed { instance_id }
            | AppEvent::PlayerRestarted { instance_id, .. }
            | AppEvent::PlayerMediaAction { instance_id, .. }
            | AppEvent::PlayerWindowAction { instance_id, .. }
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
            // グローバル境界イベント 3 種は全スロットを無効化する
            AppEvent::OpenUrl(_) | AppEvent::SettingsChanged(_) | AppEvent::ChatReset(_) => {
                active_state_slots.clear();
                out.push(ev);
            }
            // 非境界イベント 9 種は PlayerState 畳み込みスロットを無効化しない
            AppEvent::LiveWaitChanged(_)
            | AppEvent::LiveWaitStatus(_)
            | AppEvent::LibraryPlaylistsChanged(_)
            | AppEvent::FeedNewItems(_)
            | AppEvent::FeedStatus(_)
            | AppEvent::FeedKindUpdated(_)
            | AppEvent::FeedReadUpdated(_)
            | AppEvent::ChatMessage(_)
            | AppEvent::ChatStatus(_) => {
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
                    self.overlay_meta_sync.remove(ev.instance_id);
                    self.overlay_meta_pending.remove(&ev.instance_id);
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
                self.overlay_meta_sync.remove(instance_id);
                self.overlay_meta_pending.remove(&instance_id);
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
                self.overlay_meta_sync.remove(*instance_id);
                self.overlay_meta_pending.remove(instance_id);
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
                } else {
                    self.feed.invalidate_snapshot_cache();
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
                } else {
                    self.feed.invalidate_snapshot_cache();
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
                } else {
                    self.feed.invalidate_snapshot_cache();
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
                let matched = if let Some(entry) = self.cards.get(&ev.instance_id) {
                    if entry.state.video_id == ev.video_id {
                        if let Some(sb) = &entry.seek_bar {
                            sb.update(cx, |sb, cx| {
                                sb.set_segments(segments, cx);
                            });
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if matched {
                    self.sync_overlay_meta_for_instance(ev.instance_id, cx);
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
            AppEvent::PlayerWindowAction {
                instance_id,
                action,
            } => {
                match action {
                    PlayerWindowAction::Screenshot => {
                        if self.cards.contains_key(instance_id) {
                            self.take_screenshot(*instance_id, cx);
                        }
                    }
                    PlayerWindowAction::SetQuality { format } => {
                        if self.cards.contains_key(instance_id) {
                            if let Some(normalized) =
                                super::player::normalize_overlay_quality_format(format)
                            {
                                self.send_player_action(
                                    *instance_id,
                                    ytb_core::model::PlayerAction::Quality { format: normalized },
                                    cx,
                                );
                            }
                        }
                    }
                    PlayerWindowAction::CycleLoop => {
                        if self.cards.contains_key(instance_id) {
                            self.cycle_player_loop(*instance_id, cx);
                        }
                    }
                    PlayerWindowAction::CopyLink => {
                        if self.cards.contains_key(instance_id) {
                            self.copy_player_link(*instance_id, cx);
                        }
                    }
                    PlayerWindowAction::AddBookmark => {
                        if let Some(entry) = self.cards.get(instance_id) {
                            let vid = entry.state.video_id.clone();
                            if let Some(position) =
                                crate::logic::player::resolve_bookmark_position_for_card(
                                    Some(&entry.state),
                                    &vid,
                                )
                            {
                                self.add_bookmark(vid, position, cx);
                            }
                        }
                    }
                    PlayerWindowAction::ChatPopout => {
                        let vid = self
                            .cards
                            .get(instance_id)
                            .map(|entry| entry.state.video_id.clone());
                        if let Some(vid) = vid {
                            self.open_chat_popup(*instance_id, vid, cx);
                        }
                    }
                }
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
                    self.sync_overlay_meta_for_active_cards(None, cx);
                    return true;
                } else if ev.key == ytb_core::yt::SETTING_QUALITY_FORMAT {
                    if let Some(cf) =
                        crate::logic::format::resolve_saved_custom_quality(None, Some(&ev.value))
                    {
                        self.custom_quality_req = self.custom_quality_req.wrapping_add(1);
                        self.custom_quality_format = Some(cf);
                        self.sync_overlay_meta_for_active_cards(None, cx);
                        return true;
                    }
                } else if ev.key == ytb_core::feed::SETTING_FEED_SHOW_SHORTS {
                    self.feed.on_feed_show_shorts_changed(
                        ytb_core::feed::feed_show_shorts_enabled(Some(ev.value.clone())),
                    );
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

    use ytb_core::model::{
        ChatReset, ChatStatus, FeedNewItems, FeedReadUpdated, FeedStatus, LiveWaitChanged,
        LiveWaitStatus, OpenUrlItem, PlayStatus, PlayerEnded, PlayerState, SegmentsPayload,
        SettingChanged, SkippedPayload,
    };
    use ytb_core::ports::{AppEvent, MediaTransportAction};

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
            backend: ytb_core::model::PlayerBackend::YtbPlayer,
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

    /// EV-COAL-01: 空バッチと単一要素バッチはそのまま素通しされること。
    #[test]
    fn ev_coal_01_empty_and_single_batch_passthrough() {
        assert!(coalesce_event_batch(Vec::new()).is_empty());

        let single = state_ev(1, "vidA", 3.5);
        let single_clone = Arc::clone(&single);
        let out = coalesce_event_batch(vec![single]);
        assert_eq!(out.len(), 1);
        assert!(Arc::ptr_eq(&out[0], &single_clone));
    }

    /// EV-COAL-02: 非境界イベント 9 種はどのインスタンスの畳み込みスロットも無効化しないこと。
    #[test]
    fn ev_coal_02_non_boundary_events_preserve_coalescing_for_all_9_variants() {
        let non_boundaries: Vec<(&str, Arc<AppEvent>)> = vec![
            (
                "livewait://changed",
                Arc::new(AppEvent::LiveWaitChanged(LiveWaitChanged {
                    video_id: Some("vidA".to_string()),
                })),
            ),
            (
                "livewait://status",
                Arc::new(AppEvent::LiveWaitStatus(LiveWaitStatus {
                    video_id: Some("vidA".to_string()),
                    level: "info".to_string(),
                    message: "waiting".to_string(),
                })),
            ),
            (
                "library://playlists_changed",
                Arc::new(AppEvent::LibraryPlaylistsChanged(None)),
            ),
            (
                "feed://new_items",
                Arc::new(AppEvent::FeedNewItems(FeedNewItems { count: 2 })),
            ),
            (
                "feed://status",
                Arc::new(AppEvent::FeedStatus(FeedStatus {
                    channel_id: None,
                    level: "info".to_string(),
                    message: "ok".to_string(),
                })),
            ),
            (
                "feed://kind_updated",
                Arc::new(AppEvent::FeedKindUpdated(FeedNewItems { count: 1 })),
            ),
            (
                "feed://read_updated",
                Arc::new(AppEvent::FeedReadUpdated(FeedReadUpdated { count: 1 })),
            ),
            (
                "chat://message",
                Arc::new(AppEvent::ChatMessage(Vec::new())),
            ),
            (
                "chat://status",
                Arc::new(AppEvent::ChatStatus(ChatStatus {
                    video_id: Some("vidA".to_string()),
                    level: "info".to_string(),
                    message: "connected".to_string(),
                })),
            ),
        ];
        assert_eq!(non_boundaries.len(), 9);

        for (expected_name, ev) in non_boundaries {
            let s1_old = state_ev(1, "vidA", 1.0);
            let s2_old = state_ev(2, "vidB", 2.0);
            let s1_new = state_ev(1, "vidA", 1.5);
            let s2_new = state_ev(2, "vidB", 2.5);
            let out = coalesce_event_batch(vec![
                s1_old,
                s2_old,
                Arc::clone(&ev),
                Arc::clone(&s1_new),
                Arc::clone(&s2_new),
            ]);
            assert_eq!(out.len(), 3, "non-boundary {expected_name}");
            assert!(Arc::ptr_eq(&out[0], &s1_new), "{expected_name}");
            assert_eq!(as_state(&out[0]).position, 1.5, "{expected_name}");
            assert!(Arc::ptr_eq(&out[1], &s2_new), "{expected_name}");
            assert_eq!(as_state(&out[1]).position, 2.5, "{expected_name}");
            assert_eq!(out[2].event_name(), expected_name);
            assert!(Arc::ptr_eq(&out[2], &ev), "{expected_name}");
        }
    }

    /// EV-COAL-03: インスタンス境界イベント 7 種は対象インスタンスのみ無効化し他インスタンスを維持すること。
    #[test]
    fn ev_coal_03_instance_boundary_events_isolate_target_instance_for_all_7_variants() {
        let boundaries: Vec<(&str, Arc<AppEvent>)> = vec![
            (
                "player://ended",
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
            ),
            (
                "player://closed",
                Arc::new(AppEvent::PlayerClosed { instance_id: 1 }),
            ),
            (
                "player://restarted",
                Arc::new(AppEvent::PlayerRestarted {
                    instance_id: 1,
                    video_id: "vidA".to_string(),
                    attempt: Some(1),
                }),
            ),
            (
                "player://media_action",
                Arc::new(AppEvent::PlayerMediaAction {
                    instance_id: 1,
                    action: MediaTransportAction::Next,
                }),
            ),
            (
                "chat://open_panel",
                Arc::new(AppEvent::ChatOpenPanel {
                    instance_id: 1,
                    video_id: "vidA".to_string(),
                }),
            ),
            (
                "sponsor://segments",
                Arc::new(AppEvent::SponsorSegments(SegmentsPayload {
                    instance_id: 1,
                    video_id: "vidA".to_string(),
                    segments: Vec::new(),
                })),
            ),
            (
                "sponsor://skipped",
                Arc::new(AppEvent::SponsorSkipped(SkippedPayload {
                    instance_id: 1,
                    video_id: "vidA".to_string(),
                    category: "sponsor".to_string(),
                    segment: [10.0, 20.0],
                    action: "skip",
                })),
            ),
        ];
        assert_eq!(boundaries.len(), 7);

        for (expected_name, boundary) in boundaries {
            let s1_old = state_ev(1, "vidA", 1.0);
            let s2_old = state_ev(2, "vidB", 2.0);
            let s1_new = state_ev(1, "vidA", 1.5);
            let s2_new = state_ev(2, "vidB", 2.5);
            let out = coalesce_event_batch(vec![
                Arc::clone(&s1_old),
                s2_old,
                Arc::clone(&boundary),
                Arc::clone(&s1_new),
                Arc::clone(&s2_new),
            ]);
            assert_eq!(out.len(), 4, "instance boundary {expected_name}");
            assert!(Arc::ptr_eq(&out[0], &s1_old), "{expected_name}");
            assert_eq!(as_state(&out[0]).position, 1.0, "{expected_name}");
            assert!(Arc::ptr_eq(&out[1], &s2_new), "{expected_name}");
            assert_eq!(as_state(&out[1]).position, 2.5, "{expected_name}");
            assert_eq!(out[2].event_name(), expected_name);
            assert!(Arc::ptr_eq(&out[2], &boundary), "{expected_name}");
            assert!(Arc::ptr_eq(&out[3], &s1_new), "{expected_name}");
            assert_eq!(as_state(&out[3]).position, 1.5, "{expected_name}");
        }
    }

    /// EV-COAL-04: グローバル境界イベント 3 種は全インスタンスの畳み込みスロットを無効化すること。
    #[test]
    fn ev_coal_04_global_boundary_events_block_all_instances_for_all_3_variants() {
        let globals: Vec<(&str, Arc<AppEvent>)> = vec![
            (
                "app://open_url",
                Arc::new(AppEvent::OpenUrl(OpenUrlItem {
                    seq: 1,
                    url: "ytb://watch?v=vidA".to_string(),
                })),
            ),
            (
                "settings://changed",
                Arc::new(AppEvent::SettingsChanged(SettingChanged {
                    key: "sponsor.show_segments".to_string(),
                    value: "false".to_string(),
                })),
            ),
            (
                "chat://reset",
                Arc::new(AppEvent::ChatReset(ChatReset {
                    video_id: "vidA".to_string(),
                })),
            ),
        ];
        assert_eq!(globals.len(), 3);

        for (expected_name, boundary) in globals {
            let s1_old = state_ev(1, "vidA", 1.0);
            let s2_old = state_ev(2, "vidB", 2.0);
            let s1_new = state_ev(1, "vidA", 1.5);
            let s2_new = state_ev(2, "vidB", 2.5);
            let out = coalesce_event_batch(vec![
                Arc::clone(&s1_old),
                Arc::clone(&s2_old),
                Arc::clone(&boundary),
                Arc::clone(&s1_new),
                Arc::clone(&s2_new),
            ]);
            assert_eq!(out.len(), 5, "global boundary {expected_name}");
            assert!(Arc::ptr_eq(&out[0], &s1_old), "{expected_name}");
            assert!(Arc::ptr_eq(&out[1], &s2_old), "{expected_name}");
            assert_eq!(out[2].event_name(), expected_name);
            assert!(Arc::ptr_eq(&out[2], &boundary), "{expected_name}");
            assert!(Arc::ptr_eq(&out[3], &s1_new), "{expected_name}");
            assert!(Arc::ptr_eq(&out[4], &s2_new), "{expected_name}");
        }
    }

    /// EV-COAL-05: 同一インスタンスで `A -> B -> A` と動画 ID が遷移した場合に全遷移を保持すること。
    #[test]
    fn ev_coal_05_video_id_transitions_and_aba_preserved() {
        let a1_old = state_ev(1, "vidA", 1.0);
        let a1_new = state_ev(1, "vidA", 1.5);
        let b_old = state_ev(1, "vidB", 0.0);
        let b_new = state_ev(1, "vidB", 0.5);
        let a2_old = state_ev(1, "vidA", 2.0);
        let a2_new = state_ev(1, "vidA", 2.5);

        let out = coalesce_event_batch(vec![
            a1_old,
            Arc::clone(&a1_new),
            b_old,
            Arc::clone(&b_new),
            a2_old,
            Arc::clone(&a2_new),
        ]);
        assert_eq!(out.len(), 3);
        assert!(Arc::ptr_eq(&out[0], &a1_new));
        assert_eq!(as_state(&out[0]).video_id, "vidA");
        assert_eq!(as_state(&out[0]).position, 1.5);
        assert!(Arc::ptr_eq(&out[1], &b_new));
        assert_eq!(as_state(&out[1]).video_id, "vidB");
        assert_eq!(as_state(&out[1]).position, 0.5);
        assert!(Arc::ptr_eq(&out[2], &a2_new));
        assert_eq!(as_state(&out[2]).video_id, "vidA");
        assert_eq!(as_state(&out[2]).position, 2.5);
    }

    /// EV-COAL-06: 非境界・インスタンス境界・グローバル境界の混在バッチでスロット再利用と順序が厳守されること。
    #[test]
    fn ev_coal_06_mixed_batch_preserves_order_and_arc_identity() {
        let s1_a = state_ev(1, "vidA", 1.0);
        let s2_b = state_ev(2, "vidB", 10.0);
        let chat_msg = Arc::new(AppEvent::ChatMessage(Vec::new()));
        let s1_b = state_ev(1, "vidA", 2.0);
        let media_act = Arc::new(AppEvent::PlayerMediaAction {
            instance_id: 1,
            action: MediaTransportAction::Previous,
        });
        let s1_c = state_ev(1, "vidA", 3.0);
        let feed_new = Arc::new(AppEvent::FeedNewItems(FeedNewItems { count: 3 }));
        let s2_c = state_ev(2, "vidB", 11.0);
        let reset = Arc::new(AppEvent::ChatReset(ChatReset {
            video_id: "vidB".to_string(),
        }));
        let s1_d = state_ev(1, "vidA", 4.0);
        let s2_d = state_ev(2, "vidB", 12.0);

        let out = coalesce_event_batch(vec![
            s1_a,
            s2_b,
            Arc::clone(&chat_msg),
            Arc::clone(&s1_b),
            Arc::clone(&media_act),
            Arc::clone(&s1_c),
            Arc::clone(&feed_new),
            Arc::clone(&s2_c),
            Arc::clone(&reset),
            Arc::clone(&s1_d),
            Arc::clone(&s2_d),
        ]);

        assert_eq!(out.len(), 9);
        assert!(Arc::ptr_eq(&out[0], &s1_b));
        assert!(Arc::ptr_eq(&out[1], &s2_c));
        assert!(Arc::ptr_eq(&out[2], &chat_msg));
        assert!(Arc::ptr_eq(&out[3], &media_act));
        assert!(Arc::ptr_eq(&out[4], &s1_c));
        assert!(Arc::ptr_eq(&out[5], &feed_new));
        assert!(Arc::ptr_eq(&out[6], &reset));
        assert!(Arc::ptr_eq(&out[7], &s1_d));
        assert!(Arc::ptr_eq(&out[8], &s2_d));
    }

    /// P1-EV-01: `PlayerWindowAction` が対象インスタンスの連続 `PlayerState` 更新境界になること。
    #[test]
    fn p1_ev_01_player_window_action_splits_same_instance_only() {
        let s1_a = state_ev(1, "vidA", 1.0);
        let s2_a = state_ev(2, "vidB", 10.0);
        let shot = Arc::new(AppEvent::PlayerWindowAction {
            instance_id: 1,
            action: ytb_core::ports::PlayerWindowAction::Screenshot,
        });
        let s1_b = state_ev(1, "vidA", 2.0);
        let s2_b = state_ev(2, "vidB", 11.0);

        let out = coalesce_event_batch(vec![
            Arc::clone(&s1_a),
            s2_a,
            Arc::clone(&shot),
            Arc::clone(&s1_b),
            Arc::clone(&s2_b),
        ]);
        assert_eq!(out.len(), 4);
        assert!(Arc::ptr_eq(&out[0], &s1_a));
        assert!(Arc::ptr_eq(&out[1], &s2_b));
        assert!(Arc::ptr_eq(&out[2], &shot));
        assert!(Arc::ptr_eq(&out[3], &s1_b));
    }
}
