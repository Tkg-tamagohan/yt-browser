use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

use winit::dpi::PhysicalPosition;
use winit::keyboard::ModifiersState;
use winit::window::Window;

#[cfg(test)]
use crate::model::due_frame_tolerance;
use crate::model::{PlaybackStatusBadge, TimedYuv420Frame, VideoLagLogTracker};
use crate::overlay::{
    build_popover_item_ids, compute_control_bar_layout, compute_popover_layout_for_status_badge,
    effective_overlay_scale, ControlBarOverlayCache, ControlWidget, OverlayFrameVisualKeys,
    PopoverData, PopoverItemId, PopoverKind, PopoverLayout, PopoverOverlayCache, TitleBarButton,
    TitleBarOverlayCache,
};
#[cfg(test)]
use crate::overlay::{hit_test_window_with_context, ControlBarVisualKey, HitTestContext, HitZone};
#[cfg(windows)]
use crate::render::D3d11WindowSurface;
use crate::render::GpuYuvRenderer;

mod borderless_win32;
mod event_loop;
mod geometry;
mod input;
mod link;
mod overlay_sync;
mod present;
#[cfg(any(windows, test))]
mod smtc;

pub use event_loop::run_player_window;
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
use event_loop::should_hide_os_cursor;
#[cfg(test)]
use event_loop::{
    should_keep_display_awake, should_request_redraw_on_frame_arrived, window_wake_schedule,
};
#[cfg(windows)]
use geometry::DragCoalescer;
use geometry::StatusBadgeStabilizer;
#[cfg(test)]
use geometry::{
    merge_overlay_hide_schedule, merge_resize_retry_schedule, merge_status_badge_schedule,
    StatusBadgeContext, WindowWakeSchedule, OVERLAY_AUTO_HIDE_DELAY,
    STATUS_BADGE_MIN_VISIBLE_DURATION, STATUS_BADGE_SHOW_DELAY,
};
use geometry::{sanitize_dar, sanitize_scale};
use input::ActiveControlDrag;
use overlay_sync::{CachedOverlaySnapMeta, CachedSeekTrackWidth, OverlayKeyInputsStamp};
#[cfg(test)]
use present::device_recovery_wake_override;
#[cfg(test)]
use present::should_consume_due_frame;
#[cfg(any(windows, test))]
use present::DeviceRecoveryState;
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
    last_consumed_seek_revision: Option<u64>,
    last_logged_video_error: Option<(u64, String)>,
    lag_log_tracker: VideoLagLogTracker,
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
    status_badge_stabilizer: StatusBadgeStabilizer,
    displayed_status_badge: PlaybackStatusBadge,
    status_badge_deadline: Option<Instant>,
    last_badge_seek_revision: Option<u64>,
    last_badge_generation: Option<u64>,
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
    hover_seek_preview: Option<overlay_sync::HoverSeekPreview>,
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
            last_consumed_seek_revision: None,
            last_logged_video_error: None,
            lag_log_tracker: VideoLagLogTracker::default(),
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
            status_badge_stabilizer: StatusBadgeStabilizer::default(),
            displayed_status_badge: PlaybackStatusBadge::None,
            status_badge_deadline: None,
            last_badge_seek_revision: None,
            last_badge_generation: None,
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
        let data = PopoverData {
            lang: snap.lang,
            is_live: snap.is_live,
            speed_centi: crate::overlay::quantize_speed_centi(snap.speed),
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

#[cfg(test)]
mod tests;
