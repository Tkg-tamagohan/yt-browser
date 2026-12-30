use std::time::Instant;

use winit::window::CursorIcon;

use crate::model::PlaybackStatusBadge;
use crate::overlay::{
    build_popover_item_ids, build_popover_visual_key, compute_control_bar_layout,
    compute_popover_layout_for_status_badge, control_bar_height_px, effective_overlay_scale,
    hit_test_window_with_context, is_pos_in_window, quantize_duration_sec, quantize_position_sec,
    quantize_scale_milli, quantize_seek_fill_px, quantize_speed_centi,
    quantize_sponsor_bands_with_indices, quantize_volume_percent, resolve_hover_sponsor_label,
    seek_ratio_at_x, title_bar_height_px, ControlBarVisualKey, ControlWidget, HitTestContext,
    HitZone, LogicalRect, OverlayFrameVisualKeys, PopoverData, PopoverItemId, PopoverKind,
    TitleBarButton, TitleBarVisualKey,
};

use super::geometry::{cursor_icon_for_hit, sanitize_scale, OVERLAY_AUTO_HIDE_DELAY};
use super::input::ActiveControlDrag;
use super::link::{WindowControlFlags, WindowOverlaySnapshot};
use super::should_hide_os_cursor;

/// シークバーホバー時の高精度プレビュー情報（秒境界外の SponsorBlock 判定と表示秒で共有）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HoverSeekPreview {
    pub(super) preview_ms: u64,
    pub(super) x_px: u32,
    /// トラック左端からの物理ピクセル相対位置（非整数 DPI での丸めズレによる帯判定ミスを防ぐ）。
    pub(super) rel_x_px: Option<u32>,
}

impl HoverSeekPreview {
    pub(super) fn from_track_pos(
        track: LogicalRect,
        preview_seconds: f64,
        pos_x_logical: f64,
        scale: f64,
        surface_width: u32,
    ) -> Self {
        let preview_ms = if preview_seconds.is_finite() && preview_seconds > 0.0 {
            (preview_seconds * 1000.0)
                .floor()
                .clamp(0.0, u64::MAX as f64) as u64
        } else {
            0
        };
        let x_px = (pos_x_logical * scale)
            .round()
            .clamp(0.0, f64::from(surface_width)) as u32;
        let raw_rel_x = (pos_x_logical - track.x) * scale;
        let rel_x_px = (raw_rel_x.is_finite() && raw_rel_x >= 0.0)
            .then(|| (raw_rel_x + 1e-9).floor().min(f64::from(u32::MAX)) as u32);
        Self {
            preview_ms,
            x_px,
            rel_x_px,
        }
    }

    pub(super) fn preview_sec(self) -> u64 {
        self.preview_ms / 1000
    }

    pub(super) fn preview_sec_f64(self) -> f64 {
        self.preview_ms as f64 / 1000.0
    }
}

pub(super) fn compute_hover_seek_preview(
    win_size_logical: (f64, f64),
    has_hour: bool,
    duration: Option<f64>,
    pos_x_logical: f64,
    scale: f64,
    surface_width: u32,
) -> Option<HoverSeekPreview> {
    let dur = duration.filter(|d| d.is_finite() && *d > 0.0)?;
    let track = compute_control_bar_layout(win_size_logical, false, has_hour)
        .and_then(|l| l.widget_rect(ControlWidget::SeekTrack))?;
    let ratio = seek_ratio_at_x(track, pos_x_logical);
    Some(HoverSeekPreview::from_track_pos(
        track,
        ratio * dur,
        pos_x_logical,
        scale,
        surface_width,
    ))
}

/// `OverlayFrameVisualKeys` の再構築要否を判定する全 `Copy` フィールドの入力スタンプ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OverlayKeyInputsStamp {
    overlay_visible: bool,
    surface_width: u32,
    surface_height: u32,
    scale_milli: u32,
    ontop: bool,
    fullscreen: bool,
    media_title_revision: u64,
    overlay_snapshot_revision: u64,
    position_sec: u64,
    seek_fill_px: u32,
    hover_seek_preview: Option<HoverSeekPreview>,
    hovered_button: Option<TitleBarButton>,
    pressed_button: Option<TitleBarButton>,
    hovered_control: Option<ControlWidget>,
    pressed_control: Option<ControlWidget>,
    open_popover: Option<PopoverKind>,
    hovered_popover_item: Option<PopoverItemId>,
    pressed_popover_item: Option<PopoverItemId>,
    popover_scroll_offset: usize,
    seeking: bool,
    status_badge: PlaybackStatusBadge,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct CachedOverlaySnapMeta {
    revision: u64,
    is_live: bool,
    duration: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct CachedSeekTrackWidth {
    key: (u32, u32, u32, bool, bool),
    width_px: f64,
}

impl super::PlayerWindowApp {
    pub(super) fn refresh_hover_and_hide_deadline(
        &mut self,
        win_size_logical: (f64, f64),
        scale: f64,
        surface_width: u32,
    ) -> Option<HitZone> {
        let flags = self.link.window_control_flags();
        let snap = self.link.overlay_snapshot();
        let position_sec = quantize_position_sec(self.current_playback_position_seconds());
        let duration_sec = quantize_duration_sec(snap.duration);
        let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
        let in_window_pos = self
            .last_cursor_logical
            .filter(|&pos| is_pos_in_window(pos, win_size_logical));
        let has_active_interaction = self.pressed_button.is_some()
            || self.pressed_control.is_some()
            || self.pressed_popover_item.is_some()
            || self.active_control_drag.is_some()
            || self.open_popover.is_some();
        let want_visible = in_window_pos.is_some() || has_active_interaction;
        self.overlay_visible = want_visible;
        let popover_layout = self.current_popover_layout(win_size_logical, &snap, has_hour);
        let hit = in_window_pos.map(|pos| {
            hit_test_window_with_context(
                pos,
                &HitTestContext {
                    window_size_logical: win_size_logical,
                    overlay_visible: want_visible,
                    fullscreen: flags.fullscreen,
                    maximized: flags.maximized,
                    is_live: snap.is_live,
                    has_hour,
                    popover: popover_layout.as_ref(),
                },
            )
        });
        self.hovered_button = match hit {
            Some(HitZone::TitleBarButton(button)) if want_visible => Some(button),
            _ => None,
        };
        self.hovered_control = match hit {
            Some(HitZone::ControlBarWidget(widget)) if want_visible => Some(widget),
            _ => None,
        };
        self.hovered_popover_item = match hit {
            Some(HitZone::PopoverItem(id)) if want_visible => Some(id),
            _ => None,
        };
        self.hover_seek_preview = match (in_window_pos, hit) {
            (Some(pos), Some(HitZone::ControlBarWidget(ControlWidget::SeekTrack)))
                if want_visible && !snap.is_live =>
            {
                compute_hover_seek_preview(
                    win_size_logical,
                    has_hour,
                    snap.duration,
                    pos.0,
                    scale,
                    surface_width,
                )
            }
            _ => None,
        };
        self.overlay_hide_deadline = if !want_visible
            || has_active_interaction
            || hit.is_some_and(|h| h.suppresses_auto_hide())
            || self.active_status_badge() != PlaybackStatusBadge::None
        {
            None
        } else {
            Some(Instant::now() + OVERLAY_AUTO_HIDE_DELAY)
        };
        hit
    }

    /// ウィンドウ幅高の変化やトラック更新後にポップオーバーの維持可否を検証する。
    /// アンカーボタン非表示または最小表示高さ（3 行）未満になったときは自動閉鎖し、
    /// 維持時・閉鎖時ともホバー状態・自動非表示タイマー・OS カーソル形状を再評価する。
    pub(super) fn validate_open_popover_for_size(
        &mut self,
        win_size_logical: (f64, f64),
        scale: f64,
        surface_width: u32,
    ) {
        if self.open_popover.is_none() {
            return;
        }
        let snap = self.link.overlay_snapshot();
        let position_sec = quantize_position_sec(self.current_playback_position_seconds());
        let duration_sec = quantize_duration_sec(snap.duration);
        let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
        match self.current_popover_layout(win_size_logical, &snap, has_hour) {
            Some(layout) => {
                self.popover_scroll_offset = layout.scroll_offset;
            }
            None => {
                self.close_popover();
            }
        }
        let hit = self.refresh_hover_and_hide_deadline(win_size_logical, scale, surface_width);
        if let Some(window) = self.window.as_ref() {
            window.set_cursor(match hit {
                Some(h) if self.overlay_visible => cursor_icon_for_hit(h),
                _ => CursorIcon::Default,
            });
        }
    }

    pub(super) fn resolve_overlay_scale_and_milli(&self) -> (u32, f64) {
        let raw_scale = self
            .window
            .as_ref()
            .map(|w| sanitize_scale(w.scale_factor()))
            .unwrap_or_else(|| sanitize_scale(self.last_scale_factor));
        (
            quantize_scale_milli(raw_scale),
            effective_overlay_scale(raw_scale),
        )
    }

    fn resolve_seek_track_width_px(
        &mut self,
        surface_width: u32,
        surface_height: u32,
        scale_milli: u32,
        scale: f64,
        is_live: bool,
        has_hour: bool,
    ) -> f64 {
        let key = (
            surface_width,
            surface_height,
            scale_milli,
            is_live,
            has_hour,
        );
        if let Some(cached) = self.cached_seek_track_width {
            if cached.key == key {
                return cached.width_px;
            }
        }
        let logical_w = f64::from(surface_width) / scale;
        let logical_h = f64::from(surface_height) / scale;
        let width_px = compute_control_bar_layout((logical_w, logical_h), is_live, has_hour)
            .and_then(|l| l.seek_track_rect)
            .map(|r| r.width * scale)
            .unwrap_or(0.0);
        self.cached_seek_track_width = Some(CachedSeekTrackWidth { key, width_px });
        width_px
    }

    fn clear_cached_overlay_keys(&mut self) {
        if self.cached_overlay_keys_stamp.is_some()
            || self.cached_overlay_keys != OverlayFrameVisualKeys::default()
        {
            self.cached_overlay_keys = OverlayFrameVisualKeys::default();
            self.cached_overlay_keys_stamp = None;
            self.cached_overlay_keys_gen = self.cached_overlay_keys_gen.wrapping_add(1);
        }
    }

    pub(super) fn ensure_overlay_visual_keys_for_dims(&mut self, dims: Option<(u32, u32)>) {
        match dims {
            Some((w, h)) => self.ensure_overlay_visual_keys(w, h),
            None => self.clear_cached_overlay_keys(),
        }
    }

    pub(super) fn ensure_overlay_visual_keys(&mut self, surface_width: u32, surface_height: u32) {
        let status_badge = self.active_status_badge();
        if (!self.overlay_visible && status_badge == PlaybackStatusBadge::None)
            || surface_width == 0
            || surface_height == 0
        {
            self.clear_cached_overlay_keys();
            return;
        }
        let (scale_milli, scale) = self.resolve_overlay_scale_and_milli();
        let flags = self.link.window_control_flags();
        let media_title_revision = self.link.media_title_revision();
        let snap_rev = self.link.overlay_snapshot_revision();
        let mut fresh_snap: Option<WindowOverlaySnapshot> = None;
        let mut snap_consistent = true;
        let (is_live, duration) = match self.cached_overlay_snap_meta {
            Some(meta) if meta.revision == snap_rev => (meta.is_live, meta.duration),
            _ => {
                let snap = self.link.overlay_snapshot();
                let after_rev = self.link.overlay_snapshot_revision();
                if after_rev == snap_rev {
                    self.cached_overlay_snap_meta = Some(CachedOverlaySnapMeta {
                        revision: snap_rev,
                        is_live: snap.is_live,
                        duration: snap.duration,
                    });
                } else {
                    snap_consistent = false;
                }
                let pair = (snap.is_live, snap.duration);
                fresh_snap = Some(snap);
                pair
            }
        };
        let position = self.current_playback_position_seconds();
        let position_sec = quantize_position_sec(position);
        let duration_sec = quantize_duration_sec(duration);
        let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
        let seek_fill_px = if is_live {
            0
        } else {
            let track_width_px = self.resolve_seek_track_width_px(
                surface_width,
                surface_height,
                scale_milli,
                scale,
                is_live,
                has_hour,
            );
            quantize_seek_fill_px(position, duration, track_width_px)
        };
        let hover_seek_preview = if is_live {
            None
        } else {
            self.hover_seek_preview
        };
        let seeking = matches!(
            self.active_control_drag,
            Some(ActiveControlDrag::Seek { .. })
        );
        let stamp = OverlayKeyInputsStamp {
            overlay_visible: self.overlay_visible,
            surface_width,
            surface_height,
            scale_milli,
            ontop: flags.ontop,
            fullscreen: flags.fullscreen,
            media_title_revision,
            overlay_snapshot_revision: snap_rev,
            position_sec,
            seek_fill_px,
            hover_seek_preview,
            hovered_button: self.hovered_button,
            pressed_button: self.pressed_button,
            hovered_control: self.hovered_control,
            pressed_control: self.pressed_control,
            open_popover: self.open_popover,
            hovered_popover_item: self.hovered_popover_item,
            pressed_popover_item: self.pressed_popover_item,
            popover_scroll_offset: self.popover_scroll_offset,
            seeking,
            status_badge,
        };
        if snap_consistent && self.cached_overlay_keys_stamp == Some(stamp) {
            return;
        }
        let snap = fresh_snap.unwrap_or_else(|| self.link.overlay_snapshot());
        let new_keys = self.build_overlay_visual_keys_with_inputs(
            surface_width,
            surface_height,
            scale_milli,
            scale,
            flags,
            &snap,
            position,
            status_badge,
        );
        #[cfg(test)]
        {
            self.overlay_key_build_count += 1;
        }
        if new_keys != self.cached_overlay_keys {
            self.cached_overlay_keys = new_keys;
            self.cached_overlay_keys_gen = self.cached_overlay_keys_gen.wrapping_add(1);
        }
        let title_consistent = self.link.media_title_revision() == media_title_revision;
        let final_snap_consistent =
            snap_consistent && self.link.overlay_snapshot_revision() == snap_rev;
        if title_consistent && final_snap_consistent {
            self.cached_overlay_keys_stamp = Some(stamp);
        } else {
            self.cached_overlay_keys_stamp = None;
        }
    }

    #[cfg(test)]
    pub(super) fn build_overlay_visual_keys(
        &self,
        surface_width: u32,
        surface_height: u32,
    ) -> OverlayFrameVisualKeys {
        let status_badge = self.active_status_badge();
        if (!self.overlay_visible && status_badge == PlaybackStatusBadge::None)
            || surface_width == 0
            || surface_height == 0
        {
            return OverlayFrameVisualKeys::default();
        }
        let (scale_milli, scale) = self.resolve_overlay_scale_and_milli();
        let flags = self.link.window_control_flags();
        let snap = self.link.overlay_snapshot();
        let position = self.current_playback_position_seconds();
        self.build_overlay_visual_keys_with_inputs(
            surface_width,
            surface_height,
            scale_milli,
            scale,
            flags,
            &snap,
            position,
            status_badge,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_overlay_visual_keys_with_inputs(
        &self,
        surface_width: u32,
        surface_height: u32,
        scale_milli: u32,
        scale: f64,
        flags: WindowControlFlags,
        snap: &WindowOverlaySnapshot,
        position: f64,
        status_badge: PlaybackStatusBadge,
    ) -> OverlayFrameVisualKeys {
        let top_height_px = title_bar_height_px(scale, surface_height);
        let title_bar = if self.overlay_visible && top_height_px > 0 {
            Some(TitleBarVisualKey {
                surface_width,
                bar_height_px: top_height_px,
                scale_milli,
                title: self.effective_title(),
                ontop: flags.ontop,
                hovered_button: self.hovered_button,
                pressed_button: self.pressed_button,
            })
        } else {
            None
        };

        let logical_w = f64::from(surface_width) / scale;
        let logical_h = f64::from(surface_height) / scale;
        let position_sec = quantize_position_sec(position);
        let duration_sec = quantize_duration_sec(snap.duration);
        let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
        let bottom_height_px = control_bar_height_px(scale, surface_height);
        let control_layout =
            compute_control_bar_layout((logical_w, logical_h), snap.is_live, has_hour);
        let control_bar = if (self.overlay_visible || status_badge != PlaybackStatusBadge::None)
            && bottom_height_px > 0
            && control_layout.is_some()
        {
            let track_width_px = control_layout
                .as_ref()
                .and_then(|l| l.seek_track_rect)
                .map(|r| r.width * scale)
                .unwrap_or(0.0);
            let seek_fill_px = if snap.is_live {
                0
            } else {
                quantize_seek_fill_px(position, snap.duration, track_width_px)
            };
            let indexed_bands = if snap.is_live {
                Vec::new()
            } else {
                quantize_sponsor_bands_with_indices(
                    &snap.sponsor_segments,
                    snap.duration,
                    track_width_px,
                    scale,
                )
            };
            let (hover_preview_sec, hover_x_px, hover_sponsor_label) = if snap.is_live {
                (None, None, None)
            } else if let Some(preview) = self.hover_seek_preview {
                let lbl = resolve_hover_sponsor_label(
                    &snap.sponsor_segments,
                    &indexed_bands,
                    preview.preview_sec_f64(),
                    preview.rel_x_px,
                );
                (Some(preview.preview_sec()), Some(preview.x_px), lbl)
            } else {
                (None, None, None)
            };
            let sponsor_bands = indexed_bands.into_iter().map(|(band, _)| band).collect();
            Some(ControlBarVisualKey {
                surface_width,
                surface_height,
                bar_height_px: bottom_height_px,
                scale_milli,
                lang: snap.lang,
                paused: snap.pause,
                is_live: snap.is_live,
                position_sec,
                duration_sec,
                seek_fill_px,
                hover_preview_sec,
                hover_x_px,
                sponsor_bands,
                hover_sponsor_label,
                volume_percent: quantize_volume_percent(snap.volume),
                muted: snap.mute,
                open_popover: self.open_popover,
                fullscreen: flags.fullscreen,
                hovered_widget: self.hovered_control,
                pressed_widget: self.pressed_control,
                seeking: matches!(
                    self.active_control_drag,
                    Some(ActiveControlDrag::Seek { .. })
                ),
                status_badge,
            })
        } else {
            None
        };

        let popover = if self.overlay_visible {
            self.open_popover.and_then(|kind| {
                let ctrl = control_layout.as_ref()?;
                let data = PopoverData {
                    lang: snap.lang,
                    is_live: snap.is_live,
                    speed_centi: quantize_speed_centi(snap.speed),
                    sid: snap.sid,
                    sub_tracks: &snap.sub_tracks,
                    audio_device: &snap.audio_device,
                    audio_devices: &snap.audio_devices,
                    audio_devices_rev: snap.audio_devices_rev,
                    audio_devices_loading: snap.audio_devices_loading,
                    quality_options: &snap.quality_options,
                    quality_options_rev: snap.quality_options_rev,
                    loop_mode: snap.loop_mode,
                    can_bookmark: snap.can_bookmark,
                    can_chat_popout: snap.can_chat_popout,
                    ab_loop_a: snap.ab_loop_a,
                    ab_loop_b: snap.ab_loop_b,
                };
                let item_ids = build_popover_item_ids(kind, &data);
                let layout = compute_popover_layout_for_status_badge(
                    kind,
                    (logical_w, logical_h),
                    ctrl,
                    &item_ids,
                    self.popover_scroll_offset,
                    status_badge != PlaybackStatusBadge::None,
                )?;
                build_popover_visual_key(
                    &layout,
                    surface_width,
                    surface_height,
                    scale,
                    &data,
                    self.hovered_popover_item,
                    self.pressed_popover_item,
                )
            })
        } else {
            None
        };

        OverlayFrameVisualKeys {
            title_bar,
            control_bar,
            popover,
        }
    }

    /// OS カーソルの可視状態をキャッシュ付きで切り替える（変化時のみ winit へ伝播）。
    pub(super) fn set_os_cursor_visible(&mut self, visible: bool) {
        if self.cursor_visible == visible {
            return;
        }
        self.cursor_visible = visible;
        if let Some(window) = self.window.as_ref() {
            window.set_cursor_visible(visible);
        }
    }

    pub(super) fn has_active_overlay_interaction(&self) -> bool {
        self.pressed_button.is_some()
            || self.pressed_control.is_some()
            || self.pressed_popover_item.is_some()
            || self.active_control_drag.is_some()
            || self.open_popover.is_some()
    }

    /// 現在の再生状態・リンク信号からデバウンス前の生の状態バッジ（優先度 `Error > Reconnecting > Buffering > None`）を算出する。
    pub(super) fn raw_status_badge(&self) -> PlaybackStatusBadge {
        let (video, audio, _generation) = self.link.playback();
        let has_error = self.link.session_playback_error()
            || self.link.has_render_failure()
            || video.as_ref().is_some_and(|v| v.has_failure())
            || audio.as_ref().is_some_and(|a| a.stream_failure().is_some());
        PlaybackStatusBadge::resolve(
            has_error,
            self.link.session_reconnecting() || self.link.demux_reconnecting(),
            self.link.session_paused_for_cache(),
        )
    }

    /// デバウンス・最小表示時間を適用済みの現在表示中ステータスバッジを返す。
    pub(super) fn active_status_badge(&self) -> PlaybackStatusBadge {
        self.displayed_status_badge
    }

    /// 状態バッジ状態機械を `now` で進め、表示確定値と次ワンショット起床期限を更新する。
    pub(super) fn update_status_badge_at(
        &mut self,
        now: Instant,
        hidden: bool,
        suppress_transient: bool,
        generation: u64,
    ) -> (PlaybackStatusBadge, Option<Instant>) {
        let seek_rev = self.link.seek_revision();
        let boundary_reset = self
            .last_badge_seek_revision
            .is_some_and(|prev| prev != seek_rev)
            || self
                .last_badge_generation
                .is_some_and(|prev| prev != generation);
        self.last_badge_seek_revision = Some(seek_rev);
        self.last_badge_generation = Some(generation);
        let raw = self.raw_status_badge();
        let update = self.status_badge_stabilizer.update(
            now,
            raw,
            super::geometry::StatusBadgeContext {
                window_hidden: hidden,
                suppress_transient,
                boundary_reset,
            },
        );
        self.displayed_status_badge = update.displayed;
        self.status_badge_deadline = update.next_deadline;
        (update.displayed, update.next_deadline)
    }

    /// 本番 `about_to_wait()` と同一経路で状態バッジ更新・カーソル制御・再描画要求を適用する。
    pub(super) fn sync_and_apply_status_badge(
        &mut self,
        now: Instant,
        hidden: bool,
        suppress_transient: bool,
        generation: u64,
    ) -> Option<Instant> {
        let (status_badge, deadline) =
            self.update_status_badge_at(now, hidden, suppress_transient, generation);
        if status_badge != PlaybackStatusBadge::None {
            self.overlay_hide_deadline = None;
            self.set_os_cursor_visible(true);
        }
        if !hidden {
            let badge_changed = status_badge != self.last_status_badge;
            self.last_status_badge = status_badge;
            if badge_changed {
                if let Some((w, h)) = self.effective_overlay_pixel_dimensions() {
                    let (_, scale) = self.resolve_overlay_scale_and_milli();
                    let logical_size = (f64::from(w) / scale, f64::from(h) / scale);
                    if self.open_popover.is_some() {
                        self.validate_open_popover_for_size(logical_size, scale, w);
                    }
                    if status_badge == PlaybackStatusBadge::None {
                        self.handle_status_badge_cleared(now, logical_size, scale, w);
                    }
                }
                self.request_overlay_repaint_if_changed();
            }
        }
        deadline
    }

    #[cfg(test)]
    pub(super) fn sync_status_badge_for_test(&mut self, now: Instant) -> PlaybackStatusBadge {
        let (video, audio, generation) = self.link.playback();
        let has_media = video.is_some() || audio.is_some();
        // clear_playback 後（session_reconnecting 中等）は media 不在で playback_paused() が true になるため、
        // 再生対象メディアが存在するときの一時停止および EOF のみ一時バッジ（Buffering / Reconnecting）を抑止する。
        let suppress_transient =
            (has_media && self.link.playback_paused()) || self.link.session_eof_reached();
        let _ = self.sync_and_apply_status_badge(
            now,
            self.is_window_hidden(),
            suppress_transient,
            generation,
        );
        self.displayed_status_badge
    }

    /// 自動非表示期限満了時の専用処理。
    /// `clear_overlay_state_without_repaint()` 自体はカーソルを非表示へ倒さず、ここでのみ判定して隠す。
    pub(super) fn hide_overlay_on_deadline_expired(&mut self, hidden: bool) {
        let can_hide_cursor = should_hide_os_cursor(
            self.window_focused,
            hidden,
            false,
            self.last_cursor_logical.is_some(),
            self.is_dragging(),
            self.has_active_overlay_interaction(),
            self.active_status_badge() != PlaybackStatusBadge::None,
        );
        self.clear_overlay_state_without_repaint();
        if can_hide_cursor {
            self.set_os_cursor_visible(false);
        }
        self.request_overlay_repaint_if_changed();
    }

    pub(super) fn handle_window_focused(&mut self, focused: bool) {
        self.window_focused = focused;
        self.set_os_cursor_visible(true);
        if !focused {
            self.end_active_drag(false);
            self.release_button_capture();
            self.right_click_tracker.cancel();
            self.clear_overlay_state_without_repaint();
            self.request_overlay_repaint_if_changed();
        }
    }

    pub(super) fn handle_window_hidden_if_needed(&mut self, hidden: bool) {
        if hidden
            && (self.overlay_visible
                || self.overlay_hide_deadline.is_some()
                || !self.cursor_visible)
        {
            // 非表示（最小化・幅高 0）時は再描画要求を発行せずオーバーレイ状態だけ破棄し、カーソルは必ず復帰する。
            self.set_os_cursor_visible(true);
            self.release_button_capture();
            self.clear_overlay_state_without_repaint();
        }
    }

    pub(super) fn restore_cursor_and_release_interaction(&mut self) {
        self.set_os_cursor_visible(true);
        self.end_active_drag(false);
        self.release_button_capture();
    }

    pub(super) fn handle_status_badge_cleared(
        &mut self,
        now: Instant,
        win_size_logical: (f64, f64),
        scale: f64,
        surface_width: u32,
    ) {
        if self.overlay_visible {
            self.refresh_hover_and_hide_deadline(win_size_logical, scale, surface_width);
            return;
        }
        if !self.window_focused
            || !self.cursor_visible
            || self.is_dragging()
            || self.has_active_overlay_interaction()
        {
            return;
        }
        let Some(pos) = self
            .last_cursor_logical
            .filter(|&pos| is_pos_in_window(pos, win_size_logical))
        else {
            return;
        };
        let flags = self.link.window_control_flags();
        let hit = hit_test_window_with_context(
            pos,
            &HitTestContext {
                window_size_logical: win_size_logical,
                overlay_visible: false,
                fullscreen: flags.fullscreen,
                maximized: flags.maximized,
                is_live: false,
                has_hour: false,
                popover: None,
            },
        );
        if hit == HitZone::VideoCanvas {
            // 通常の操作バーは再表示せず、カーソル自動非表示の待機期限だけを再開する。
            self.overlay_hide_deadline = Some(now + OVERLAY_AUTO_HIDE_DELAY);
        }
    }

    /// 最小化・非表示・フォーカス喪失時にオーバーレイ状態をクリアする（再描画要求やカーソル非表示は発行しない）。
    pub(super) fn clear_overlay_state_without_repaint(&mut self) {
        self.overlay_visible = false;
        self.overlay_hide_deadline = None;
        self.close_popover();
        self.hovered_button = None;
        self.pressed_button = None;
        self.hovered_control = None;
        self.pressed_control = None;
        self.active_control_drag = None;
        self.pending_seek_preview = None;
        self.hover_seek_preview = None;
    }

    /// 一時停止中を含む M5 アイドル起床率 0.0 回/分を保つため、
    /// `overlay_visible` または `OverlayFrameVisualKeys` が前回描画から実際に変化したときのみ
    /// `!self.is_window_hidden()` ガード付きで `request_redraw()` を発行する。
    pub(super) fn request_overlay_repaint_if_changed(&mut self) {
        let dims = self.surface_dimensions();
        self.ensure_overlay_visual_keys_for_dims(dims);
        let want_any_overlay = self.cached_overlay_keys.title_bar.is_some()
            || self.cached_overlay_keys.control_bar.is_some()
            || self.cached_overlay_keys.popover.is_some();
        let changed = want_any_overlay != self.last_drawn_overlay_visible
            || self.last_drawn_overlay_keys_gen != Some(self.cached_overlay_keys_gen);
        if !changed {
            return;
        }
        if !self.is_window_hidden() {
            self.force_repaint = true;
            if self.current_frame.is_none() {
                self.surface_cleared = false;
            }
            if let Some(window) = self.window.as_ref() {
                window.request_redraw();
            }
        }
    }
}
