//! 再生画面 `/`・プレイヤーカード管理（状態同期・レジュームヒント・再生開始・エラー通知）。

mod actions;
mod render_card;
mod render_tab;

use std::sync::Arc;
use std::time::Duration;

use gpui::{AppContext, Context, SharedString};
use ytb_core::model::{parse_start_seconds, MediaId, PlayerAction, PlayerState};
use ytb_core::workflow;

use crate::components::related_panel::RelatedPanelState;
use crate::components::seek_bar::{SeekBar, SeekBarEvent};
use crate::components::toast::{ToastAction, ToastKind};
use crate::i18n::{t, t_fmt};
use crate::logic::format::fmt_duration;
use crate::logic::playback_error::PLAYBACK_ERROR_TOAST_DURATION;
use crate::logic::player::{
    player_card_display_changed, player_state_unchanged, resolve_media_panel_guards,
};
use crate::logic::queue::apply_player_media_title_to_queue;
use crate::logic::shell_notify::{should_notify_shell_on_player_state, PlayerStateNotifyInput};

use super::{NavTab, PlayerCardEntry, ShellView};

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
            if workflow::parse_video_id(&query).ok().as_deref() != Some(hint.video_id.as_str()) {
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
        let Some(video_id) = workflow::parse_video_id(&query).ok() else {
            self.resume_hint = None;
            cx.notify();
            return;
        };
        if MediaId::parse(&video_id).is_some_and(|m| m.is_live_id()) {
            self.resume_hint = None;
            cx.notify();
            return;
        }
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
        let query_video_id = workflow::parse_video_id(&query).ok();
        let is_live_id = query_video_id
            .as_deref()
            .and_then(MediaId::parse)
            .is_some_and(|m| m.is_live_id());
        let resume_pos_if_applied =
            if resume && !is_live_id && parse_start_seconds(&query).is_none() {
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
    ///   `NavTab::Play` 時もカード表示項目（動画 ID・一時停止・タイトル等、再生位置は `SeekBar` 側）が
    ///   不変なら `false` を返し `SeekBar` 側のみ更新する。毎ティックの `sponsor_segments` クローンも行わない。
    pub(super) fn upsert_player_state(
        &mut self,
        state: PlayerState,
        cx: &mut Context<Self>,
    ) -> bool {
        let instance_id = state.instance_id;
        let video_id = state.video_id.clone();
        let theme = self.theme;
        let show_segments = self.sponsor_show_segments;
        let active_tab = self.active_tab.to_shell_tab();
        let on_play_tab = self.active_tab == NavTab::Play;

        let mut need_channel_fetch = false;
        let mut need_desc_fetch = false;
        let mut need_related_prune = false;
        let mut prev_video_for_chat: Option<String> = None;
        let panel_guards = resolve_media_panel_guards(&video_id);
        let need_channel_lookup = panel_guards.channel_lookup;
        let supports_desc_resolve = panel_guards.desc_resolve;
        let supports_related_resolve = panel_guards.related_resolve;

        let (is_new_card, display_changed) = if let Some(entry) = self.cards.get_mut(&instance_id) {
            if player_state_unchanged(&entry.state, &state) {
                let had_panel = self.chat_panels.contains_key(&instance_id);
                self.reconcile_chat_panel_on_player_state(instance_id, None, &video_id, cx);
                let panel_changed = had_panel != self.chat_panels.contains_key(&instance_id);
                return should_notify_shell_on_player_state(PlayerStateNotifyInput {
                    active_tab,
                    queue_surface: self.queue_panel_surface(),
                    is_new_card: false,
                    state_unchanged: true,
                    display_changed: false,
                    chat_panel_changed: panel_changed,
                    queue_title_changed: false,
                });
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
                need_channel_fetch = need_channel_lookup;
            }
            if entry.desc_open && entry.desc_video_id != video_id {
                if supports_desc_resolve {
                    need_desc_fetch = true;
                } else {
                    entry.desc_req = entry.desc_req.saturating_add(1);
                    entry.desc_loading = false;
                    entry.desc_text = None;
                    entry.desc_parsed = None;
                    entry.desc_error = None;
                    entry.desc_video_id = video_id.clone();
                }
            }
            if video_changed && entry.related.open && !supports_related_resolve {
                entry.related.generation = entry.related.generation.wrapping_add(1);
                entry.related.loading = false;
                entry.related.items.clear();
                entry.related.prefetch_guard.clear();
                need_related_prune = true;
            }
            (false, display_changed)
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

            let is_mpv = state.backend == ytb_core::model::PlayerBackend::Mpv;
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
            need_channel_fetch = need_channel_lookup;
            if is_mpv && !self.audio_devices_loaded && !self.audio_devices_loading {
                self.refresh_audio_devices(cx);
            }
            (true, true)
        };

        let had_panel = self.chat_panels.contains_key(&instance_id);
        self.reconcile_chat_panel_on_player_state(
            instance_id,
            prev_video_for_chat.as_deref(),
            &video_id,
            cx,
        );
        let chat_panel_changed = had_panel != self.chat_panels.contains_key(&instance_id);
        if prev_video_for_chat.is_some() {
            self.close_play_dropdown_for_instance(instance_id, cx);
        }
        if need_related_prune {
            self.close_context_menu_if_source_card(instance_id, cx);
            self.prune_shortcut_selection();
        }

        if need_channel_fetch {
            self.fetch_playing_channel(instance_id, video_id.clone(), cx);
        }
        if need_desc_fetch {
            self.fetch_description_for_card(instance_id, video_id, cx);
        }

        // フォールバック表示のキュー項目を、再生で届いた実タイトルで補完する（仕様決定 BD）
        let queue_surface = self.queue_panel_surface();
        let mut queue_title_changed = false;
        let q_fx = if let Some(entry) = self.cards.get(&instance_id) {
            let (q_fx, queue_panel_title_updated) = apply_player_media_title_to_queue(
                &mut self.queue_store,
                &entry.state.video_id,
                &entry.state.media_title,
            );
            queue_title_changed = queue_panel_title_updated;
            Some(q_fx)
        } else {
            None
        };
        if let Some(q_fx) = q_fx {
            self.apply_queue_effects(q_fx, cx);
        }
        self.sync_smtc_meta_for_instance(instance_id, cx);
        self.sync_overlay_meta_for_instance(instance_id, cx);

        should_notify_shell_on_player_state(PlayerStateNotifyInput {
            active_tab,
            queue_surface,
            is_new_card,
            state_unchanged: false,
            display_changed,
            chat_panel_changed,
            queue_title_changed,
        })
    }

    /// 稼働中 `ytb-player` インスタンスのオーバーレイメタ情報（言語・画質候補・ループ状態・
    /// ブックマーク可否）を差分キャッシュ経由で `set-overlay-meta` へ同期する。
    pub(in crate::shell) fn sync_overlay_meta_for_instance(
        &mut self,
        instance_id: u32,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.cards.get(&instance_id) else {
            return;
        };
        if entry.state.backend != ytb_core::model::PlayerBackend::YtbPlayer {
            return;
        }
        let quality_options = build_overlay_quality_options(
            self.lang,
            &entry.state.format,
            self.custom_quality_format.as_deref(),
        );
        let loop_mode = overlay_loop_mode_str(self.queue_store.loop_mode(instance_id)).to_string();
        let can_bookmark = !crate::logic::player::is_bookmark_blocked_for_player(
            &entry.state.video_id,
            entry.state.is_live,
        );
        let snapshot = crate::logic::overlay_meta::OverlayMetaSnapshot {
            lang: self.lang.as_str().to_string(),
            quality_options,
            loop_mode,
            can_bookmark,
        };
        let Some(update) = self.overlay_meta_sync.prepare_update(instance_id, snapshot) else {
            return;
        };
        self.overlay_meta_pending
            .entry(instance_id)
            .or_default()
            .merge_from(&update);
        self.pump_overlay_meta_queue(instance_id, cx);
    }

    /// インスタンス別に `set-overlay-meta` 送信を直列化し、差分更新の順序逆転を防ぐ。
    fn pump_overlay_meta_queue(&mut self, instance_id: u32, cx: &mut Context<Self>) {
        if self.overlay_meta_in_flight.contains(&instance_id) {
            return;
        }
        let Some(update) = self.overlay_meta_pending.remove(&instance_id) else {
            return;
        };
        if update.is_empty() {
            return;
        }
        self.overlay_meta_in_flight.insert(instance_id);
        let players = Arc::clone(&self.players);
        let rt = self.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let _ = rt
                .spawn(async move {
                    if let Err(e) = players.set_overlay_meta(instance_id, update).await {
                        tracing::debug!(instance_id, error = %e, "set-overlay-meta の送信をスキップ");
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.overlay_meta_in_flight.remove(&instance_id);
                if view.cards.contains_key(&instance_id) {
                    view.pump_overlay_meta_queue(instance_id, cx);
                } else {
                    view.overlay_meta_pending.remove(&instance_id);
                }
            });
        })
        .detach();
    }

    pub(in crate::shell) fn sync_overlay_meta_for_active_cards(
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
            self.sync_overlay_meta_for_instance(id, cx);
        }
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
}

pub(in crate::shell) fn overlay_loop_mode_str(mode: crate::logic::queue::LoopMode) -> &'static str {
    match mode {
        crate::logic::queue::LoopMode::None => "none",
        crate::logic::queue::LoopMode::All => "all",
        crate::logic::queue::LoopMode::One => "one",
    }
}

/// `set-overlay-meta` および `player-action("set-quality")` の境界規約に合わせて
/// 画質式を正規化・検証する（トリム後非空・`MAX_SETTING_VALUE_LEN` 以下・制御文字なし）。
pub(in crate::shell) fn normalize_overlay_quality_format(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > ytb_core::model::MAX_SETTING_VALUE_LEN
        || raw.chars().any(char::is_control)
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// 稼働中 `ytb-player` へ渡す解決済み画質一覧を組み立てる。
/// 未設定時の「カスタム画質を設定...」誘導は視聴中のフォーカス奪取を避けるため省略し、
/// `custom_quality_format` 設定時または現行 `current_format` がプリセット外のときのみカスタム項目を含める。
/// 制御文字混入や上限長超過の式は `set-overlay-meta` 全体拒否を防ぐため除外する。
pub(in crate::shell) fn build_overlay_quality_options(
    lang: crate::i18n::Language,
    current_format: &str,
    custom_quality_format: Option<&str>,
) -> Vec<ytb_core::mpv::OverlayQualityOption> {
    let presets = crate::logic::format::QUALITY_PRESETS;
    let trimmed_current = current_format.trim();
    let mut options = Vec::with_capacity(presets.len() + 1);
    for preset in presets {
        options.push(ytb_core::mpv::OverlayQualityOption {
            format: preset.format.to_string(),
            label: crate::i18n::t(lang, preset.label_key).to_string(),
            selected: trimmed_current == preset.format,
        });
    }
    let is_custom_active =
        !trimmed_current.is_empty() && !presets.iter().any(|p| p.format == trimmed_current);
    let custom_fmt = custom_quality_format
        .and_then(normalize_overlay_quality_format)
        .filter(|s| !presets.iter().any(|p| p.format == s.as_str()))
        .or_else(|| {
            is_custom_active
                .then(|| normalize_overlay_quality_format(current_format))
                .flatten()
        });
    if let Some(fmt) = custom_fmt {
        let selected = is_custom_active && trimmed_current == fmt;
        options.push(ytb_core::mpv::OverlayQualityOption {
            format: fmt,
            label: crate::i18n::t(lang, "settings.quality.custom").to_string(),
            selected,
        });
    }
    options
}

#[cfg(test)]
mod tests {
    use super::super::queue_panel_surface_of;
    use super::*;
    use crate::logic::queue::{QueuePanelSideTab, QueueStore};
    use crate::logic::shell_notify::{QueuePanelSurface, ShellTab};
    use ytb_core::model::VideoRef;

    fn seed_fallback_video(store: &mut QueueStore, video_id: &str) {
        let _ = store.remember_meta(&VideoRef {
            video_id: video_id.to_string(),
            title: video_id.to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        });
    }

    /// PL-09: `apply_player_media_title_to_queue` と `should_notify_shell_on_player_state` の
    /// 実結合契約を `NavTab` 変換 × 全 `QueuePanelSurface` × 経路別（新規/不変/変化）で検証する。
    #[test]
    fn pl_09_queue_title_enrichment_and_player_state_notify_contract() {
        for nav_tab in NavTab::ALL {
            let active_tab = nav_tab.to_shell_tab();
            let on_play = nav_tab == NavTab::Play;
            assert_eq!(active_tab == ShellTab::Play, on_play);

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
                let mut store = QueueStore::new();
                store.panel_open = open;
                store.panel_side_tab = side_tab;
                let queue_surface = queue_panel_surface_of(&store);
                assert_eq!(queue_surface, expected_surface);

                // 1) フォールバック項目の初回実タイトル補完
                let vid = format!("vidPl09_{idx:03}");
                seed_fallback_video(&mut store, &vid);
                let (_fx, queue_title_changed) =
                    apply_player_media_title_to_queue(&mut store, &vid, "Resolved Title");
                assert_eq!(
                    queue_title_changed,
                    expected_surface == QueuePanelSurface::QueueList
                );

                // 既存カード・表示変化なし: 非 Play タブでもキュー一覧表示中の実更新なら通知必須
                assert_eq!(
                    should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab,
                        queue_surface,
                        is_new_card: false,
                        state_unchanged: false,
                        display_changed: false,
                        chat_panel_changed: false,
                        queue_title_changed,
                    }),
                    expected_surface == QueuePanelSurface::QueueList
                );

                // 新規カード: Play タブまたはキュー一覧表示中の実更新なら通知必須
                assert_eq!(
                    should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab,
                        queue_surface,
                        is_new_card: true,
                        state_unchanged: false,
                        display_changed: true,
                        chat_panel_changed: false,
                        queue_title_changed,
                    }),
                    on_play || expected_surface == QueuePanelSurface::QueueList
                );

                // 2) 同一タイトルの 2 回目は更新なし（非 Play タブでは通知されない）
                let (_fx2, queue_title_changed_again) =
                    apply_player_media_title_to_queue(&mut store, &vid, "Resolved Title");
                assert!(!queue_title_changed_again);
                assert!(!should_notify_shell_on_player_state(
                    PlayerStateNotifyInput {
                        active_tab,
                        queue_surface,
                        is_new_card: false,
                        state_unchanged: false,
                        display_changed: false,
                        chat_panel_changed: false,
                        queue_title_changed: queue_title_changed_again,
                    }
                ));

                // 3) 早期復帰経路（state_unchanged）は Play タブかつチャットパネル変化時のみ通知
                assert!(!should_notify_shell_on_player_state(
                    PlayerStateNotifyInput {
                        active_tab,
                        queue_surface,
                        is_new_card: false,
                        state_unchanged: true,
                        display_changed: false,
                        chat_panel_changed: false,
                        queue_title_changed: false,
                    }
                ));
                assert_eq!(
                    should_notify_shell_on_player_state(PlayerStateNotifyInput {
                        active_tab,
                        queue_surface,
                        is_new_card: false,
                        state_unchanged: true,
                        display_changed: false,
                        chat_panel_changed: true,
                        queue_title_changed: false,
                    }),
                    on_play
                );
            }
        }
    }

    /// OVM-QUAL-01: `build_overlay_quality_options` が未設定時のカスタム項目省略、
    /// 設定済みカスタム・プリセット外現行値・プリセット重複排除・選択状態を正しく解決する。
    #[test]
    fn ovm_qual_01_build_overlay_quality_options_handles_presets_and_custom() {
        let presets = crate::logic::format::QUALITY_PRESETS;
        let p0 = presets[0].format;
        let p3 = presets[3].format;
        let custom_label_ja = crate::i18n::t(crate::i18n::Language::Ja, "settings.quality.custom");
        let custom_label_en = crate::i18n::t(crate::i18n::Language::En, "settings.quality.custom");

        // 1) カスタム未設定 + プリセット選択中 → 4 件のみ（設定誘導なし）
        let opts = super::build_overlay_quality_options(crate::i18n::Language::Ja, p0, None);
        assert_eq!(opts.len(), presets.len());
        assert!(opts[0].selected);
        assert!(opts[1..].iter().all(|o| !o.selected));

        // 2) カスタム未設定 + 現行値がプリセット外カスタム式 → 5 件（カスタムが選択状態）
        let active_custom = "bv*[height<=720]+ba";
        let opts =
            super::build_overlay_quality_options(crate::i18n::Language::Ja, active_custom, None);
        assert_eq!(opts.len(), presets.len() + 1);
        assert_eq!(opts.last().unwrap().format, active_custom);
        assert_eq!(opts.last().unwrap().label, custom_label_ja);
        assert!(opts.last().unwrap().selected);
        assert!(opts[..presets.len()].iter().all(|o| !o.selected));

        // 3) カスタム設定済み + プリセット選択中 → 5 件（カスタムは未選択、EN ラベル）
        let opts = super::build_overlay_quality_options(
            crate::i18n::Language::En,
            p3,
            Some(active_custom),
        );
        assert_eq!(opts.len(), presets.len() + 1);
        assert!(opts[3].selected);
        assert_eq!(opts.last().unwrap().format, active_custom);
        assert_eq!(opts.last().unwrap().label, custom_label_en);
        assert!(!opts.last().unwrap().selected);

        // 4) カスタム設定値が既存プリセットと重複 → 重複行を作らず 4 件のみ
        let opts = super::build_overlay_quality_options(crate::i18n::Language::Ja, p3, Some(p3));
        assert_eq!(opts.len(), presets.len());
        assert!(opts[3].selected);

        // 5) カスタム設定値(A) と現行値(B)が異なる場合 → A に誤チェックを付けない
        let opts = super::build_overlay_quality_options(
            crate::i18n::Language::Ja,
            "bv*[height<=480]+ba",
            Some(active_custom),
        );
        assert_eq!(opts.len(), presets.len() + 1);
        assert_eq!(opts.last().unwrap().format, active_custom);
        assert!(opts.iter().all(|o| !o.selected));

        // 6) 現行プリセット値に前後空白があっても該当プリセットが選択状態になる
        let padded_preset = format!("  {p3}  ");
        let opts =
            super::build_overlay_quality_options(crate::i18n::Language::Ja, &padded_preset, None);
        assert_eq!(opts.len(), presets.len());
        assert!(opts[3].selected);

        // 7) 制御文字や上限超過のカスタム値は set-overlay-meta 全体拒否を防ぐため除外する
        let too_long = "a".repeat(ytb_core::model::MAX_SETTING_VALUE_LEN + 1);
        assert_eq!(
            super::build_overlay_quality_options(crate::i18n::Language::Ja, p0, Some("bv*\n+ba"))
                .len(),
            presets.len()
        );
        assert_eq!(
            super::build_overlay_quality_options(crate::i18n::Language::Ja, p0, Some(&too_long))
                .len(),
            presets.len()
        );
        assert_eq!(
            super::build_overlay_quality_options(crate::i18n::Language::Ja, "bv*\t+ba", None).len(),
            presets.len()
        );
        // 設定値が不正でも現行カスタム値が正常なら現行値へフォールバックする
        let opts = super::build_overlay_quality_options(
            crate::i18n::Language::Ja,
            active_custom,
            Some("bv*\n+ba"),
        );
        assert_eq!(opts.len(), presets.len() + 1);
        assert_eq!(opts.last().unwrap().format, active_custom);
        assert!(opts.last().unwrap().selected);

        // 8) LoopMode 文字列マッピング
        assert_eq!(
            super::overlay_loop_mode_str(crate::logic::queue::LoopMode::None),
            "none"
        );
        assert_eq!(
            super::overlay_loop_mode_str(crate::logic::queue::LoopMode::All),
            "all"
        );
        assert_eq!(
            super::overlay_loop_mode_str(crate::logic::queue::LoopMode::One),
            "one"
        );
    }
}
