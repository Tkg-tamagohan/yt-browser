#[cfg(not(windows))]
use std::time::Duration;

use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, ModifiersState};
use winit::window::CursorIcon;

use crate::overlay::{
    hit_test_window, is_pos_in_window, HitZone, TitleBarButton, RIGHT_CLICK_SLOP_LOGICAL,
    TITLE_BAR_HEIGHT_LOGICAL,
};

#[cfg(not(windows))]
use super::borderless_win32::resize_edge_to_winit;
#[cfg(windows)]
use super::borderless_win32::{
    win32_cursor_pos, win32_frame_extra, win32_hwnd, win32_set_capture, win32_set_window_pos_move,
    win32_set_window_pos_rect, win32_window_rect, win32_work_area, ActiveWindowDrag,
};
#[cfg(windows)]
use super::geometry::{compute_dar_resize_rect, compute_proportional_move_position, PixelRect};
#[cfg(not(windows))]
use super::geometry::{
    compute_non_windows_dar_corrected_size, decide_non_windows_resize_action,
    NonWindowsResizeAction,
};
use super::geometry::{cursor_icon_for_hit, sanitize_scale};
use super::link::WindowInputEvent;
use super::PlayerWindowApp;

pub(super) fn mouse_wheel_volume_ticks(delta: MouseScrollDelta) -> f64 {
    match delta {
        MouseScrollDelta::LineDelta(_, y) => f64::from(y),
        MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => y / 30.0,
    }
}

pub(super) fn unmodified_frame_step_key(
    key: &str,
    modifiers: ModifiersState,
) -> Option<WindowInputEvent> {
    if !modifiers.is_empty() {
        return None;
    }
    match key {
        "," => Some(WindowInputEvent::SilentFrameBackStep),
        "." => Some(WindowInputEvent::SilentFrameStep),
        _ => None,
    }
}

/// 右クリック一時停止の押下〜解放状態機械（タイトルバー抑止・5 px スロップ判定）。
#[derive(Debug, Default, Clone, Copy)]
pub struct RightClickPauseTracker {
    press_origin_logical: Option<(f64, f64)>,
}

impl RightClickPauseTracker {
    pub fn on_press(&mut self, zone: HitZone, pos_logical: (f64, f64), left_drag_active: bool) {
        if !left_drag_active && zone == HitZone::VideoCanvas {
            self.press_origin_logical = Some(pos_logical);
        } else {
            self.press_origin_logical = None;
        }
    }

    pub fn on_move(&mut self, pos_logical: (f64, f64)) {
        if let Some(origin) = self.press_origin_logical {
            if (pos_logical.0 - origin.0).hypot(pos_logical.1 - origin.1) > RIGHT_CLICK_SLOP_LOGICAL
            {
                self.press_origin_logical = None;
            }
        }
    }

    pub fn on_release(
        &mut self,
        zone: HitZone,
        pos_logical: (f64, f64),
        left_drag_active: bool,
    ) -> bool {
        let Some(origin) = self.press_origin_logical.take() else {
            return false;
        };
        if left_drag_active || zone != HitZone::VideoCanvas {
            return false;
        }
        (pos_logical.0 - origin.0).hypot(pos_logical.1 - origin.1) <= RIGHT_CLICK_SLOP_LOGICAL
    }

    pub fn cancel(&mut self) {
        self.press_origin_logical = None;
    }
}

impl PlayerWindowApp {
    pub(super) fn handle_resized(&mut self, size: PhysicalSize<u32>) {
        if size.width > 0 && size.height > 0 {
            #[cfg(not(windows))]
            {
                let state = self.link.window_control_state();
                let actual_fs_or_max = self
                    .window
                    .as_ref()
                    .is_some_and(|w| w.fullscreen().is_some() || w.is_maximized());
                let mode_change_pending = self
                    .pending_mode_change
                    .is_some_and(|started| started.elapsed() < Duration::from_millis(500));
                let has_known_video_dar =
                    self.current_frame.is_some() || self.last_video_dar.is_some();
                match decide_non_windows_resize_action(
                    self.pending_dar_correction,
                    (size.width, size.height),
                    state.fullscreen || state.maximized || actual_fs_or_max,
                    mode_change_pending,
                    has_known_video_dar,
                ) {
                    NonWindowsResizeAction::ConsumeProgrammatic => {
                        self.pending_dar_correction = None;
                        self.last_inner_size = Some((size.width, size.height));
                    }
                    NonWindowsResizeAction::IgnoreModeTransition => {
                        // 全画面・最大化・モード遷移中は pending_dar_correction /
                        // last_inner_size / reference_area_px を汚染しない。
                    }
                    NonWindowsResizeAction::RecordWithoutDarCorrection => {
                        self.pending_dar_correction = None;
                        self.last_inner_size = Some((size.width, size.height));
                    }
                    NonWindowsResizeAction::ApplyUserResize => {
                        self.pending_dar_correction = None;
                        let prev_size = self.last_inner_size;
                        self.last_inner_size = Some((size.width, size.height));
                        let dar = self.current_dar();
                        if let Some(window) = self.window.clone() {
                            let scale = sanitize_scale(window.scale_factor());
                            let work_area = self.current_work_area(&window);
                            if let Some((cw, ch)) = compute_non_windows_dar_corrected_size(
                                prev_size,
                                (size.width, size.height),
                                dar,
                                scale,
                                work_area,
                            ) {
                                self.request_programmatic_inner_size(&window, cw, ch);
                                self.reference_area_px = f64::from(cw) * f64::from(ch);
                            } else {
                                self.reference_area_px =
                                    f64::from(size.width) * f64::from(size.height);
                            }
                        }
                    }
                }
            }
            // 高ポーリングレートでの連続ドラッグリサイズを 1 フレーム 1 回へコアレスする。
            self.pending_resize = Some((size.width, size.height));
            self.force_repaint = true;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    pub(super) fn handle_moved(&mut self) {
        #[cfg(windows)]
        if let (Some(surface), Some(renderer)) = (self.surface.as_mut(), self.renderer.as_ref()) {
            surface.refresh_capabilities(renderer);
            self.force_repaint = true;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    pub(super) fn handle_cursor_moved(&mut self, position: PhysicalPosition<f64>) {
        #[cfg(windows)]
        if let Some(drag) = self.active_drag.as_ref() {
            if let Some(cursor_px) = win32_cursor_pos() {
                match *drag {
                    ActiveWindowDrag::Move { hwnd, grab_ratio } => {
                        if let Some(cur_rect) = win32_window_rect(hwnd) {
                            let (new_x, new_y) = compute_proportional_move_position(
                                cursor_px,
                                grab_ratio,
                                (cur_rect.width, cur_rect.height),
                            );
                            win32_set_window_pos_move(hwnd, new_x, new_y);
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
                        let next_rect = compute_dar_resize_rect(
                            edge,
                            start_outer,
                            frame_extra,
                            start_cursor,
                            cursor_px,
                            dar,
                            scale_factor,
                            work_area,
                        );
                        win32_set_window_pos_rect(hwnd, next_rect);
                    }
                }
            }
            return;
        }

        let Some(window) = self.window.as_ref() else {
            return;
        };
        let scale = sanitize_scale(window.scale_factor());
        let inner = window.inner_size();
        let win_size_logical = (
            f64::from(inner.width) / scale,
            f64::from(inner.height) / scale,
        );
        let pos_logical = (position.x / scale, position.y / scale);
        self.right_click_tracker.on_move(pos_logical);
        let in_window = is_pos_in_window(pos_logical, win_size_logical);
        self.last_cursor_logical = in_window.then_some(pos_logical);
        let state = self.link.window_control_state();
        let in_title_bar = in_window && pos_logical.1 <= TITLE_BAR_HEIGHT_LOGICAL;
        let want_visible = in_title_bar || self.pressed_button.is_some();
        let hit = if in_window {
            hit_test_window(
                pos_logical,
                win_size_logical,
                want_visible,
                state.fullscreen,
                state.maximized,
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
        self.request_overlay_repaint_if_changed();
    }

    pub(super) fn handle_cursor_left(&mut self) {
        if self.is_dragging() {
            return;
        }
        self.last_cursor_logical = None;
        self.right_click_tracker.cancel();
        self.hovered_button = None;
        if self.pressed_button.is_none() {
            self.overlay_visible = false;
        }
        self.request_overlay_repaint_if_changed();
    }

    pub(super) fn handle_mouse_input(
        &mut self,
        event_loop: &ActiveEventLoop,
        state: ElementState,
        button: MouseButton,
    ) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let scale = sanitize_scale(window.scale_factor());
        let inner = window.inner_size();
        let win_size_logical = (
            f64::from(inner.width) / scale,
            f64::from(inner.height) / scale,
        );
        let ctrl = self.link.window_control_state();
        let in_window_pos = self
            .last_cursor_logical
            .filter(|&pos| is_pos_in_window(pos, win_size_logical));
        let hit = in_window_pos.map(|pos| {
            hit_test_window(
                pos,
                win_size_logical,
                self.overlay_visible,
                ctrl.fullscreen,
                ctrl.maximized,
            )
        });

        match (button, state) {
            (MouseButton::Left, ElementState::Pressed) => {
                self.right_click_tracker.cancel();
                let Some(hit) = hit else {
                    return;
                };
                match hit {
                    HitZone::TitleBarButton(btn) => {
                        self.pressed_button = Some(btn);
                        self.hovered_button = Some(btn);
                        #[cfg(windows)]
                        if let Some(hwnd) = win32_hwnd(&window) {
                            win32_set_capture(hwnd);
                            self.button_capture_active = true;
                        }
                        self.request_overlay_repaint_if_changed();
                    }
                    HitZone::Resize(edge) => {
                        self.pressed_button = None;
                        self.release_button_capture();
                        if !ctrl.fullscreen && !ctrl.maximized {
                            #[cfg(windows)]
                            if let (Some(hwnd), Some(start_cursor)) =
                                (win32_hwnd(&window), win32_cursor_pos())
                            {
                                if let Some(start_outer) = win32_window_rect(hwnd) {
                                    let frame_extra = win32_frame_extra(hwnd, start_outer);
                                    let work_area = win32_work_area(hwnd).unwrap_or(PixelRect {
                                        x: 0,
                                        y: 0,
                                        width: 1920,
                                        height: 1080,
                                    });
                                    let dar = self.current_dar();
                                    win32_set_capture(hwnd);
                                    self.active_drag = Some(ActiveWindowDrag::Resize {
                                        hwnd,
                                        edge,
                                        start_outer,
                                        frame_extra,
                                        start_cursor,
                                        dar,
                                        scale_factor: scale,
                                        work_area,
                                    });
                                }
                            }
                            #[cfg(not(windows))]
                            {
                                let _ = window.drag_resize_window(resize_edge_to_winit(edge));
                            }
                        }
                    }
                    HitZone::TitleBarDrag | HitZone::VideoCanvas => {
                        self.pressed_button = None;
                        self.release_button_capture();
                        if !ctrl.fullscreen && !ctrl.maximized {
                            #[cfg(windows)]
                            if let (Some(hwnd), Some(start_cursor)) =
                                (win32_hwnd(&window), win32_cursor_pos())
                            {
                                if let Some(rect) = win32_window_rect(hwnd) {
                                    let rx = (f64::from(start_cursor.0 - rect.x)
                                        / f64::from(rect.width.max(1)))
                                    .clamp(0.0, 1.0);
                                    let ry = (f64::from(start_cursor.1 - rect.y)
                                        / f64::from(rect.height.max(1)))
                                    .clamp(0.0, 1.0);
                                    win32_set_capture(hwnd);
                                    self.active_drag = Some(ActiveWindowDrag::Move {
                                        hwnd,
                                        grab_ratio: (rx, ry),
                                    });
                                }
                            }
                            #[cfg(not(windows))]
                            {
                                let _ = window.drag_window();
                            }
                        }
                    }
                }
            }
            (MouseButton::Left, ElementState::Released) => {
                if self.is_dragging() {
                    self.end_active_drag(true);
                    #[cfg(windows)]
                    self.sync_hover_from_win32_cursor(&window);
                }
                if let Some(pressed) = self.pressed_button.take() {
                    self.release_button_capture();
                    if hit == Some(HitZone::TitleBarButton(pressed)) {
                        match pressed {
                            TitleBarButton::Close => {
                                self.end_active_drag(false);
                                self.link.request_shutdown();
                                event_loop.exit();
                                return;
                            }
                            TitleBarButton::Minimize => {
                                window.set_minimized(true);
                            }
                            TitleBarButton::ToggleFullscreen => {
                                let next = !self.link.window_control_state().fullscreen;
                                self.link.set_fullscreen_from_ui(next);
                            }
                            TitleBarButton::ToggleOntop => {
                                let next = !self.link.window_control_state().ontop;
                                self.link.set_ontop_from_ui(next);
                            }
                        }
                    }
                    self.overlay_visible =
                        in_window_pos.is_some_and(|pos| pos.1 <= TITLE_BAR_HEIGHT_LOGICAL);
                    self.hovered_button = match hit {
                        Some(HitZone::TitleBarButton(b)) if self.overlay_visible => Some(b),
                        _ => None,
                    };
                    self.request_overlay_repaint_if_changed();
                }
            }
            (MouseButton::Right, ElementState::Pressed) => {
                if let (Some(pos), Some(hit)) = (in_window_pos, hit) {
                    self.right_click_tracker
                        .on_press(hit, pos, self.is_dragging());
                } else {
                    self.right_click_tracker.cancel();
                }
            }
            (MouseButton::Right, ElementState::Released) => {
                if let (Some(pos), Some(hit)) = (in_window_pos, hit) {
                    if self
                        .right_click_tracker
                        .on_release(hit, pos, self.is_dragging())
                    {
                        self.link.push_input_event(WindowInputEvent::TogglePause);
                    }
                } else {
                    self.right_click_tracker.cancel();
                }
            }
            _ => {}
        }
    }

    pub(super) fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta) {
        let ticks = mouse_wheel_volume_ticks(delta);
        if ticks != 0.0 {
            self.link
                .push_input_event(WindowInputEvent::AdjustVolumeTicks(ticks));
        }
    }

    pub(super) fn handle_keyboard_input(&mut self, event: &KeyEvent) {
        if event.state == ElementState::Pressed && !event.repeat {
            if let Key::Character(text) = event.logical_key.as_ref() {
                if let Some(input) = unmodified_frame_step_key(text, self.modifiers) {
                    self.link.push_input_event(input);
                }
            }
        }
    }
}
