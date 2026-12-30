use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::WindowId;

use crate::error::YtbError;
use crate::model::{due_frame_tolerance, PlaybackStatusBadge};
use crate::overlay::effective_overlay_scale;

use super::geometry::{
    merge_overlay_hide_schedule, merge_resize_retry_schedule, merge_status_badge_schedule,
    sanitize_scale, WindowWakeSchedule,
};
use super::link::WindowPlaybackLink;
#[cfg(any(windows, test))]
use super::present::device_recovery_wake_override;
use super::PlayerWindowApp;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowUserEvent {
    Wake,
    FrameArrived,
    StateChanged,
}

pub(super) fn should_request_redraw_on_frame_arrived(
    device_recovery_healthy: bool,
    window_hidden: bool,
    paused: bool,
    has_current_frame: bool,
    seek_frame_pending: bool,
    step_pending: bool,
) -> bool {
    device_recovery_healthy
        && !window_hidden
        && (!has_current_frame || (paused && (seek_frame_pending || step_pending)))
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

pub(super) fn window_wake_schedule(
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

/// 未適用の前方音声クロックジャンプ `(remaining_audio_seconds, pending_jump_seconds)` を考慮し、
/// 境界サンプル消費直後に起床してギャップ後映像の長期フリーズと Stage 3 誤ドロップを防ぐ。
#[allow(clippy::too_many_arguments)]
pub(super) fn window_wake_schedule_with_jump(
    now: Instant,
    playing: bool,
    step_pending: bool,
    next_pts_seconds: Option<f64>,
    master_seconds: f64,
    speed: f64,
    frame_interval: f64,
    pending_clock_jump: Option<(f64, f64)>,
) -> WindowWakeSchedule {
    let base = window_wake_schedule(
        now,
        playing,
        step_pending,
        next_pts_seconds,
        master_seconds,
        speed,
        frame_interval,
    );
    let (
        WindowWakeSchedule::WakeAt(base_deadline),
        Some(pts_seconds),
        Some((remaining_audio_seconds, pending_jump_seconds)),
    ) = (base, next_pts_seconds, pending_clock_jump)
    else {
        return base;
    };
    if !playing
        || step_pending
        || !remaining_audio_seconds.is_finite()
        || !pending_jump_seconds.is_finite()
        || pending_jump_seconds <= 0.0
    {
        return base;
    }
    let tolerance = due_frame_tolerance(frame_interval);
    if pts_seconds <= master_seconds + tolerance {
        return base;
    }
    let safe_speed = speed.max(0.01);
    // 倍速時の scratch 先読み等で remaining_audio が 0 になった微小区間の 0ms スピンを避ける。
    let min_wait = (frame_interval * 0.5).max(0.005);
    let post_jump_delay =
        (pts_seconds - tolerance - (master_seconds + pending_jump_seconds)) / safe_speed;
    let jump_trigger_delay = remaining_audio_seconds.max(0.0) / safe_speed;
    let shortened_delay = jump_trigger_delay.max(post_jump_delay).max(min_wait);
    let shortened_deadline = now + Duration::from_secs_f64(shortened_delay);
    WindowWakeSchedule::WakeAt(base_deadline.min(shortened_deadline))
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
                // 初回未提示（current_frame.is_none）または一時停止中のシーク後 1 枚・コマ送りのみ即時反映し、
                // 通常の一時停止中に遅れて届いた映像フレームによる追いつき再描画を抑止する。
                let device_recovery_healthy = self.is_device_recovery_healthy();
                let window_hidden = self.is_window_hidden();
                if !device_recovery_healthy || window_hidden {
                    return;
                }
                let paused = self.link.playback_paused();
                let has_current_frame = self.current_frame.is_some();
                let (seek_frame_pending, step_pending) = if paused {
                    let seek_pending =
                        self.last_consumed_seek_revision != Some(self.link.seek_revision());
                    let step = self
                        .link
                        .playback()
                        .0
                        .as_ref()
                        .is_some_and(|v| v.has_step_frame());
                    (seek_pending, step)
                } else {
                    (false, false)
                };
                if should_request_redraw_on_frame_arrived(
                    device_recovery_healthy,
                    window_hidden,
                    paused,
                    has_current_frame,
                    seek_frame_pending,
                    step_pending,
                ) {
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
        // clear_playback 後（session_reconnecting 中等）は media 不在で playback_paused() が true になるため、
        // 再生対象メディアが存在するときの一時停止および EOF のみ一時バッジ（Buffering / Reconnecting）を抑止する。
        // （メディア保持中の一時停止下での demux_reconnecting も設計上 Hidden へ抑止し、Error のみ即時表示する。）
        let suppress_transient_badge = (has_media && paused) || eof_reached;
        let mut status_badge_deadline = self.sync_and_apply_status_badge(
            Instant::now(),
            hidden,
            suppress_transient_badge,
            generation,
        );
        if let Some((_, emitted_rev)) = self.pending_seek_preview {
            if self.link.seek_revision() != emitted_rev {
                self.pending_seek_preview = None;
                if !hidden && self.overlay_visible {
                    self.request_overlay_repaint_if_changed();
                }
            }
        }
        self.sync_overlay_snapshot_revision(hidden);
        let mut step_pending = video.as_ref().is_some_and(|video| video.has_step_frame());
        if hidden && (playing || step_pending) {
            if let Some(video) = video.as_ref() {
                self.sync_current_frame_generation(generation);
                let seek_revision = self.link.seek_revision();
                let drained = if playing {
                    video.take_latest_due_frame(master_seconds)
                } else {
                    video.take_due_frame(master_seconds)
                };
                if let Some(frame) = drained {
                    self.current_frame = Some(frame);
                    self.current_frame_presented = false;
                    self.last_consumed_seek_revision = Some(seek_revision);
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
        let pending_clock_jump = audio.as_ref().and_then(|playback| {
            let stream = playback.streaming_buffer()?;
            let (boundary_frame, pending_ns) = stream.peek_pending_clock_jump()?;
            let remaining_frames = boundary_frame.saturating_sub(stream.consumed_frames());
            let sample_rate = f64::from(stream.spec().sample_rate.max(1));
            Some((
                remaining_frames as f64 / sample_rate,
                pending_ns as f64 * 1e-9,
            ))
        });
        let now = Instant::now();
        let base_schedule = window_wake_schedule_with_jump(
            now,
            playing,
            step_pending,
            next_pts,
            master_seconds,
            speed,
            frame_interval,
            pending_clock_jump,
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
        // 2.5 秒のオーバーレイ自動非表示待機や状態バッジのデバウンス／最小表示待機では timeBeginPeriod(1) を有効化しない。
        self.timer_resolution.set_playing(
            matches!(frame_or_resize_schedule, WindowWakeSchedule::WakeAt(_)) || redraw_requested,
        );
        if status_badge_deadline.is_some_and(|d| d <= now) {
            status_badge_deadline =
                self.sync_and_apply_status_badge(now, hidden, suppress_transient_badge, generation);
        }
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
        let badge_merge =
            merge_status_badge_schedule(now, hidden, hide_merge.schedule, status_badge_deadline);
        self.status_badge_deadline = badge_merge.remaining_deadline;
        if badge_merge.expired {
            self.status_badge_deadline =
                self.sync_and_apply_status_badge(now, hidden, suppress_transient_badge, generation);
        }
        let final_schedule = badge_merge.schedule;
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
            (WindowWakeSchedule::Wait, WindowWakeSchedule::WakeAt(oneshot_at)) => {
                let now = Instant::now();
                if oneshot_at <= now {
                    // 同時満了時は状態バッジの確定（表示ならカーソル非表示抑止）を先に行う。
                    let mut next_wait = if self.status_badge_deadline.is_some_and(|d| d <= now) {
                        self.sync_and_apply_status_badge(
                            now,
                            hidden,
                            suppress_transient_badge,
                            generation,
                        )
                    } else {
                        self.status_badge_deadline
                    };
                    if self.overlay_hide_deadline.is_some_and(|d| d <= now) {
                        self.overlay_hide_deadline = None;
                        self.hide_overlay_on_deadline_expired(hidden);
                    } else if let Some(hide_at) = self.overlay_hide_deadline {
                        next_wait = Some(next_wait.map_or(hide_at, |cur| cur.min(hide_at)));
                    }
                    match next_wait {
                        Some(deadline) => {
                            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                        }
                        None => event_loop.set_control_flow(ControlFlow::Wait),
                    }
                } else {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(oneshot_at));
                }
            }
        }
    }
}

impl PlayerWindowApp {
    /// `about_to_wait()` から呼ばれるオーバレイスナップショット更新同期。
    /// `validate_open_popover_for_size` の自動閉鎖で `overlay_visible` が `true -> false` へ
    /// 遷移した場合も再描画を要求し、閉じたポップオーバーが画面へ残留するのを防ぐ。
    pub(super) fn sync_overlay_snapshot_revision(&mut self, hidden: bool) {
        let snapshot_rev = self.link.overlay_snapshot_revision();
        if snapshot_rev == self.last_seen_overlay_snapshot_revision {
            return;
        }
        self.last_seen_overlay_snapshot_revision = snapshot_rev;
        let was_overlay_visible = self.overlay_visible;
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
        if !hidden
            && (was_overlay_visible
                || self.overlay_visible
                || self.active_status_badge() != PlaybackStatusBadge::None)
        {
            self.request_overlay_repaint_if_changed();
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
