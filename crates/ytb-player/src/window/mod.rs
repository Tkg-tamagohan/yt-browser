use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::PhysicalPosition;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::ModifiersState;
use winit::window::{Window, WindowId};

use crate::error::YtbError;
use crate::model::{due_frame_tolerance, TimedYuv420Frame};
use crate::overlay::{
    compute_control_bar_layout, control_bar_height_px, quantize_duration_sec,
    quantize_position_sec, quantize_seek_fill_px, quantize_speed_centi, quantize_volume_percent,
    title_bar_height_px, ControlBarOverlayCache, ControlBarVisualKey, ControlWidget,
    OverlayFrameVisualKeys, PopoverKind, TitleBarButton, TitleBarOverlayCache, TitleBarVisualKey,
};
#[cfg(windows)]
use crate::render::D3d11WindowSurface;
use crate::render::GpuYuvRenderer;

mod borderless_win32;
mod geometry;
mod input;
mod link;
mod present;

pub use geometry::{
    clamp_position_right_bottom, compute_dar_resize_rect, compute_non_windows_dar_corrected_size,
    compute_proportional_move_position, compute_size_for_reference_area, PixelRect,
    MIN_SHORT_EDGE_LOGICAL,
};
pub use input::RightClickPauseTracker;
pub use link::{
    parse_geometry, GeometryParseError, GeometrySpec, OverlaySubTrack, RendererReadyState,
    WindowControlState, WindowInputEvent, WindowOverlaySnapshot, WindowPlaybackLink,
    WindowPropertyValue,
};

#[cfg(windows)]
use borderless_win32::ActiveWindowDrag;
use borderless_win32::PlaybackTimerResolution;
#[cfg(windows)]
use geometry::DragCoalescer;
use geometry::{
    merge_overlay_hide_schedule, merge_resize_retry_schedule, sanitize_dar, sanitize_scale,
    WindowWakeSchedule,
};
use input::ActiveControlDrag;

#[cfg(test)]
use crate::overlay::{HitZone, ResizeEdge};
#[cfg(all(test, not(windows)))]
use geometry::DragCoalescer;
#[cfg(test)]
use geometry::{
    cursor_icon_for_hit, decide_non_windows_resize_action, decide_resize_waitable_step,
    resolve_preferred_monitor, should_apply_window_level, should_clear_hover_after_geometry_change,
    should_reapply_topmost_on_fullscreen_exit, should_skip_redundant_present,
    NonWindowsResizeAction, OverlayHideScheduleMerge, ResizeRetryScheduleMerge,
    ResizeWaitableDecision, OVERLAY_AUTO_HIDE_DELAY, RESIZE_RETRY_INTERVAL,
    RESIZE_WAITABLE_FALLBACK_MAX,
};
#[cfg(test)]
use input::{mouse_wheel_volume_ticks, should_emit_seek_on_release, unmodified_frame_step_key};
#[cfg(test)]
use link::WINDOW_INPUT_QUEUE_CAPACITY;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use winit::event::MouseScrollDelta;

struct PlayerWindowApp {
    link: Arc<WindowPlaybackLink>,
    title: String,
    last_window_title: String,
    window: Option<Arc<Window>>,
    #[cfg(windows)]
    surface: Option<D3d11WindowSurface>,
    #[cfg(not(windows))]
    instance: Option<wgpu::Instance>,
    #[cfg(not(windows))]
    surface: Option<wgpu::Surface<'static>>,
    #[cfg(not(windows))]
    surface_config: Option<wgpu::SurfaceConfiguration>,
    #[cfg(not(windows))]
    surface_capabilities: Option<wgpu::SurfaceCapabilities>,
    #[cfg(not(windows))]
    sdr_surface_format: Option<wgpu::TextureFormat>,
    renderer: Option<Arc<GpuYuvRenderer>>,
    current_frame: Option<TimedYuv420Frame>,
    current_frame_presented: bool,
    current_generation: Option<u64>,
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
    pending_resize: Option<(u32, u32)>,
    #[cfg(windows)]
    pending_resize_since: Option<Instant>,
    resize_retry_deadline: Option<Instant>,
    scheduled_frame_redraw: bool,
    force_repaint: bool,
    overlay_cache: TitleBarOverlayCache,
    control_bar_cache: ControlBarOverlayCache,
    overlay_visible: bool,
    overlay_hide_deadline: Option<Instant>,
    open_popover: Option<PopoverKind>,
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
    last_drawn_visual_keys: OverlayFrameVisualKeys,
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
    #[cfg(not(windows))]
    last_inner_size: Option<(u32, u32)>,
    #[cfg(not(windows))]
    pending_dar_correction: Option<(u32, u32)>,
}

impl PlayerWindowApp {
    fn new(link: Arc<WindowPlaybackLink>, title: String, screen_index: Option<usize>) -> Self {
        Self {
            link,
            last_window_title: title.clone(),
            title,
            window: None,
            #[cfg(windows)]
            surface: None,
            #[cfg(not(windows))]
            instance: None,
            #[cfg(not(windows))]
            surface: None,
            #[cfg(not(windows))]
            surface_config: None,
            #[cfg(not(windows))]
            surface_capabilities: None,
            #[cfg(not(windows))]
            sdr_surface_format: None,
            renderer: None,
            current_frame: None,
            current_frame_presented: false,
            current_generation: None,
            surface_cleared: false,
            init_error: None,
            screen_index,
            applied_window_state: None,
            pending_mode_change: None,
            applied_geometry_revision: None,
            initial_placement_done: false,
            modifiers: ModifiersState::empty(),
            timer_resolution: PlaybackTimerResolution::default(),
            pending_resize: None,
            #[cfg(windows)]
            pending_resize_since: None,
            resize_retry_deadline: None,
            scheduled_frame_redraw: false,
            force_repaint: false,
            overlay_cache: TitleBarOverlayCache::new(),
            control_bar_cache: ControlBarOverlayCache::new(),
            overlay_visible: false,
            overlay_hide_deadline: None,
            open_popover: None,
            hovered_button: None,
            pressed_button: None,
            hovered_control: None,
            pressed_control: None,
            active_control_drag: None,
            pending_seek_preview: None,
            hover_seek_preview: None,
            last_cursor_logical: None,
            last_drawn_overlay_visible: false,
            last_drawn_visual_keys: OverlayFrameVisualKeys::default(),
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
            #[cfg(not(windows))]
            last_inner_size: None,
            #[cfg(not(windows))]
            pending_dar_correction: None,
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

    fn build_overlay_visual_keys(
        &self,
        surface_width: u32,
        surface_height: u32,
    ) -> OverlayFrameVisualKeys {
        if !self.overlay_visible || surface_width == 0 || surface_height == 0 {
            return OverlayFrameVisualKeys::default();
        }
        let scale = self
            .window
            .as_ref()
            .map(|w| sanitize_scale(w.scale_factor()))
            .unwrap_or_else(|| sanitize_scale(self.last_scale_factor));
        let scale_milli = (scale * 1000.0).round().max(250.0) as u32;
        let state = self.link.window_control_state();
        let top_height_px = title_bar_height_px(scale, surface_height);
        let title_bar = if top_height_px > 0 {
            Some(TitleBarVisualKey {
                surface_width,
                bar_height_px: top_height_px,
                scale_milli,
                title: self.effective_title(),
                ontop: state.ontop,
                hovered_button: self.hovered_button,
                pressed_button: self.pressed_button,
            })
        } else {
            None
        };

        let logical_w = f64::from(surface_width) / scale;
        let logical_h = f64::from(surface_height) / scale;
        let snap = self.link.overlay_snapshot();
        let position = self.current_playback_position_seconds();
        let position_sec = quantize_position_sec(position);
        let duration_sec = quantize_duration_sec(snap.duration);
        let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
        let bottom_height_px = control_bar_height_px(scale, surface_height);
        let control_layout =
            compute_control_bar_layout((logical_w, logical_h), snap.is_live, has_hour);
        let control_bar = if bottom_height_px > 0 && control_layout.is_some() {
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
                fullscreen: state.fullscreen,
                hovered_widget: self.hovered_control,
                pressed_widget: self.pressed_control,
                seeking: matches!(
                    self.active_control_drag,
                    Some(ActiveControlDrag::Seek { .. })
                ),
            })
        } else {
            None
        };

        OverlayFrameVisualKeys {
            title_bar,
            control_bar,
        }
    }

    /// 最小化・非表示・フォーカス喪失時にオーバーレイ状態をクリアする（再描画要求は発行しない）。
    fn clear_overlay_state_without_repaint(&mut self) {
        self.overlay_visible = false;
        self.overlay_hide_deadline = None;
        self.open_popover = None;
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
        let desired_keys = self
            .surface_dimensions()
            .map(|(w, h)| self.build_overlay_visual_keys(w, h))
            .unwrap_or_default();
        let changed = self.overlay_visible != self.last_drawn_overlay_visible
            || desired_keys != self.last_drawn_visual_keys;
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
                self.force_repaint = true;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowUserEvent::FrameArrived => {
                // 再生中は即時 request_redraw せず about_to_wait 側の起床スケジュールへ委ね、
                // 期限未到達フレームに対する旧フレームの重複 Present を防ぐ。
                // 一時停止中または新世代の第 1 フレーム未提示状態（current_frame.is_none）かつ
                // 可視状態のときのみシーク後・初期フレーム到着を即時反映させる。
                if (self.link.playback_paused() || self.current_frame.is_none())
                    && !self.is_window_hidden()
                {
                    self.scheduled_frame_redraw = true;
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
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
                self.end_active_drag(false);
                self.release_button_capture();
                self.link.request_shutdown();
                event_loop.exit();
            }
            WindowEvent::Destroyed => {
                self.end_active_drag(false);
                self.release_button_capture();
            }
            WindowEvent::Focused(false) => {
                self.end_active_drag(false);
                self.release_button_capture();
                self.right_click_tracker.cancel();
                self.clear_overlay_state_without_repaint();
                self.request_overlay_repaint_if_changed();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let next_scale = sanitize_scale(scale_factor);
                let prev_scale = sanitize_scale(self.last_scale_factor);
                if (next_scale - prev_scale).abs() > 1e-6 {
                    let ratio = next_scale / prev_scale;
                    self.reference_area_px *= ratio * ratio;
                    self.last_scale_factor = next_scale;
                    self.request_overlay_repaint_if_changed();
                }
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
            self.timer_resolution.set_playing(false);
            event_loop.exit();
            return;
        }
        self.apply_window_state(event_loop);
        self.flush_pending_drag(false);
        let (video, audio, generation) = self.link.playback();
        let playing = video.is_some() && !self.link.playback_paused();
        let speed = audio
            .as_ref()
            .map(|playback| playback.control().speed)
            .unwrap_or_else(|| self.link.playback_speed());
        let master_seconds = audio
            .as_ref()
            .map(|playback| playback.pacing_position_seconds())
            .unwrap_or_else(|| self.link.fallback_seconds());
        let hidden = self.is_window_hidden();
        if hidden && (self.overlay_visible || self.overlay_hide_deadline.is_some()) {
            // 非表示（最小化・幅高 0）時は再描画要求を発行せずオーバーレイ状態だけ破棄する。
            self.release_button_capture();
            self.clear_overlay_state_without_repaint();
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
            self.clear_overlay_state_without_repaint();
            self.request_overlay_repaint_if_changed();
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
                    self.clear_overlay_state_without_repaint();
                    self.request_overlay_repaint_if_changed();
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
        self.end_active_drag(false);
        self.release_button_capture();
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
    let frame_proxy = event_loop.create_proxy();
    link.set_frame_wake_notify(Some(Arc::new(move || {
        let _ = frame_proxy.send_event(WindowUserEvent::FrameArrived);
    })));
    let mut app = PlayerWindowApp::new(Arc::clone(&link), title, screen_index);
    let run_result = event_loop.run_app(&mut app);
    link.set_renderer_unavailable();
    link.set_wake_notify(None);
    link.set_frame_wake_notify(None);
    run_result
        .map_err(|error| YtbError::Render(format!("winit event loop を実行できません: {error}")))?;
    if let Some(error) = app.init_error.take() {
        return Err(YtbError::Render(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
