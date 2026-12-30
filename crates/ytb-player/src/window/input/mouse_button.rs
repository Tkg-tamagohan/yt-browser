//! マウスボタン押下・解放ハンドラ（ポップオーバー・タイトルバー・コントロールバー・ドラッグ）。

use std::time::Instant;

use winit::event::{ElementState, MouseButton};
use winit::event_loop::ActiveEventLoop;
use winit::window::CursorIcon;

use crate::overlay::{
    compute_control_bar_layout, effective_overlay_scale, hit_test_window_with_context,
    is_pos_in_window, quantize_duration_sec, quantize_position_sec, seek_ratio_at_x,
    volume_percent_at_x, ControlWidget, HitTestContext, HitZone, PopoverKind, TitleBarButton,
    SEEK_SKIP_SECONDS,
};

#[cfg(not(windows))]
use super::super::borderless_win32::resize_edge_to_winit;
#[cfg(windows)]
use super::super::borderless_win32::{
    win32_cursor_pos, win32_frame_extra, win32_hwnd, win32_set_capture, win32_window_rect,
    win32_work_area, ActiveWindowDrag,
};
#[cfg(windows)]
use super::super::geometry::PixelRect;
#[cfg(not(windows))]
use super::super::geometry::OVERLAY_AUTO_HIDE_DELAY;
use super::super::geometry::{cursor_icon_for_hit, sanitize_scale};
use super::super::link::WindowInputEvent;
use super::super::PlayerWindowApp;
use super::pointer::{should_emit_seek_on_release, ActiveControlDrag};
use super::popover::{classify_left_press_while_popover_open, PopoverLeftPressDecision};

impl PlayerWindowApp {
    pub(in crate::window) fn handle_mouse_input(
        &mut self,
        event_loop: &ActiveEventLoop,
        state: ElementState,
        button: MouseButton,
    ) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let raw_scale = sanitize_scale(window.scale_factor());
        let scale = effective_overlay_scale(raw_scale);
        let inner = window.inner_size();
        let win_size_logical = (
            f64::from(inner.width) / scale,
            f64::from(inner.height) / scale,
        );
        let ctrl = self.link.window_control_state();
        let snap = self.link.overlay_snapshot();
        let position_sec = quantize_position_sec(self.current_playback_position_seconds());
        let duration_sec = quantize_duration_sec(snap.duration);
        let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
        let in_window_pos = self
            .last_cursor_logical
            .filter(|&pos| is_pos_in_window(pos, win_size_logical));
        let popover_layout = self.current_popover_layout(win_size_logical, &snap, has_hour);
        let hit = in_window_pos.map(|pos| {
            hit_test_window_with_context(
                pos,
                &HitTestContext {
                    window_size_logical: win_size_logical,
                    overlay_visible: self.overlay_visible,
                    fullscreen: ctrl.fullscreen,
                    maximized: ctrl.maximized,
                    is_live: snap.is_live,
                    has_hour,
                    popover: popover_layout.as_ref(),
                },
            )
        });

        match (button, state) {
            (MouseButton::Left, ElementState::Pressed) => {
                self.right_click_tracker.cancel();
                let Some(hit) = hit else {
                    if self.open_popover.is_some() {
                        self.dismiss_popover_outside_click(win_size_logical, scale, inner.width);
                        window.set_cursor(CursorIcon::Default);
                        self.request_overlay_repaint_if_changed();
                    }
                    return;
                };
                // ポップオーバー展開中はポップオーバー内操作・アンカーボタン・Zone 1 リサイズ帯以外を
                // 閉鎖消費とし、ウィンドウ移動ドラッグや背面ボタン操作へ遷移させない。
                if self.open_popover.is_some() {
                    match classify_left_press_while_popover_open(hit) {
                        PopoverLeftPressDecision::PressItem(id) => {
                            self.pressed_button = None;
                            self.pressed_control = None;
                            self.pressed_popover_item = Some(id);
                            self.hovered_popover_item = Some(id);
                            self.overlay_hide_deadline = None;
                            #[cfg(windows)]
                            if let Some(hwnd) = win32_hwnd(&window) {
                                win32_set_capture(hwnd);
                                self.button_capture_active = true;
                            }
                            self.request_overlay_repaint_if_changed();
                            return;
                        }
                        PopoverLeftPressDecision::ConsumeBackground => {
                            self.pressed_button = None;
                            self.pressed_control = None;
                            self.pressed_popover_item = None;
                            self.overlay_hide_deadline = None;
                            return;
                        }
                        PopoverLeftPressDecision::PressAnchor(widget) => {
                            self.pressed_button = None;
                            self.pressed_popover_item = None;
                            self.pressed_control = Some(widget);
                            self.hovered_control = Some(widget);
                            self.overlay_hide_deadline = None;
                            #[cfg(windows)]
                            if let Some(hwnd) = win32_hwnd(&window) {
                                win32_set_capture(hwnd);
                                self.button_capture_active = true;
                            }
                            self.request_overlay_repaint_if_changed();
                            return;
                        }
                        PopoverLeftPressDecision::PassthroughResize => {
                            // 後段の HitZone::Resize(edge) へ進み、ドラッグリサイズを開始する。
                            // 幅高不足時の自動閉鎖は handle_resized -> validate_open_popover_for_size が担う。
                        }
                        PopoverLeftPressDecision::DismissOutside => {
                            let post_hit = self.dismiss_popover_outside_click(
                                win_size_logical,
                                scale,
                                inner.width,
                            );
                            window.set_cursor(match post_hit {
                                Some(h) if self.overlay_visible => cursor_icon_for_hit(h),
                                _ => CursorIcon::Default,
                            });
                            self.request_overlay_repaint_if_changed();
                            return;
                        }
                    }
                }
                match hit {
                    HitZone::TitleBarButton(btn) => {
                        self.pressed_button = Some(btn);
                        self.hovered_button = Some(btn);
                        self.pressed_control = None;
                        self.overlay_hide_deadline = None;
                        #[cfg(windows)]
                        if let Some(hwnd) = win32_hwnd(&window) {
                            win32_set_capture(hwnd);
                            self.button_capture_active = true;
                        }
                        self.request_overlay_repaint_if_changed();
                    }
                    HitZone::ControlBarWidget(widget) => {
                        self.pressed_button = None;
                        self.hovered_control = Some(widget);
                        self.overlay_hide_deadline = None;
                        match widget {
                            ControlWidget::SeekTrack => {
                                if !snap.is_live {
                                    if let (Some(dur), Some(pos), Some(track)) = (
                                        snap.duration.filter(|d| d.is_finite() && *d > 0.0),
                                        in_window_pos,
                                        compute_control_bar_layout(
                                            win_size_logical,
                                            false,
                                            has_hour,
                                        )
                                        .and_then(|l| l.widget_rect(ControlWidget::SeekTrack)),
                                    ) {
                                        let ratio = seek_ratio_at_x(track, pos.0);
                                        let target = (ratio * dur).clamp(0.0, dur);
                                        let now = Instant::now();
                                        let seek_rev = self.link.seek_revision();
                                        self.pressed_control = Some(ControlWidget::SeekTrack);
                                        self.pending_seek_preview = None;
                                        self.active_control_drag = Some(ActiveControlDrag::Seek {
                                            duration: dur,
                                            preview_seconds: target,
                                            last_emitted_at: Some(now),
                                            last_emitted_seconds: Some(target),
                                            emitted_seek_revision: seek_rev,
                                        });
                                        let x_px = (pos.0 * scale)
                                            .round()
                                            .clamp(0.0, f64::from(inner.width))
                                            as u32;
                                        self.hover_seek_preview =
                                            Some((quantize_position_sec(target), x_px));
                                        #[cfg(windows)]
                                        if let Some(hwnd) = win32_hwnd(&window) {
                                            win32_set_capture(hwnd);
                                            self.button_capture_active = true;
                                        }
                                        self.link.push_input_event(WindowInputEvent::SeekAbsolute(
                                            target,
                                        ));
                                        self.request_overlay_repaint_if_changed();
                                    }
                                }
                            }
                            ControlWidget::VolumeTrack => {
                                if let (Some(pos), Some(track)) = (
                                    in_window_pos,
                                    compute_control_bar_layout(
                                        win_size_logical,
                                        snap.is_live,
                                        has_hour,
                                    )
                                    .and_then(|l| l.widget_rect(ControlWidget::VolumeTrack)),
                                ) {
                                    let vol = volume_percent_at_x(track, pos.0);
                                    self.pressed_control = Some(ControlWidget::VolumeTrack);
                                    self.active_control_drag = Some(ActiveControlDrag::Volume {
                                        last_emitted_percent: Some(vol as u16),
                                    });
                                    #[cfg(windows)]
                                    if let Some(hwnd) = win32_hwnd(&window) {
                                        win32_set_capture(hwnd);
                                        self.button_capture_active = true;
                                    }
                                    self.link.push_input_event(WindowInputEvent::SetVolume(vol));
                                    self.request_overlay_repaint_if_changed();
                                }
                            }
                            ControlWidget::PlayPause
                            | ControlWidget::Mute
                            | ControlWidget::JumpToLive
                            | ControlWidget::Screenshot
                            | ControlWidget::Fullscreen
                            | ControlWidget::SkipBack
                            | ControlWidget::SkipForward
                            | ControlWidget::SpeedButton
                            | ControlWidget::SubtitleButton => {
                                self.pressed_control = Some(widget);
                                #[cfg(windows)]
                                if let Some(hwnd) = win32_hwnd(&window) {
                                    win32_set_capture(hwnd);
                                    self.button_capture_active = true;
                                }
                                self.request_overlay_repaint_if_changed();
                            }
                        }
                    }
                    HitZone::ControlBarBackground
                    | HitZone::PopoverBackground
                    | HitZone::PopoverItem(_) => {
                        // 下部バー空白部やポップオーバー上の左押下はドラッグ移動へ遷移させない
                        self.pressed_button = None;
                        self.pressed_control = None;
                        self.overlay_hide_deadline = None;
                    }
                    HitZone::Resize(edge) => {
                        self.pressed_button = None;
                        self.pressed_control = None;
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
                                        scale_factor: raw_scale,
                                        work_area,
                                    });
                                    self.drag_coalescer.start(Some(start_outer));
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
                        self.pressed_control = None;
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
                                    self.drag_coalescer.start(Some(rect));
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
                    self.flush_pending_drag(true);
                    self.end_active_drag(true);
                    #[cfg(windows)]
                    self.sync_hover_from_win32_cursor(&window);
                }
                if let Some(drag) = self.active_control_drag.take() {
                    self.pressed_control = None;
                    self.release_button_capture();
                    match drag {
                        ActiveControlDrag::Seek {
                            duration,
                            preview_seconds,
                            last_emitted_seconds,
                            emitted_seek_revision,
                            ..
                        } => {
                            let final_target = in_window_pos
                                .and_then(|pos| {
                                    compute_control_bar_layout(
                                        win_size_logical,
                                        false,
                                        duration >= 3600.0,
                                    )
                                    .and_then(|l| l.widget_rect(ControlWidget::SeekTrack))
                                    .map(|track| {
                                        (seek_ratio_at_x(track, pos.0) * duration)
                                            .clamp(0.0, duration)
                                    })
                                })
                                .unwrap_or(preview_seconds);
                            if should_emit_seek_on_release(last_emitted_seconds, final_target) {
                                let rev = self.link.seek_revision();
                                self.pending_seek_preview = Some((final_target, rev));
                                self.link
                                    .push_input_event(WindowInputEvent::SeekAbsolute(final_target));
                            } else if self.link.seek_revision() == emitted_seek_revision {
                                self.pending_seek_preview =
                                    Some((final_target, emitted_seek_revision));
                            } else {
                                self.pending_seek_preview = None;
                            }
                        }
                        ActiveControlDrag::Volume {
                            last_emitted_percent,
                        } => {
                            if let (Some(pos), Some(track)) = (
                                in_window_pos,
                                compute_control_bar_layout(
                                    win_size_logical,
                                    snap.is_live,
                                    has_hour,
                                )
                                .and_then(|l| l.widget_rect(ControlWidget::VolumeTrack)),
                            ) {
                                let vol = volume_percent_at_x(track, pos.0);
                                if last_emitted_percent != Some(vol as u16) {
                                    self.link.push_input_event(WindowInputEvent::SetVolume(vol));
                                }
                            }
                        }
                    }
                    #[cfg(windows)]
                    self.sync_hover_from_win32_cursor(&window);
                    #[cfg(not(windows))]
                    {
                        self.overlay_visible = in_window_pos.is_some();
                        self.hovered_button = match hit {
                            Some(HitZone::TitleBarButton(b)) if self.overlay_visible => Some(b),
                            _ => None,
                        };
                        self.hovered_control = match hit {
                            Some(HitZone::ControlBarWidget(w)) if self.overlay_visible => Some(w),
                            _ => None,
                        };
                        self.hovered_popover_item = None;
                        self.hover_seek_preview = match (in_window_pos, hit) {
                            (
                                Some(pos),
                                Some(HitZone::ControlBarWidget(ControlWidget::SeekTrack)),
                            ) if self.overlay_visible && !snap.is_live => snap
                                .duration
                                .filter(|d| d.is_finite() && *d > 0.0)
                                .and_then(|dur| {
                                    compute_control_bar_layout(win_size_logical, false, has_hour)
                                        .and_then(|l| l.widget_rect(ControlWidget::SeekTrack))
                                        .map(|track| {
                                            let ratio = seek_ratio_at_x(track, pos.0);
                                            let sec = quantize_position_sec(ratio * dur);
                                            let x_px = (pos.0 * scale)
                                                .round()
                                                .clamp(0.0, f64::from(inner.width))
                                                as u32;
                                            (sec, x_px)
                                        })
                                }),
                            _ => None,
                        };
                        window.set_cursor(match hit {
                            Some(h) if self.overlay_visible => cursor_icon_for_hit(h),
                            _ => CursorIcon::Default,
                        });
                        self.overlay_hide_deadline = match hit {
                            Some(h)
                                if self.overlay_visible
                                    && !h.suppresses_auto_hide()
                                    && self.active_status_badge()
                                        == crate::model::PlaybackStatusBadge::None =>
                            {
                                Some(Instant::now() + OVERLAY_AUTO_HIDE_DELAY)
                            }
                            _ => None,
                        };
                        self.request_overlay_repaint_if_changed();
                    }
                }
                if let Some(pressed_item) = self.pressed_popover_item.take() {
                    self.release_button_capture();
                    if hit == Some(HitZone::PopoverItem(pressed_item)) {
                        self.apply_popover_item_selection(pressed_item);
                    }
                    let post_hit =
                        self.refresh_hover_and_hide_deadline(win_size_logical, scale, inner.width);
                    window.set_cursor(match post_hit {
                        Some(h) if self.overlay_visible => cursor_icon_for_hit(h),
                        _ => CursorIcon::Default,
                    });
                    self.request_overlay_repaint_if_changed();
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
                            TitleBarButton::ToggleOntop => {
                                let next = !self.link.window_control_state().ontop;
                                self.link.set_ontop_from_ui(next);
                            }
                        }
                    }
                    let post_hit =
                        self.refresh_hover_and_hide_deadline(win_size_logical, scale, inner.width);
                    window.set_cursor(match post_hit {
                        Some(h) if self.overlay_visible => cursor_icon_for_hit(h),
                        _ => CursorIcon::Default,
                    });
                    self.request_overlay_repaint_if_changed();
                }
                if let Some(pressed) = self.pressed_control.take() {
                    self.release_button_capture();
                    if hit == Some(HitZone::ControlBarWidget(pressed)) {
                        match pressed {
                            ControlWidget::PlayPause => {
                                self.link.push_input_event(WindowInputEvent::TogglePause);
                            }
                            ControlWidget::SkipBack => {
                                if !snap.is_live {
                                    self.link.push_input_event(WindowInputEvent::SeekRelative(
                                        -SEEK_SKIP_SECONDS,
                                    ));
                                }
                            }
                            ControlWidget::SkipForward => {
                                if !snap.is_live {
                                    self.link.push_input_event(WindowInputEvent::SeekRelative(
                                        SEEK_SKIP_SECONDS,
                                    ));
                                }
                            }
                            ControlWidget::Mute => {
                                self.link.push_input_event(WindowInputEvent::ToggleMute);
                            }
                            ControlWidget::JumpToLive => {
                                self.link.push_input_event(WindowInputEvent::JumpToLive);
                            }
                            ControlWidget::SpeedButton => {
                                self.toggle_popover(PopoverKind::Speed, win_size_logical);
                            }
                            ControlWidget::SubtitleButton => {
                                self.toggle_popover(PopoverKind::Subtitle, win_size_logical);
                            }
                            ControlWidget::Screenshot => {
                                self.link
                                    .push_input_event(WindowInputEvent::RequestScreenshot);
                            }
                            ControlWidget::Fullscreen => {
                                let next = !self.link.window_control_state().fullscreen;
                                self.link.set_fullscreen_from_ui(next);
                            }
                            ControlWidget::SeekTrack | ControlWidget::VolumeTrack => {}
                        }
                    }
                    let post_hit =
                        self.refresh_hover_and_hide_deadline(win_size_logical, scale, inner.width);
                    window.set_cursor(match post_hit {
                        Some(h) if self.overlay_visible => cursor_icon_for_hit(h),
                        _ => CursorIcon::Default,
                    });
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
}
