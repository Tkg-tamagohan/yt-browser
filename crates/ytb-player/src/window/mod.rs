use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::PhysicalPosition;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::ModifiersState;
use winit::window::{Window, WindowId};

use crate::error::YtbError;
use crate::model::{due_frame_tolerance, PlaybackStatusBadge, SidSelection, TimedYuv420Frame};
use crate::overlay::{
    build_popover_item_ids, build_popover_visual_key, compute_control_bar_layout,
    compute_popover_layout_for_status_badge, control_bar_height_px, effective_overlay_scale,
    hit_test_window_with_context, is_pos_in_window, quantize_duration_sec, quantize_position_sec,
    quantize_scale_milli, quantize_seek_fill_px, quantize_speed_centi, quantize_volume_percent,
    seek_ratio_at_x, title_bar_height_px, ControlBarOverlayCache, ControlBarVisualKey,
    ControlWidget, HitTestContext, HitZone, OverlayFrameVisualKeys, PopoverItemId, PopoverKind,
    PopoverLayout, PopoverOverlayCache, TitleBarButton, TitleBarOverlayCache, TitleBarVisualKey,
};
#[cfg(windows)]
use crate::render::D3d11WindowSurface;
use crate::render::GpuYuvRenderer;

mod borderless_win32;
mod geometry;
mod input;
mod link;
mod present;
#[cfg(any(windows, test))]
mod smtc;

pub use geometry::{
    clamp_position_right_bottom, compute_dar_resize_rect, compute_non_windows_dar_corrected_size,
    compute_proportional_move_position, compute_size_for_reference_area, PixelRect,
    MIN_SHORT_EDGE_LOGICAL,
};
pub use input::RightClickPauseTracker;
pub use link::{
    parse_geometry, GeometryParseError, GeometrySpec, OverlaySubTrack, RendererReadyState,
    WindowControlFlags, WindowControlState, WindowInputEvent, WindowOverlaySnapshot,
    WindowPlaybackLink, WindowPropertyValue, WindowSmtcPatch, WindowSmtcState,
};

#[cfg(windows)]
use borderless_win32::ActiveWindowDrag;
use borderless_win32::{PlaybackExecutionState, PlaybackTimerResolution};
#[cfg(windows)]
use geometry::DragCoalescer;
use geometry::{
    merge_overlay_hide_schedule, merge_resize_retry_schedule, sanitize_dar, sanitize_scale,
    WindowWakeSchedule, OVERLAY_AUTO_HIDE_DELAY,
};
use input::ActiveControlDrag;
#[cfg(any(windows, test))]
use present::{device_recovery_wake_override, DeviceRecoveryState};
#[cfg(test)]
use present::{
    DeviceRecoveryDecision, DEVICE_RECOVERY_BASE_BACKOFF, DEVICE_RECOVERY_MAX_BACKOFF,
    DEVICE_RECOVERY_MAX_RETRIES,
};

#[cfg(test)]
use crate::overlay::ResizeEdge;
#[cfg(all(test, not(windows)))]
use geometry::DragCoalescer;
#[cfg(test)]
use geometry::{
    cursor_icon_for_hit, decide_non_windows_resize_action, decide_resize_waitable_step,
    resolve_preferred_monitor, should_apply_window_level, should_clear_hover_after_geometry_change,
    should_reapply_topmost_on_fullscreen_exit, should_skip_redundant_present,
    NonWindowsResizeAction, OverlayHideScheduleMerge, ResizeRetryScheduleMerge,
    ResizeWaitableDecision, RESIZE_RETRY_INTERVAL, RESIZE_WAITABLE_FALLBACK_MAX,
};
#[cfg(test)]
use input::{
    accumulate_popover_wheel_scroll, classify_left_press_while_popover_open,
    mouse_wheel_volume_ticks, should_emit_seek_on_release, unmodified_frame_step_key,
    PopoverLeftPressDecision,
};
#[cfg(test)]
use link::WINDOW_INPUT_QUEUE_CAPACITY;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use winit::event::MouseScrollDelta;

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SmtcSyncKey {
    has_media: bool,
    paused: bool,
    eof_reached: bool,
    media_title_revision: u64,
    smtc_revision: u64,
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
    hover_seek_preview: Option<(u64, u32)>,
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
struct CachedOverlaySnapMeta {
    revision: u64,
    is_live: bool,
    duration: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
struct CachedSeekTrackWidth {
    key: (u32, u32, u32, bool, bool),
    width_px: f64,
}

struct PlayerWindowApp {
    link: Arc<WindowPlaybackLink>,
    title: String,
    last_window_title: String,
    // Drop 順を明示するため `surface` → `renderer`（非 Windows の `instance` 含む）→ `window`
    // の順に宣言し、HWND / ネイティブウィンドウより先に swapchain と device を解放する。
    #[cfg(windows)]
    surface: Option<D3d11WindowSurface>,
    #[cfg(not(windows))]
    surface: Option<wgpu::Surface<'static>>,
    #[cfg(not(windows))]
    surface_config: Option<wgpu::SurfaceConfiguration>,
    #[cfg(not(windows))]
    surface_capabilities: Option<wgpu::SurfaceCapabilities>,
    #[cfg(not(windows))]
    sdr_surface_format: Option<wgpu::TextureFormat>,
    renderer: Option<Arc<GpuYuvRenderer>>,
    #[cfg(not(windows))]
    instance: Option<wgpu::Instance>,
    window: Option<Arc<Window>>,
    current_frame: Option<TimedYuv420Frame>,
    current_frame_presented: bool,
    current_generation: Option<u64>,
    last_logged_video_error: Option<(u64, String)>,
    surface_cleared: bool,
    init_error: Option<String>,
    screen_index: Option<usize>,
    applied_window_state: Option<WindowControlState>,
    pending_mode_change: Option<Instant>,
    /// 全画面・最大化中に保留された geometry を通常窓復帰後へ適用し、
    /// 同一文字列の再整列（Tile）も確実に再適用するため、適用済みの geometry 世代番号を記録する。
    applied_geometry_revision: Option<u64>,
    /// 起動直後の初期配置（`--screen` 優先）が完了したか。
    /// 完了後のフルスクリーン切替や実行時 `geometry` 再適用（整列等）は現在表示中モニターを優先する。
    initial_placement_done: bool,
    modifiers: ModifiersState,
    timer_resolution: PlaybackTimerResolution,
    execution_state: PlaybackExecutionState,
    #[cfg(any(windows, test))]
    device_recovery: DeviceRecoveryState,
    pending_resize: Option<(u32, u32)>,
    #[cfg(windows)]
    pending_resize_since: Option<Instant>,
    resize_retry_deadline: Option<Instant>,
    scheduled_frame_redraw: bool,
    force_repaint: bool,
    overlay_cache: TitleBarOverlayCache,
    control_bar_cache: ControlBarOverlayCache,
    popover_cache: PopoverOverlayCache,
    overlay_visible: bool,
    overlay_hide_deadline: Option<Instant>,
    cursor_visible: bool,
    window_focused: bool,
    last_status_badge: PlaybackStatusBadge,
    open_popover: Option<PopoverKind>,
    hovered_popover_item: Option<PopoverItemId>,
    pressed_popover_item: Option<PopoverItemId>,
    popover_scroll_offset: usize,
    popover_wheel_accum: f64,
    hovered_button: Option<TitleBarButton>,
    pressed_button: Option<TitleBarButton>,
    hovered_control: Option<ControlWidget>,
    pressed_control: Option<ControlWidget>,
    active_control_drag: Option<ActiveControlDrag>,
    /// シーク解放直後から `WindowPlaybackLink::notify_seek` 到達まで表示位置の巻き戻りを防ぐ保留値 `(target_sec, emitted_seek_rev)`。
    pending_seek_preview: Option<(f64, u64)>,
    hover_seek_preview: Option<(u64, u32)>,
    last_cursor_logical: Option<(f64, f64)>,
    last_drawn_overlay_visible: bool,
    cached_overlay_keys: OverlayFrameVisualKeys,
    cached_overlay_keys_stamp: Option<OverlayKeyInputsStamp>,
    cached_overlay_keys_gen: u64,
    last_drawn_overlay_keys_gen: Option<u64>,
    cached_overlay_snap_meta: Option<CachedOverlaySnapMeta>,
    cached_seek_track_width: Option<CachedSeekTrackWidth>,
    #[cfg(test)]
    overlay_key_build_count: u64,
    #[cfg(test)]
    test_reconfigure_result: Option<bool>,
    #[cfg(test)]
    test_window_hidden_override: Option<bool>,
    #[cfg(test)]
    test_redraw_request_count: u64,
    last_seen_overlay_snapshot_revision: u64,
    right_click_tracker: RightClickPauseTracker,
    reference_area_px: f64,
    last_scale_factor: f64,
    last_video_dar: Option<f64>,
    pre_fullscreen_pos: Option<PhysicalPosition<i32>>,
    #[cfg(windows)]
    active_drag: Option<ActiveWindowDrag>,
    #[cfg(windows)]
    drag_coalescer: DragCoalescer,
    #[cfg(windows)]
    button_capture_active: bool,
    #[cfg(windows)]
    smtc: smtc::WindowSmtcController,
    #[cfg(windows)]
    last_smtc_sync_key: Option<SmtcSyncKey>,
    #[cfg(not(windows))]
    last_inner_size: Option<(u32, u32)>,
    #[cfg(not(windows))]
    pending_dar_correction: Option<(u32, u32)>,
}

impl PlayerWindowApp {
    fn new(link: Arc<WindowPlaybackLink>, title: String, screen_index: Option<usize>) -> Self {
        #[cfg(windows)]
        let smtc = smtc::WindowSmtcController::new(Arc::clone(&link));
        Self {
            link,
            last_window_title: title.clone(),
            title,
            #[cfg(windows)]
            surface: None,
            #[cfg(not(windows))]
            surface: None,
            #[cfg(not(windows))]
            surface_config: None,
            #[cfg(not(windows))]
            surface_capabilities: None,
            #[cfg(not(windows))]
            sdr_surface_format: None,
            renderer: None,
            #[cfg(not(windows))]
            instance: None,
            window: None,
            current_frame: None,
            current_frame_presented: false,
            current_generation: None,
            last_logged_video_error: None,
            surface_cleared: false,
            init_error: None,
            screen_index,
            applied_window_state: None,
            pending_mode_change: None,
            applied_geometry_revision: None,
            initial_placement_done: false,
            modifiers: ModifiersState::empty(),
            timer_resolution: PlaybackTimerResolution::default(),
            execution_state: PlaybackExecutionState::default(),
            #[cfg(any(windows, test))]
            device_recovery: DeviceRecoveryState::default(),
            pending_resize: None,
            #[cfg(windows)]
            pending_resize_since: None,
            resize_retry_deadline: None,
            scheduled_frame_redraw: false,
            force_repaint: false,
            overlay_cache: TitleBarOverlayCache::new(),
            control_bar_cache: ControlBarOverlayCache::new(),
            popover_cache: PopoverOverlayCache::new(),
            overlay_visible: false,
            overlay_hide_deadline: None,
            cursor_visible: true,
            window_focused: true,
            last_status_badge: PlaybackStatusBadge::None,
            open_popover: None,
            hovered_popover_item: None,
            pressed_popover_item: None,
            popover_scroll_offset: 0,
            popover_wheel_accum: 0.0,
            hovered_button: None,
            pressed_button: None,
            hovered_control: None,
            pressed_control: None,
            active_control_drag: None,
            pending_seek_preview: None,
            hover_seek_preview: None,
            last_cursor_logical: None,
            last_drawn_overlay_visible: false,
            cached_overlay_keys: OverlayFrameVisualKeys::default(),
            cached_overlay_keys_stamp: None,
            cached_overlay_keys_gen: 0,
            last_drawn_overlay_keys_gen: Some(0),
            cached_overlay_snap_meta: None,
            cached_seek_track_width: None,
            #[cfg(test)]
            overlay_key_build_count: 0,
            #[cfg(test)]
            test_reconfigure_result: None,
            #[cfg(test)]
            test_window_hidden_override: None,
            #[cfg(test)]
            test_redraw_request_count: 0,
            last_seen_overlay_snapshot_revision: 0,
            right_click_tracker: RightClickPauseTracker::default(),
            reference_area_px: 480.0 * 270.0,
            last_scale_factor: 1.0,
            last_video_dar: None,
            pre_fullscreen_pos: None,
            #[cfg(windows)]
            active_drag: None,
            #[cfg(windows)]
            drag_coalescer: DragCoalescer::default(),
            #[cfg(windows)]
            button_capture_active: false,
            #[cfg(windows)]
            smtc,
            #[cfg(windows)]
            last_smtc_sync_key: None,
            #[cfg(not(windows))]
            last_inner_size: None,
            #[cfg(not(windows))]
            pending_dar_correction: None,
        }
    }

    fn is_device_recovery_healthy(&self) -> bool {
        #[cfg(any(windows, test))]
        {
            self.device_recovery.is_healthy()
        }
        #[cfg(not(any(windows, test)))]
        {
            true
        }
    }

    fn effective_title(&self) -> String {
        self.link
            .media_title()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| self.title.clone())
    }

    fn sync_window_title(&mut self) {
        let title = self.effective_title();
        if title != self.last_window_title {
            self.last_window_title = title.clone();
            if let Some(window) = self.window.as_ref() {
                window.set_title(&title);
            }
            if self.overlay_visible {
                self.request_overlay_repaint_if_changed();
            }
        }
    }

    #[cfg(windows)]
    fn build_smtc_desired_state(
        &self,
        has_media: bool,
        paused: bool,
        eof_reached: bool,
    ) -> smtc::SmtcDesiredState {
        let smtc_state = self.link.smtc_state();
        let fallback_title = self.effective_title();
        smtc::SmtcDesiredState::from_window_state(
            &smtc_state,
            &fallback_title,
            has_media,
            paused,
            eof_reached,
        )
    }

    #[cfg(windows)]
    pub(super) fn attach_smtc_window(&mut self, window: &Window) {
        let (video, audio, _) = self.link.playback();
        let has_media = video.is_some() || audio.is_some();
        let paused = self.link.playback_paused();
        let eof_reached = self.link.session_eof_reached();
        let key = SmtcSyncKey {
            has_media,
            paused,
            eof_reached,
            media_title_revision: self.link.media_title_revision(),
            smtc_revision: self.link.smtc_revision(),
        };
        let desired = self.build_smtc_desired_state(has_media, paused, eof_reached);
        self.smtc.attach_window(window, &desired);
        self.last_smtc_sync_key = Some(key);
    }

    #[cfg(windows)]
    fn sync_smtc_if_needed(&mut self, has_media: bool, paused: bool, eof_reached: bool) {
        let key = SmtcSyncKey {
            has_media,
            paused,
            eof_reached,
            media_title_revision: self.link.media_title_revision(),
            smtc_revision: self.link.smtc_revision(),
        };
        if self.last_smtc_sync_key == Some(key) {
            return;
        }
        self.last_smtc_sync_key = Some(key);
        let desired = self.build_smtc_desired_state(has_media, paused, eof_reached);
        self.smtc.sync(&desired);
    }

    #[cfg(windows)]
    fn shutdown_smtc(&mut self) {
        self.smtc.shutdown();
        self.last_smtc_sync_key = None;
    }

    fn current_dar(&self) -> f64 {
        self.current_frame
            .as_ref()
            .map(|f| sanitize_dar(f.frame.display_aspect_ratio()))
            .or(self.last_video_dar)
            .unwrap_or(16.0 / 9.0)
    }

    fn surface_dimensions(&self) -> Option<(u32, u32)> {
        #[cfg(windows)]
        {
            self.surface
                .as_ref()
                .map(|surface| (surface.width(), surface.height()))
        }
        #[cfg(not(windows))]
        {
            self.surface_config
                .as_ref()
                .map(|config| (config.width, config.height))
        }
    }

    fn current_playback_position_seconds(&self) -> f64 {
        if let Some(ActiveControlDrag::Seek {
            preview_seconds, ..
        }) = self.active_control_drag
        {
            return preview_seconds;
        }
        if let Some((target_sec, emitted_rev)) = self.pending_seek_preview {
            if self.link.seek_revision() == emitted_rev {
                return target_sec;
            }
        }
        let (_, audio, _) = self.link.playback();
        audio
            .as_ref()
            .map(|playback| playback.pacing_position_seconds())
            .unwrap_or_else(|| self.link.fallback_seconds())
    }

    fn current_popover_layout(
        &self,
        win_size_logical: (f64, f64),
        snap: &WindowOverlaySnapshot,
        has_hour: bool,
    ) -> Option<PopoverLayout> {
        let kind = self.open_popover?;
        let control_layout = compute_control_bar_layout(win_size_logical, snap.is_live, has_hour)?;
        let item_ids = build_popover_item_ids(kind, &snap.sub_tracks);
        compute_popover_layout_for_status_badge(
            kind,
            win_size_logical,
            &control_layout,
            &item_ids,
            self.popover_scroll_offset,
            self.active_status_badge() != PlaybackStatusBadge::None,
        )
    }

    fn close_popover(&mut self) {
        self.open_popover = None;
        self.hovered_popover_item = None;
        self.pressed_popover_item = None;
        self.popover_scroll_offset = 0;
        self.popover_wheel_accum = 0.0;
    }

    /// オーバーレイ検証に使う実効物理ピクセル寸法（未適用リサイズ -> 実窓寸法 -> 既存サーフェス寸法の優先順）。
    fn effective_overlay_pixel_dimensions(&self) -> Option<(u32, u32)> {
        self.pending_resize
            .filter(|&(w, h)| w > 0 && h > 0)
            .or_else(|| {
                self.window.as_ref().and_then(|window| {
                    let size = window.inner_size();
                    (size.width > 0 && size.height > 0).then_some((size.width, size.height))
                })
            })
            .or_else(|| self.surface_dimensions())
    }

    fn handle_scale_factor_changed(&mut self, scale_factor: f64) {
        let next_scale = sanitize_scale(scale_factor);
        let prev_scale = sanitize_scale(self.last_scale_factor);
        if (next_scale - prev_scale).abs() > 1e-6 {
            let ratio = next_scale / prev_scale;
            self.reference_area_px *= ratio * ratio;
            self.last_scale_factor = next_scale;
            if let Some((w, h)) = self.effective_overlay_pixel_dimensions() {
                let overlay_scale = effective_overlay_scale(next_scale);
                self.validate_open_popover_for_size(
                    (f64::from(w) / overlay_scale, f64::from(h) / overlay_scale),
                    overlay_scale,
                    w,
                );
            }
            self.request_overlay_repaint_if_changed();
        }
    }

    fn refresh_hover_and_hide_deadline(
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
                snap.duration
                    .filter(|d| d.is_finite() && *d > 0.0)
                    .and_then(|dur| {
                        compute_control_bar_layout(win_size_logical, false, has_hour)
                            .and_then(|l| l.widget_rect(ControlWidget::SeekTrack))
                            .map(|track| {
                                let ratio = seek_ratio_at_x(track, pos.0);
                                let sec = quantize_position_sec(ratio * dur);
                                let x_px =
                                    (pos.0 * scale).round().clamp(0.0, f64::from(surface_width))
                                        as u32;
                                (sec, x_px)
                            })
                    })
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
    /// 閉鎖後の自動非表示タイマーを再評価する。
    fn validate_open_popover_for_size(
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
                self.refresh_hover_and_hide_deadline(win_size_logical, scale, surface_width);
            }
        }
    }

    fn resolve_overlay_scale_and_milli(&self) -> (u32, f64) {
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

    fn ensure_overlay_visual_keys_for_dims(&mut self, dims: Option<(u32, u32)>) {
        match dims {
            Some((w, h)) => self.ensure_overlay_visual_keys(w, h),
            None => self.clear_cached_overlay_keys(),
        }
    }

    fn ensure_overlay_visual_keys(&mut self, surface_width: u32, surface_height: u32) {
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
    fn build_overlay_visual_keys(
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
            let (hover_preview_sec, hover_x_px) = if snap.is_live {
                (None, None)
            } else if let Some((sec, x_px)) = self.hover_seek_preview {
                (Some(sec), Some(x_px))
            } else {
                (None, None)
            };
            Some(ControlBarVisualKey {
                surface_width,
                surface_height,
                bar_height_px: bottom_height_px,
                scale_milli,
                paused: snap.pause,
                is_live: snap.is_live,
                position_sec,
                duration_sec,
                seek_fill_px,
                hover_preview_sec,
                hover_x_px,
                volume_percent: quantize_volume_percent(snap.volume),
                muted: snap.mute,
                speed_centi: quantize_speed_centi(snap.speed),
                subtitle_active: snap.sid != SidSelection::No,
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
                let item_ids = build_popover_item_ids(kind, &snap.sub_tracks);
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
                    quantize_speed_centi(snap.speed),
                    snap.sid,
                    &snap.sub_tracks,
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

    /// 現在の再生状態・リンク信号から静的状態バッジ（優先度 `Error > Reconnecting > Buffering > None`）を算出する。
    pub(super) fn active_status_badge(&self) -> PlaybackStatusBadge {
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

    /// 自動非表示期限満了時の専用処理。
    /// `clear_overlay_state_without_repaint()` 自体はカーソルを非表示へ倒さず、ここでのみ判定して隠す。
    fn hide_overlay_on_deadline_expired(&mut self, hidden: bool) {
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

    fn handle_window_focused(&mut self, focused: bool) {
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

    fn handle_window_hidden_if_needed(&mut self, hidden: bool) {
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

    fn restore_cursor_and_release_interaction(&mut self) {
        self.set_os_cursor_visible(true);
        self.end_active_drag(false);
        self.release_button_capture();
    }

    fn handle_status_badge_cleared(
        &mut self,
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
            self.overlay_hide_deadline = Some(Instant::now() + OVERLAY_AUTO_HIDE_DELAY);
        }
    }

    /// 最小化・非表示・フォーカス喪失時にオーバーレイ状態をクリアする（再描画要求やカーソル非表示は発行しない）。
    fn clear_overlay_state_without_repaint(&mut self) {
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
    fn request_overlay_repaint_if_changed(&mut self) {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowUserEvent {
    Wake,
    FrameArrived,
    StateChanged,
}

pub(super) fn should_keep_display_awake(
    has_media: bool,
    paused: bool,
    paused_for_cache: bool,
    eof_reached: bool,
) -> bool {
    has_media && !paused && !paused_for_cache && !eof_reached
}

/// オーバーレイ自動非表示期限満了時に OS カーソルも非表示化してよいか判定する純粋関数。
pub(super) fn should_hide_os_cursor(
    window_focused: bool,
    hidden: bool,
    overlay_visible: bool,
    cursor_in_window: bool,
    is_dragging: bool,
    has_active_interaction: bool,
    has_status_badge: bool,
) -> bool {
    window_focused
        && !hidden
        && !overlay_visible
        && cursor_in_window
        && !is_dragging
        && !has_active_interaction
        && !has_status_badge
}

fn window_wake_schedule(
    now: Instant,
    playing: bool,
    step_pending: bool,
    next_pts_seconds: Option<f64>,
    master_seconds: f64,
    speed: f64,
    frame_interval: f64,
) -> WindowWakeSchedule {
    if step_pending {
        return WindowWakeSchedule::WakeAt(now);
    }
    if !playing {
        return WindowWakeSchedule::Wait;
    }
    let Some(pts_seconds) = next_pts_seconds else {
        return WindowWakeSchedule::Wait;
    };
    let tolerance = due_frame_tolerance(frame_interval);
    if pts_seconds <= master_seconds + tolerance {
        return WindowWakeSchedule::WakeAt(now);
    }
    let delay = ((pts_seconds - tolerance - master_seconds) / speed.max(0.01)).max(0.001);
    WindowWakeSchedule::WakeAt(now + Duration::from_secs_f64(delay))
}

impl ApplicationHandler<WindowUserEvent> for PlayerWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(error) = self.initialize(event_loop) {
            tracing::warn!(%error, "映像ウィンドウの初期化に失敗");
            self.link.set_renderer_unavailable();
            self.init_error = Some(error.to_string());
            event_loop.exit();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: WindowUserEvent) {
        match event {
            WindowUserEvent::Wake => {
                if self.is_device_recovery_healthy() {
                    self.force_repaint = true;
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            WindowUserEvent::FrameArrived => {
                // 再生中は即時 request_redraw せず about_to_wait 側の起床スケジュールへ委ね、
                // 期限未到達フレームに対する旧フレームの重複 Present を防ぐ。
                // 一時停止中または新世代の第 1 フレーム未提示状態（current_frame.is_none）かつ
                // 可視状態のときのみシーク後・初期フレーム到着を即時反映させる。
                if self.is_device_recovery_healthy()
                    && (self.link.playback_paused() || self.current_frame.is_none())
                    && !self.is_window_hidden()
                {
                    self.scheduled_frame_redraw = true;
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            WindowUserEvent::StateChanged => {
                // スリープ抑止等の非描画状態変化のみを about_to_wait で再評価させる。
                // force_repaint や request_redraw は立てない。
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self
            .window
            .as_ref()
            .is_none_or(|window| window.id() != window_id)
        {
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                #[cfg(windows)]
                self.shutdown_smtc();
                self.restore_cursor_and_release_interaction();
                self.link.request_shutdown();
                event_loop.exit();
            }
            WindowEvent::Destroyed => {
                #[cfg(windows)]
                self.shutdown_smtc();
                self.restore_cursor_and_release_interaction();
            }
            WindowEvent::Focused(focused) => {
                self.handle_window_focused(focused);
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.handle_scale_factor_changed(scale_factor);
            }
            WindowEvent::Resized(size) => self.handle_resized(size),
            WindowEvent::Moved(_) => self.handle_moved(),
            WindowEvent::CursorMoved { position, .. } => self.handle_cursor_moved(position),
            WindowEvent::CursorLeft { .. } => self.handle_cursor_left(),
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_mouse_input(event_loop, state, button);
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::MouseWheel { delta, .. } => self.handle_mouse_wheel(delta),
            WindowEvent::KeyboardInput { event, .. } => self.handle_keyboard_input(&event),
            WindowEvent::RedrawRequested => self.redraw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.link.is_shutdown() {
            #[cfg(windows)]
            self.shutdown_smtc();
            self.timer_resolution.set_playing(false);
            self.execution_state.set_active(false);
            event_loop.exit();
            return;
        }
        self.apply_window_state(event_loop);
        self.flush_pending_drag(false);
        let (video, audio, generation) = self.link.playback();
        let has_media = video.is_some() || audio.is_some();
        #[cfg(windows)]
        if self.renderer.is_none()
            && self
                .device_recovery
                .should_retry_after_exhausted(has_media, generation)
        {
            self.device_recovery.reset_for_new_session();
            self.link.set_renderer_recovering();
            self.attempt_device_recovery(Instant::now());
        }
        let paused = self.link.playback_paused();
        let eof_reached = self.link.session_eof_reached();
        self.execution_state.set_active(should_keep_display_awake(
            has_media,
            paused,
            self.link.session_paused_for_cache(),
            eof_reached,
        ));
        #[cfg(windows)]
        self.sync_smtc_if_needed(has_media, paused, eof_reached);
        let playing = video.is_some() && !paused;
        let speed = audio
            .as_ref()
            .map(|playback| playback.control().speed)
            .unwrap_or_else(|| self.link.playback_speed());
        let master_seconds = audio
            .as_ref()
            .map(|playback| playback.pacing_position_seconds())
            .unwrap_or_else(|| self.link.fallback_seconds());
        let hidden = self.is_window_hidden();
        self.handle_window_hidden_if_needed(hidden);
        let status_badge = self.active_status_badge();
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
                        self.handle_status_badge_cleared(logical_size, scale, w);
                    }
                }
                self.request_overlay_repaint_if_changed();
            }
        }
        if let Some((_, emitted_rev)) = self.pending_seek_preview {
            if self.link.seek_revision() != emitted_rev {
                self.pending_seek_preview = None;
                if !hidden && self.overlay_visible {
                    self.request_overlay_repaint_if_changed();
                }
            }
        }
        let snapshot_rev = self.link.overlay_snapshot_revision();
        if snapshot_rev != self.last_seen_overlay_snapshot_revision {
            self.last_seen_overlay_snapshot_revision = snapshot_rev;
            if let Some((w, h)) = self.effective_overlay_pixel_dimensions() {
                let raw_scale = self
                    .window
                    .as_ref()
                    .map(|win| sanitize_scale(win.scale_factor()))
                    .unwrap_or_else(|| sanitize_scale(self.last_scale_factor));
                let scale = effective_overlay_scale(raw_scale);
                self.validate_open_popover_for_size(
                    (f64::from(w) / scale, f64::from(h) / scale),
                    scale,
                    w,
                );
            }
            if !hidden && self.overlay_visible {
                self.request_overlay_repaint_if_changed();
            }
        }
        let mut step_pending = video.as_ref().is_some_and(|video| video.has_step_frame());
        if hidden && (playing || step_pending) {
            if let Some(video) = video.as_ref() {
                self.sync_current_frame_generation(generation);
                let drained = if playing {
                    video.take_latest_due_frame(master_seconds)
                } else {
                    video.take_due_frame(master_seconds)
                };
                if let Some(frame) = drained {
                    self.current_frame = Some(frame);
                    self.current_frame_presented = false;
                }
                // 非表示ドレインで step_frame を消費済みなら最新の状態へ更新し、
                // 一時停止中コマ送り後に不要な即時起床・request_redraw が残るのを防ぐ。
                step_pending = video.has_step_frame();
            }
        }
        let frame_interval = video
            .as_ref()
            .map(|video| video.params().frame_interval())
            .unwrap_or(1.0 / 30.0);
        let next_pts = video.and_then(|video| video.front_pts_seconds());
        #[cfg(windows)]
        if let Some(next_retry_at) = self.device_recovery.next_retry_at() {
            let now = Instant::now();
            if now >= next_retry_at {
                self.attempt_device_recovery(now);
            }
        }
        #[cfg(any(windows, test))]
        if let Some(recovery_schedule) = device_recovery_wake_override(&self.device_recovery) {
            self.timer_resolution.set_playing(false);
            match recovery_schedule {
                WindowWakeSchedule::Wait => event_loop.set_control_flow(ControlFlow::Wait),
                WindowWakeSchedule::WakeAt(deadline) => {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                }
            }
            return;
        }
        let now = Instant::now();
        let base_schedule = window_wake_schedule(
            now,
            playing,
            step_pending,
            next_pts,
            master_seconds,
            speed,
            frame_interval,
        );
        let merged =
            merge_resize_retry_schedule(now, hidden, base_schedule, self.resize_retry_deadline);
        self.resize_retry_deadline = merged.remaining_deadline;
        let mut redraw_requested = false;
        if merged.trigger_resize_redraw {
            self.force_repaint = true;
            if let Some(window) = &self.window {
                window.request_redraw();
                redraw_requested = true;
            }
        }
        let frame_or_resize_schedule = merged.schedule;
        // 実際に次フレーム起床またはリトライ再描画が必要な間だけ 1ms タイマーを有効化し、
        // 2.5 秒のオーバーレイ自動非表示待機では timeBeginPeriod(1) を有効化しない。
        self.timer_resolution.set_playing(
            matches!(frame_or_resize_schedule, WindowWakeSchedule::WakeAt(_)) || redraw_requested,
        );
        let hide_merge = merge_overlay_hide_schedule(
            now,
            hidden,
            frame_or_resize_schedule,
            self.overlay_hide_deadline,
        );
        self.overlay_hide_deadline = hide_merge.remaining_deadline;
        if hide_merge.expired {
            self.hide_overlay_on_deadline_expired(hidden);
        }
        let final_schedule = hide_merge.schedule;
        match (frame_or_resize_schedule, final_schedule) {
            (_, WindowWakeSchedule::Wait) => event_loop.set_control_flow(ControlFlow::Wait),
            (WindowWakeSchedule::WakeAt(_), WindowWakeSchedule::WakeAt(deadline)) => {
                let now = Instant::now();
                if deadline <= now {
                    if hidden {
                        event_loop.set_control_flow(ControlFlow::WaitUntil(
                            now + Duration::from_millis(1),
                        ));
                    } else {
                        self.scheduled_frame_redraw = true;
                        if !redraw_requested {
                            if let Some(window) = &self.window {
                                window.request_redraw();
                            }
                        }
                        event_loop.set_control_flow(ControlFlow::Wait);
                    }
                } else {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                }
            }
            (WindowWakeSchedule::Wait, WindowWakeSchedule::WakeAt(hide_at)) => {
                let now = Instant::now();
                if hide_at <= now {
                    self.overlay_hide_deadline = None;
                    self.hide_overlay_on_deadline_expired(hidden);
                    event_loop.set_control_flow(ControlFlow::Wait);
                } else {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(hide_at));
                }
            }
        }
    }
}

impl Drop for PlayerWindowApp {
    fn drop(&mut self) {
        #[cfg(windows)]
        self.shutdown_smtc();
        self.execution_state.set_active(false);
        self.restore_cursor_and_release_interaction();
        // `window`（HWND / ネイティブウィンドウ）より先に `surface` → `renderer` を明示解放する。
        self.surface = None;
        self.renderer = None;
        #[cfg(not(windows))]
        {
            self.instance = None;
        }
    }
}

/// winit ウィンドウを所有し、surface 提示だけをイベントループ側で行う。
/// device/queue は GpuYuvRenderer が保持する。
pub fn run_player_window(
    link: Arc<WindowPlaybackLink>,
    title: String,
    screen_index: Option<usize>,
) -> Result<(), YtbError> {
    let event_loop = EventLoop::<WindowUserEvent>::with_user_event()
        .build()
        .map_err(|error| YtbError::Render(format!("winit event loop を作成できません: {error}")))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let wake_proxy = event_loop.create_proxy();
    link.set_wake_notify(Some(Arc::new(move || {
        let _ = wake_proxy.send_event(WindowUserEvent::Wake);
    })));
    #[cfg(not(test))]
    {
        // 窓モード限定でシステムフォントを非同期プリウォームし、完了時に 1 回だけ再描画を起床する。
        let prewarm_link = Arc::clone(&link);
        crate::subtitle::prewarm_system_font_async(move || {
            prewarm_link.notify_wake();
        });
    }
    let frame_proxy = event_loop.create_proxy();
    link.set_frame_wake_notify(Some(Arc::new(move || {
        let _ = frame_proxy.send_event(WindowUserEvent::FrameArrived);
    })));
    let state_proxy = event_loop.create_proxy();
    link.set_state_wake_notify(Some(Arc::new(move || {
        let _ = state_proxy.send_event(WindowUserEvent::StateChanged);
    })));
    let mut app = PlayerWindowApp::new(Arc::clone(&link), title, screen_index);
    let run_result = event_loop.run_app(&mut app);
    link.set_renderer_unavailable();
    link.set_wake_notify(None);
    link.set_frame_wake_notify(None);
    link.set_state_wake_notify(None);
    run_result
        .map_err(|error| YtbError::Render(format!("winit event loop を実行できません: {error}")))?;
    if let Some(error) = app.init_error.take() {
        return Err(YtbError::Render(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
