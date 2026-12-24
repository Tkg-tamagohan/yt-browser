use std::time::{Duration, Instant};

#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
#[cfg(not(windows))]
use winit::window::ResizeDirection;
use winit::window::{CursorIcon, Fullscreen, Window, WindowLevel};

#[cfg(windows)]
use crate::overlay::{
    compute_control_bar_layout, hit_test_window_with_context, is_pos_in_window,
    quantize_duration_sec, quantize_position_sec, seek_ratio_at_x, ControlWidget, HitTestContext,
    HitZone,
};
use crate::overlay::{effective_overlay_scale, ResizeEdge};

#[cfg(not(windows))]
use super::geometry::should_clear_hover_after_geometry_change;
#[cfg(windows)]
use super::geometry::{
    apply_geometry_to_window, compute_dar_resize_rect, compute_proportional_move_position,
    cursor_icon_for_hit, OVERLAY_AUTO_HIDE_DELAY,
};
use super::geometry::{
    clamp_position_right_bottom, compute_size_for_reference_area, resolve_geometry_position,
    sanitize_scale, select_current_monitor, select_geometry_monitor, should_apply_window_level,
    should_reapply_topmost_on_fullscreen_exit, PixelRect,
};
use super::link::{parse_geometry, GeometrySpec, WindowControlState};
use super::PlayerWindowApp;

#[cfg(not(windows))]
pub(super) fn resize_edge_to_winit(edge: ResizeEdge) -> ResizeDirection {
    match edge {
        ResizeEdge::North => ResizeDirection::North,
        ResizeEdge::South => ResizeDirection::South,
        ResizeEdge::East => ResizeDirection::East,
        ResizeEdge::West => ResizeDirection::West,
        ResizeEdge::NorthEast => ResizeDirection::NorthEast,
        ResizeEdge::NorthWest => ResizeDirection::NorthWest,
        ResizeEdge::SouthEast => ResizeDirection::SouthEast,
        ResizeEdge::SouthWest => ResizeDirection::SouthWest,
    }
}

#[cfg(windows)]
pub(super) fn win32_hwnd(window: &Window) -> Option<windows_sys::Win32::Foundation::HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as *mut std::ffi::c_void),
        _ => None,
    }
}

#[cfg(windows)]
pub(super) fn win32_cursor_pos() -> Option<(i32, i32)> {
    let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    // SAFETY: 有効なスタック上の POINT へのポインタを渡すだけ。
    let ok = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) };
    (ok != 0).then_some((pt.x, pt.y))
}

#[cfg(windows)]
pub(super) fn win32_window_rect(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<PixelRect> {
    let mut rect = windows_sys::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: 有効な HWND とスタック上の RECT ポインタを渡す。
    let ok = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect) };
    (ok != 0).then_some(PixelRect {
        x: rect.left,
        y: rect.top,
        width: (rect.right - rect.left).max(1),
        height: (rect.bottom - rect.top).max(1),
    })
}

#[cfg(windows)]
pub(super) fn win32_frame_extra(
    hwnd: windows_sys::Win32::Foundation::HWND,
    outer: PixelRect,
) -> (i32, i32) {
    let mut client = windows_sys::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: 有効な HWND とスタック上の RECT ポインタを渡す。
    let ok =
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client) };
    if ok == 0 {
        return (0, 0);
    }
    let cw = (client.right - client.left).max(0);
    let ch = (client.bottom - client.top).max(0);
    ((outer.width - cw).max(0), (outer.height - ch).max(0))
}

#[cfg(windows)]
pub(super) fn win32_work_area(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<PixelRect> {
    use windows::Win32::Foundation::HWND as WinHwnd;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    // SAFETY: Win32 GDI のモニター情報取得。サイズフィールドを明示設定して呼び出す。
    unsafe {
        let hmon = MonitorFromWindow(WinHwnd(hwnd), MONITOR_DEFAULTTONEAREST);
        if hmon.0.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut info).as_bool() {
            return None;
        }
        let r = info.rcWork;
        Some(PixelRect {
            x: r.left,
            y: r.top,
            width: (r.right - r.left).max(1),
            height: (r.bottom - r.top).max(1),
        })
    }
}

#[cfg(windows)]
pub(super) fn win32_set_capture(hwnd: windows_sys::Win32::Foundation::HWND) {
    // SAFETY: 自スレッド所有のウィンドウ HWND へマウスキャプチャを設定する。
    unsafe {
        windows_sys::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
    }
}

#[cfg(windows)]
pub(super) fn win32_release_capture() {
    // SAFETY: 自スレッドのマウスキャプチャを解放する。未保持時も安全。
    unsafe {
        windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
    }
}

#[cfg(windows)]
pub(super) fn win32_set_window_pos_move(
    hwnd: windows_sys::Win32::Foundation::HWND,
    x: i32,
    y: i32,
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    };
    // SAFETY: 単一 SetWindowPos 呼び出しで移動のみ適用する。
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
pub(super) fn win32_set_window_pos_rect(
    hwnd: windows_sys::Win32::Foundation::HWND,
    rect: PixelRect,
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};
    // SAFETY: 単一 SetWindowPos 呼び出しで座標と寸法を同時適用する。
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            rect.x,
            rect.y,
            rect.width.max(1),
            rect.height.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
pub(super) fn win32_reapply_topmost(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };
    // SAFETY: 自スレッド所有のウィンドウ HWND へ HWND_TOPMOST を直接再適用する。
    // winit 0.30 の set_window_level は内部 WindowFlags 差分が空のとき SetWindowPos を
    // 省略するため、フルスクリーン解除時の最前面維持には Win32 API を直接呼ぶ必要がある。
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
#[derive(Clone, Copy)]
pub(super) enum ActiveWindowDrag {
    Move {
        hwnd: windows_sys::Win32::Foundation::HWND,
        grab_ratio: (f64, f64),
    },
    Resize {
        hwnd: windows_sys::Win32::Foundation::HWND,
        edge: ResizeEdge,
        start_outer: PixelRect,
        frame_extra: (i32, i32),
        start_cursor: (i32, i32),
        dar: f64,
        scale_factor: f64,
        work_area: PixelRect,
    },
}

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
    fn timeEndPeriod(uperiod: u32) -> u32;
}

/// 再生中のみ Windows のタイマー分解能を 1ms へ引き上げ、
/// 一時停止・待機・終了時に即時解除してアイドル電力を損なわない RAII ガード。
#[derive(Default)]
pub(super) struct PlaybackTimerResolution {
    active: bool,
}

impl PlaybackTimerResolution {
    pub(super) fn set_playing(&mut self, playing: bool) {
        if self.active == playing {
            return;
        }
        #[cfg(windows)]
        // SAFETY: winmm の timeBeginPeriod / timeEndPeriod は対で呼ぶだけでメモリ安全性へ影響しない。
        unsafe {
            if playing {
                if timeBeginPeriod(1) == 0 {
                    self.active = true;
                }
            } else {
                timeEndPeriod(1);
                self.active = false;
            }
        }
        #[cfg(not(windows))]
        {
            self.active = playing;
        }
    }
}

impl Drop for PlaybackTimerResolution {
    fn drop(&mut self) {
        self.set_playing(false);
    }
}

fn apply_win32_execution_state(keep_awake: bool) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Power::{
            SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
        };
        let flags = if keep_awake {
            ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: 呼び出し元スレッドの実行状態フラグを更新するだけでメモリ安全性へ影響しない。
        unsafe { SetThreadExecutionState(flags) != 0 }
    }
    #[cfg(not(windows))]
    {
        let _ = keep_awake;
        true
    }
}

/// 再生中のみ Windows の画面消灯・システムスリープを抑止し、
/// 一時停止・バッファ待機・EOF・終了時に即時解除する RAII ガード。
/// `SetThreadExecutionState` はスレッド親和性を持つため、窓スレッド専用で保持する。
pub(super) struct PlaybackExecutionState<F = fn(bool) -> bool>
where
    F: FnMut(bool) -> bool,
{
    active: bool,
    applier: F,
}

impl Default for PlaybackExecutionState<fn(bool) -> bool> {
    fn default() -> Self {
        Self {
            active: false,
            applier: apply_win32_execution_state,
        }
    }
}

impl<F> PlaybackExecutionState<F>
where
    F: FnMut(bool) -> bool,
{
    #[cfg(test)]
    pub(super) fn with_applier(applier: F) -> Self {
        Self {
            active: false,
            applier,
        }
    }

    #[cfg(test)]
    pub(super) fn is_active(&self) -> bool {
        self.active
    }

    pub(super) fn set_active(&mut self, active: bool) {
        if self.active == active {
            return;
        }
        if (self.applier)(active) {
            self.active = active;
        } else if active {
            tracing::warn!("SetThreadExecutionState によるスリープ抑止の有効化に失敗しました");
        } else {
            tracing::warn!("SetThreadExecutionState によるスリープ抑止の解除に失敗しました");
            self.active = false;
        }
    }
}

impl<F> Drop for PlaybackExecutionState<F>
where
    F: FnMut(bool) -> bool,
{
    fn drop(&mut self) {
        self.set_active(false);
    }
}

impl PlayerWindowApp {
    pub(super) fn current_work_area(&self, window: &Window) -> Option<PixelRect> {
        #[cfg(windows)]
        {
            win32_hwnd(window).and_then(win32_work_area)
        }
        #[cfg(not(windows))]
        {
            window.current_monitor().map(|monitor| {
                let pos = monitor.position();
                let size = monitor.size();
                PixelRect {
                    x: pos.x,
                    y: pos.y,
                    width: (size.width as i32).max(1),
                    height: (size.height as i32).max(1),
                }
            })
        }
    }

    pub(super) fn current_frame_extra(&self, window: &Window) -> (i32, i32) {
        #[cfg(windows)]
        {
            win32_hwnd(window)
                .and_then(|hwnd| win32_window_rect(hwnd).map(|r| win32_frame_extra(hwnd, r)))
                .unwrap_or((0, 0))
        }
        #[cfg(not(windows))]
        {
            let _ = window;
            (0, 0)
        }
    }

    pub(super) fn is_dragging(&self) -> bool {
        #[cfg(windows)]
        {
            self.active_drag.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    pub(super) fn release_button_capture(&mut self) {
        #[cfg(windows)]
        if self.button_capture_active {
            self.button_capture_active = false;
            win32_release_capture();
        }
    }

    #[cfg(not(windows))]
    pub(super) fn request_programmatic_inner_size(&mut self, window: &Window, cw: u32, ch: u32) {
        let target = PhysicalSize::new(cw.max(1), ch.max(1));
        if window.inner_size() == target {
            self.pending_dar_correction = None;
            self.last_inner_size = Some((target.width, target.height));
            return;
        }
        match window.request_inner_size(target) {
            Some(actual) => {
                // 同期返却後にも `WindowEvent::Resized(actual)` が配送される環境があるため、
                // 期待寸法を保持して後続イベントでの `reference_area_px` 上書きを防ぐ。
                self.pending_dar_correction = Some((actual.width, actual.height));
                self.last_inner_size = Some((actual.width, actual.height));
            }
            None => {
                self.pending_dar_correction = Some((target.width, target.height));
            }
        }
    }

    /// モード遷移・geometry 再適用・DAR 追従リサイズで窓位置や寸法が変わった直後に、
    /// 残留ホバー／オーバーレイ表示を実カーソル状態と再同期する。
    pub(super) fn sync_hover_after_window_geometry_change(
        &mut self,
        window: &Window,
        mode_changed: bool,
    ) {
        if !self.overlay_visible && self.last_cursor_logical.is_none() {
            return;
        }
        #[cfg(windows)]
        {
            let _ = mode_changed;
            self.sync_hover_from_win32_cursor(window);
        }
        #[cfg(not(windows))]
        {
            let scale = effective_overlay_scale(sanitize_scale(window.scale_factor()));
            let inner = window.inner_size();
            let win_size_logical = (
                f64::from(inner.width) / scale,
                f64::from(inner.height) / scale,
            );
            if should_clear_hover_after_geometry_change(
                mode_changed,
                self.last_cursor_logical,
                win_size_logical,
                self.pressed_button.is_some()
                    || self.pressed_control.is_some()
                    || self.pressed_popover_item.is_some()
                    || self.active_control_drag.is_some(),
            ) {
                self.last_cursor_logical = None;
                self.clear_overlay_state_without_repaint();
                window.set_cursor(CursorIcon::Default);
                self.request_overlay_repaint_if_changed();
            } else {
                self.validate_open_popover_for_size(win_size_logical, scale, inner.width);
                self.request_overlay_repaint_if_changed();
            }
        }
    }

    #[cfg(windows)]
    pub(super) fn sync_hover_from_win32_cursor(&mut self, window: &Window) {
        let Some((cx, cy)) = win32_cursor_pos() else {
            return;
        };
        let Ok(inner_pos) = window.inner_position() else {
            return;
        };
        let scale = effective_overlay_scale(sanitize_scale(window.scale_factor()));
        let inner = window.inner_size();
        let win_size_logical = (
            f64::from(inner.width) / scale,
            f64::from(inner.height) / scale,
        );
        let pos_logical = (
            f64::from(cx - inner_pos.x) / scale,
            f64::from(cy - inner_pos.y) / scale,
        );
        let in_window = is_pos_in_window(pos_logical, win_size_logical);
        self.last_cursor_logical = in_window.then_some(pos_logical);
        self.validate_open_popover_for_size(win_size_logical, scale, inner.width);
        let state = self.link.window_control_state();
        let snap = self.link.overlay_snapshot();
        let position_sec = quantize_position_sec(self.current_playback_position_seconds());
        let duration_sec = quantize_duration_sec(snap.duration);
        let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
        let has_active_interaction = self.pressed_button.is_some()
            || self.pressed_control.is_some()
            || self.pressed_popover_item.is_some()
            || self.active_control_drag.is_some()
            || self.open_popover.is_some();
        let want_visible = in_window || has_active_interaction;
        let popover_layout = self.current_popover_layout(win_size_logical, &snap, has_hour);
        let hit = if in_window {
            hit_test_window_with_context(
                pos_logical,
                &HitTestContext {
                    window_size_logical: win_size_logical,
                    overlay_visible: want_visible,
                    fullscreen: state.fullscreen,
                    maximized: state.maximized,
                    is_live: snap.is_live,
                    has_hour,
                    popover: popover_layout.as_ref(),
                },
            )
        } else {
            HitZone::VideoCanvas
        };
        window.set_cursor(if in_window {
            cursor_icon_for_hit(hit)
        } else {
            CursorIcon::Default
        });
        self.overlay_visible = want_visible;
        self.hovered_button = match hit {
            HitZone::TitleBarButton(button) if in_window => Some(button),
            _ => None,
        };
        self.hovered_control = match hit {
            HitZone::ControlBarWidget(widget) if in_window => Some(widget),
            _ => None,
        };
        self.hovered_popover_item = match hit {
            HitZone::PopoverItem(id) if in_window => Some(id),
            _ => None,
        };
        self.hover_seek_preview = if in_window
            && !snap.is_live
            && hit == HitZone::ControlBarWidget(ControlWidget::SeekTrack)
        {
            snap.duration
                .filter(|d| d.is_finite() && *d > 0.0)
                .and_then(|dur| {
                    compute_control_bar_layout(win_size_logical, false, has_hour)
                        .and_then(|l| l.widget_rect(ControlWidget::SeekTrack))
                        .map(|track| {
                            let ratio = seek_ratio_at_x(track, pos_logical.0);
                            let sec = quantize_position_sec(ratio * dur);
                            let x_px = (pos_logical.0 * scale)
                                .round()
                                .clamp(0.0, f64::from(inner.width))
                                as u32;
                            (sec, x_px)
                        })
                })
        } else {
            None
        };
        self.overlay_hide_deadline = if !want_visible
            || has_active_interaction
            || (in_window && hit.suppresses_auto_hide())
            || self.active_status_badge() != crate::model::PlaybackStatusBadge::None
        {
            None
        } else {
            Some(Instant::now() + OVERLAY_AUTO_HIDE_DELAY)
        };
        self.request_overlay_repaint_if_changed();
    }

    pub(super) fn flush_pending_drag(&mut self, force: bool) {
        #[cfg(windows)]
        {
            let Some(drag) = self.active_drag else {
                return;
            };
            match drag {
                ActiveWindowDrag::Move { hwnd, grab_ratio } => {
                    if let Some(next_rect) = self.drag_coalescer.take_update(force, || {
                        let cursor_px = win32_cursor_pos()?;
                        let cur_rect = win32_window_rect(hwnd)?;
                        let (new_x, new_y) = compute_proportional_move_position(
                            cursor_px,
                            grab_ratio,
                            (cur_rect.width, cur_rect.height),
                        );
                        Some(PixelRect {
                            x: new_x,
                            y: new_y,
                            width: cur_rect.width,
                            height: cur_rect.height,
                        })
                    }) {
                        win32_set_window_pos_move(hwnd, next_rect.x, next_rect.y);
                        // about_to_wait 内の同期 SetWindowPos では winit 0.30 が WindowEvent::Moved を
                        // event_buffer へ退避し ControlFlow::Wait へ入る場合があるため、ここで HMONITOR
                        // 変化を即時評価する（後続 Moved 配送時は HMONITOR 不変で二重プローブを抑止）。
                        self.handle_moved();
                    }
                }
                ActiveWindowDrag::Resize {
                    hwnd,
                    edge,
                    start_outer,
                    frame_extra,
                    start_cursor,
                    dar,
                    scale_factor,
                    work_area,
                } => {
                    if let Some(next_rect) = self.drag_coalescer.take_update(force, || {
                        let cursor_px = win32_cursor_pos()?;
                        Some(compute_dar_resize_rect(
                            edge,
                            start_outer,
                            frame_extra,
                            start_cursor,
                            cursor_px,
                            dar,
                            scale_factor,
                            work_area,
                        ))
                    }) {
                        win32_set_window_pos_rect(hwnd, next_rect);
                        self.handle_moved();
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = force;
        }
    }

    pub(super) fn end_active_drag(&mut self, update_reference_area: bool) {
        #[cfg(windows)]
        {
            self.drag_coalescer.reset();
            let was_resize = matches!(self.active_drag, Some(ActiveWindowDrag::Resize { .. }));
            if self.active_drag.take().is_some() {
                win32_release_capture();
                if update_reference_area && was_resize {
                    if let Some(window) = self.window.as_ref() {
                        let inner = window.inner_size();
                        if inner.width > 0 && inner.height > 0 {
                            self.reference_area_px =
                                f64::from(inner.width) * f64::from(inner.height);
                        }
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = update_reference_area;
        }
    }

    /// `reference_area_px` を変えずに、指定 DAR へ面積不変リサイズし作業領域の右・下端はみ出しのみクランプする。
    pub(super) fn apply_dar_size_for_current_area(
        &mut self,
        window: &Window,
        dar: f64,
        anchor_pos: Option<PhysicalPosition<i32>>,
    ) {
        let scale = sanitize_scale(window.scale_factor());
        let work_area = self.current_work_area(window);
        let frame_extra = self.current_frame_extra(window);
        let (cw, ch) = compute_size_for_reference_area(
            self.reference_area_px,
            dar,
            scale,
            work_area,
            frame_extra,
        );
        let outer_w = cw as i32 + frame_extra.0;
        let outer_h = ch as i32 + frame_extra.1;
        let base_pos = anchor_pos
            .or_else(|| window.outer_position().ok())
            .map(|p| (p.x, p.y));
        let target_pos = match (base_pos, work_area) {
            (Some(pos), Some(work)) => {
                Some(clamp_position_right_bottom(pos, (outer_w, outer_h), work))
            }
            (Some(pos), None) => Some(pos),
            (None, _) => None,
        };

        #[cfg(windows)]
        if let (Some(hwnd), Some((x, y))) = (win32_hwnd(window), target_pos) {
            win32_set_window_pos_rect(
                hwnd,
                PixelRect {
                    x,
                    y,
                    width: outer_w,
                    height: outer_h,
                },
            );
            self.sync_hover_after_window_geometry_change(window, false);
            return;
        }

        #[cfg(not(windows))]
        self.request_programmatic_inner_size(window, cw, ch);
        #[cfg(windows)]
        let _ = window.request_inner_size(PhysicalSize::new(cw, ch));
        if let Some((x, y)) = target_pos {
            window.set_outer_position(PhysicalPosition::new(x, y));
        }
        self.sync_hover_after_window_geometry_change(window, false);
    }

    /// IPC が更新した desired state をイベントループ側の実ウィンドウへ適用する。
    /// winit の窓操作をイベントループ所有側へ寄せるため、IPC スレッドから直接触らない。
    pub(super) fn apply_window_state(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let control_revision = self.link.window_control_revision();
        let geometry_revision = self.link.geometry_revision();
        let desired = self.link.window_control_state();
        let previous = self.applied_window_state.clone().unwrap_or_default();
        let screen_index = self.screen_index;
        let apply_fullscreen = |window: &Window| {
            let monitor = desired
                .fullscreen
                .then(|| select_current_monitor(event_loop, window, screen_index))
                .flatten();
            window.set_fullscreen(
                desired
                    .fullscreen
                    .then_some(Fullscreen::Borderless(monitor)),
            );
        };
        // Windows では maximize 解除の ShowWindow が後から走ると fullscreen の
        // SetWindowPos を元サイズへ戻す。したがって全画面へ入るときは maximize を先に
        // 解き、全画面から出るときは fullscreen 解除を先に適用する。
        let mode_command_changed =
            previous.fullscreen != desired.fullscreen || previous.maximized != desired.maximized;
        if mode_command_changed {
            self.pending_mode_change = Some(Instant::now());
        }
        let entering_fullscreen = !previous.fullscreen && desired.fullscreen;
        let exiting_fullscreen = previous.fullscreen && !desired.fullscreen;
        if entering_fullscreen {
            self.end_active_drag(false);
            update_pre_fullscreen_pos_on_enter(
                &mut self.pre_fullscreen_pos,
                previous.maximized,
                window.outer_position().ok(),
            );
        }
        if exiting_fullscreen {
            apply_fullscreen(&window);
        }
        if previous.maximized != desired.maximized {
            window.set_maximized(desired.maximized);
        }
        if entering_fullscreen {
            apply_fullscreen(&window);
        }
        if should_apply_window_level(previous.ontop, desired.ontop, exiting_fullscreen) {
            window.set_window_level(if desired.ontop {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        }
        if previous.border != desired.border {
            window.set_decorations(desired.border);
        }
        // geometry は全画面・最大化中に変更されることがある。その場合は実ウィンドウへ
        // 適用せず、通常窓へ戻った時点で保留分を適用する。また同一文字列の再整列（Tile）も
        // 手動移動・リサイズ後に確実に再適用するため、文字列比較ではなく世代番号で判定する。
        // 空 geometry は指定解除であり、ytb-player の既定配置（640x360 の中央）へ戻す。
        let mut applied_new_geometry = false;
        if self.applied_geometry_revision != Some(geometry_revision)
            && !desired.fullscreen
            && !desired.maximized
        {
            match desired.geometry.as_deref() {
                Some(value) => {
                    if let Ok(Some(spec)) = parse_geometry(value) {
                        let monitor = if self.initial_placement_done {
                            select_current_monitor(event_loop, &window, self.screen_index)
                        } else {
                            select_geometry_monitor(event_loop, &window, self.screen_index)
                        };
                        #[cfg(not(windows))]
                        {
                            self.request_programmatic_inner_size(&window, spec.width, spec.height);
                            if spec.x.is_some() || spec.y.is_some() {
                                if let Some(monitor) = monitor.as_ref() {
                                    window.set_outer_position(resolve_geometry_position(
                                        spec, monitor,
                                    ));
                                }
                            }
                        }
                        #[cfg(windows)]
                        apply_geometry_to_window(&window, spec, monitor.as_ref());
                        self.reference_area_px =
                            f64::from(spec.width.max(1)) * f64::from(spec.height.max(1));
                    }
                }
                None => {
                    let spec = GeometrySpec {
                        width: 640,
                        height: 360,
                        x: None,
                        y: None,
                    };
                    let monitor = if self.initial_placement_done {
                        select_current_monitor(event_loop, &window, self.screen_index)
                    } else {
                        select_geometry_monitor(event_loop, &window, self.screen_index)
                    };
                    #[cfg(not(windows))]
                    self.request_programmatic_inner_size(&window, spec.width, spec.height);
                    #[cfg(windows)]
                    let _ = window.request_inner_size(PhysicalSize::new(spec.width, spec.height));
                    if let Some(monitor) = monitor.as_ref() {
                        window.set_outer_position(resolve_geometry_position(spec, monitor));
                    }
                    self.reference_area_px = f64::from(spec.width) * f64::from(spec.height);
                }
            }
            self.applied_geometry_revision = Some(geometry_revision);
            applied_new_geometry = true;
        }
        // フルスクリーン解除時は pre_fullscreen_pos を消費し、最大化復帰または新規 geometry 適用時は破棄する。
        if exiting_fullscreen {
            let restore_pos = take_pre_fullscreen_pos_on_exit(
                &mut self.pre_fullscreen_pos,
                desired.maximized,
                applied_new_geometry,
            );
            if !desired.maximized && !applied_new_geometry {
                let dar = self.current_dar();
                self.apply_dar_size_for_current_area(&window, dar, restore_pos);
            }
        }
        #[cfg(windows)]
        if should_reapply_topmost_on_fullscreen_exit(desired.ontop, exiting_fullscreen) {
            if let Some(hwnd) = win32_hwnd(&window) {
                win32_reapply_topmost(hwnd);
            }
        }
        let visual_state_changed =
            previous.ontop != desired.ontop || previous.fullscreen != desired.fullscreen;
        self.applied_window_state = Some(desired.clone());
        self.sync_actual_window_mode(&window, desired, control_revision);
        if mode_command_changed || applied_new_geometry {
            self.sync_hover_after_window_geometry_change(&window, mode_command_changed);
        }
        if visual_state_changed && self.overlay_visible {
            self.request_overlay_repaint_if_changed();
        }
    }

    /// IPC からの mode 変更が残っていないときだけ、OS/ユーザー操作による実状態を
    /// `WindowControlState` と observer 通知へ反映する。mode 変更直後は winit/OS の
    /// 反映遅延をユーザ操作と誤認しないよう、実状態が desired と一致するまで待つ。
    pub(super) fn sync_actual_window_mode(
        &mut self,
        window: &Window,
        desired: WindowControlState,
        control_revision: u64,
    ) {
        let actual_fullscreen = window.fullscreen().is_some();
        let actual_maximized = window.is_maximized();
        if actual_fullscreen == desired.fullscreen && actual_maximized == desired.maximized {
            self.pending_mode_change = None;
            return;
        }
        let mode_change_pending = self
            .pending_mode_change
            .is_some_and(|started| started.elapsed() < Duration::from_millis(500));
        if mode_change_pending {
            return;
        }
        self.pending_mode_change = None;
        if !self.link.sync_window_mode_if_revision(
            actual_fullscreen,
            actual_maximized,
            control_revision,
        ) {
            return;
        }
        let mut os_exited_fullscreen_with_ontop = false;
        if let Some(applied) = self.applied_window_state.as_mut() {
            os_exited_fullscreen_with_ontop = should_reapply_topmost_on_fullscreen_exit(
                applied.ontop,
                applied.fullscreen && !actual_fullscreen,
            );
            applied.fullscreen = actual_fullscreen;
            applied.maximized = actual_maximized;
        }
        if os_exited_fullscreen_with_ontop {
            window.set_window_level(WindowLevel::AlwaysOnTop);
            #[cfg(windows)]
            if let Some(hwnd) = win32_hwnd(window) {
                win32_reapply_topmost(hwnd);
            }
        }
    }
}

/// フルスクリーン突入時の復帰位置更新。最大化中からの全画面化では古い位置を残さない。
pub(super) fn update_pre_fullscreen_pos_on_enter(
    pre_fullscreen_pos: &mut Option<PhysicalPosition<i32>>,
    previous_maximized: bool,
    outer_position: Option<PhysicalPosition<i32>>,
) {
    *pre_fullscreen_pos = if previous_maximized {
        None
    } else {
        outer_position
    };
}

/// フルスクリーン解除時の復帰位置消費。最大化復帰または新規 geometry 適用時は破棄する。
pub(super) fn take_pre_fullscreen_pos_on_exit(
    pre_fullscreen_pos: &mut Option<PhysicalPosition<i32>>,
    desired_maximized: bool,
    applied_new_geometry: bool,
) -> Option<PhysicalPosition<i32>> {
    let restore_pos = pre_fullscreen_pos.take();
    if desired_maximized || applied_new_geometry {
        None
    } else {
        restore_pos
    }
}
