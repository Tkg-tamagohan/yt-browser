//! ポインター移動・退出・ホイール・シーク／音量ドラッグ状態・右クリック一時停止。

use std::time::Instant;

use winit::dpi::PhysicalPosition;
use winit::event::MouseScrollDelta;
use winit::window::CursorIcon;

use crate::overlay::{
    compute_control_bar_layout, effective_overlay_scale, hit_test_window_with_context,
    is_pos_in_window, quantize_duration_sec, quantize_position_sec, seek_ratio_at_x,
    volume_percent_at_x, ControlWidget, HitTestContext, HitZone, RIGHT_CLICK_SLOP_LOGICAL,
};

use super::super::geometry::{
    cursor_icon_for_hit, sanitize_scale, OVERLAY_AUTO_HIDE_DELAY, SEEK_DRAG_THROTTLE_INTERVAL,
};
use super::super::link::WindowInputEvent;
use super::super::PlayerWindowApp;
use super::popover::accumulate_popover_wheel_scroll;

/// 下部コントロールバーのスライダードラッグ状態。
#[derive(Debug, Clone, Copy)]
pub(in crate::window) enum ActiveControlDrag {
    Seek {
        duration: f64,
        preview_seconds: f64,
        last_emitted_at: Option<Instant>,
        last_emitted_seconds: Option<f64>,
        emitted_seek_revision: u64,
    },
    Volume {
        last_emitted_percent: Option<u16>,
    },
}

/// シーク解放時に最終目標位置を再送出すべきか判定する。
/// 押下・ドラッグ中に直前送出した位置と同値（誤差 1ms 以内）なら二重シークを抑止する。
pub(in crate::window) fn should_emit_seek_on_release(
    last_emitted_seconds: Option<f64>,
    final_target: f64,
) -> bool {
    last_emitted_seconds.is_none_or(|prev| (prev - final_target).abs() > 1e-3)
}

pub(in crate::window) fn mouse_wheel_volume_ticks(delta: MouseScrollDelta) -> f64 {
    match delta {
        MouseScrollDelta::LineDelta(_, y) => f64::from(y),
        MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => y / 30.0,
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
    pub(in crate::window) fn handle_cursor_moved(&mut self, position: PhysicalPosition<f64>) {
        self.set_os_cursor_visible(true);
        #[cfg(windows)]
        if self.active_drag.is_some() {
            self.drag_coalescer.mark_pending();
            return;
        }

        let Some(window) = self.window.as_ref() else {
            return;
        };
        let scale = effective_overlay_scale(sanitize_scale(window.scale_factor()));
        let inner = window.inner_size();
        let win_size_logical = (
            f64::from(inner.width) / scale,
            f64::from(inner.height) / scale,
        );
        let pos_logical = (position.x / scale, position.y / scale);
        self.right_click_tracker.on_move(pos_logical);
        let in_window = is_pos_in_window(pos_logical, win_size_logical);
        self.last_cursor_logical = in_window.then_some(pos_logical);

        // シークバー・音量スライダーのドラッグ中はキャプチャを保持したまま値を連続更新する
        if let Some(drag) = self.active_control_drag.as_mut() {
            let now = Instant::now();
            match drag {
                ActiveControlDrag::Seek {
                    duration,
                    preview_seconds,
                    last_emitted_at,
                    last_emitted_seconds,
                    emitted_seek_revision,
                } => {
                    let dur = *duration;
                    if let Some(track) =
                        compute_control_bar_layout(win_size_logical, false, dur >= 3600.0)
                            .and_then(|l| l.widget_rect(ControlWidget::SeekTrack))
                    {
                        let ratio = seek_ratio_at_x(track, pos_logical.0);
                        let target = (ratio * dur).clamp(0.0, dur);
                        *preview_seconds = target;
                        let x_px = (pos_logical.0 * scale)
                            .round()
                            .clamp(0.0, f64::from(inner.width))
                            as u32;
                        self.hover_seek_preview = Some((quantize_position_sec(target), x_px));
                        let interval_ok = last_emitted_at.is_none_or(|t| {
                            now.saturating_duration_since(t) >= SEEK_DRAG_THROTTLE_INTERVAL
                        });
                        let value_changed =
                            last_emitted_seconds.is_none_or(|prev| (prev - target).abs() > 1e-3);
                        if interval_ok && value_changed {
                            *emitted_seek_revision = self.link.seek_revision();
                            self.link
                                .push_input_event(WindowInputEvent::SeekAbsolute(target));
                            *last_emitted_at = Some(now);
                            *last_emitted_seconds = Some(target);
                        }
                    }
                }
                ActiveControlDrag::Volume {
                    last_emitted_percent,
                } => {
                    let snap = self.link.overlay_snapshot();
                    let has_hour = snap.duration.is_some_and(|d| d >= 3600.0);
                    if let Some(track) =
                        compute_control_bar_layout(win_size_logical, snap.is_live, has_hour)
                            .and_then(|l| l.widget_rect(ControlWidget::VolumeTrack))
                    {
                        let vol = volume_percent_at_x(track, pos_logical.0);
                        let vol_u16 = vol as u16;
                        if *last_emitted_percent != Some(vol_u16) {
                            *last_emitted_percent = Some(vol_u16);
                            self.link.push_input_event(WindowInputEvent::SetVolume(vol));
                        }
                    }
                }
            }
            self.overlay_visible = true;
            self.overlay_hide_deadline = None;
            window.set_cursor(CursorIcon::Pointer);
            self.request_overlay_repaint_if_changed();
            return;
        }

        let state = self.link.window_control_state();
        let snap = self.link.overlay_snapshot();
        let position_sec = quantize_position_sec(self.current_playback_position_seconds());
        let duration_sec = quantize_duration_sec(snap.duration);
        let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
        let has_active_interaction = self.pressed_button.is_some()
            || self.pressed_control.is_some()
            || self.pressed_popover_item.is_some()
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

    pub(in crate::window) fn handle_cursor_left(&mut self) {
        self.set_os_cursor_visible(true);
        if self.is_dragging() {
            return;
        }
        self.last_cursor_logical = None;
        self.right_click_tracker.cancel();
        if self.active_control_drag.is_some()
            || self.pressed_button.is_some()
            || self.pressed_control.is_some()
            || self.pressed_popover_item.is_some()
            || self.open_popover.is_some()
        {
            self.hovered_button = None;
            self.hovered_control = None;
            self.hovered_popover_item = None;
            self.hover_seek_preview = None;
            if let Some(window) = self.window.as_ref() {
                window.set_cursor(CursorIcon::Default);
            }
            self.request_overlay_repaint_if_changed();
            return;
        }
        self.clear_overlay_state_without_repaint();
        if let Some(window) = self.window.as_ref() {
            window.set_cursor(CursorIcon::Default);
        }
        self.request_overlay_repaint_if_changed();
    }

    pub(in crate::window) fn handle_mouse_wheel_at_size(
        &mut self,
        delta: MouseScrollDelta,
        win_size_logical: Option<(f64, f64)>,
    ) {
        let ticks = mouse_wheel_volume_ticks(delta);
        if self.open_popover.is_some() && self.overlay_visible {
            if let (Some(size), Some(pos)) = (win_size_logical, self.last_cursor_logical) {
                if is_pos_in_window(pos, size) {
                    let ctrl = self.link.window_control_state();
                    let snap = self.link.overlay_snapshot();
                    let position_sec =
                        quantize_position_sec(self.current_playback_position_seconds());
                    let duration_sec = quantize_duration_sec(snap.duration);
                    let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
                    if let Some(layout) = self.current_popover_layout(size, &snap, has_hour) {
                        let hit = hit_test_window_with_context(
                            pos,
                            &HitTestContext {
                                window_size_logical: size,
                                overlay_visible: true,
                                fullscreen: ctrl.fullscreen,
                                maximized: ctrl.maximized,
                                is_live: snap.is_live,
                                has_hour,
                                popover: Some(&layout),
                            },
                        );
                        if matches!(hit, HitZone::PopoverItem(_) | HitZone::PopoverBackground) {
                            self.popover_scroll_offset = accumulate_popover_wheel_scroll(
                                layout.scroll_offset,
                                layout.max_scroll_offset,
                                &mut self.popover_wheel_accum,
                                ticks,
                            );
                            let updated = self.current_popover_layout(size, &snap, has_hour);
                            let post_hit = hit_test_window_with_context(
                                pos,
                                &HitTestContext {
                                    window_size_logical: size,
                                    overlay_visible: true,
                                    fullscreen: ctrl.fullscreen,
                                    maximized: ctrl.maximized,
                                    is_live: snap.is_live,
                                    has_hour,
                                    popover: updated.as_ref(),
                                },
                            );
                            self.hovered_popover_item = match post_hit {
                                HitZone::PopoverItem(id) => Some(id),
                                _ => None,
                            };
                            self.request_overlay_repaint_if_changed();
                            return;
                        }
                    }
                }
            }
        }
        if ticks != 0.0 {
            self.link
                .push_input_event(WindowInputEvent::AdjustVolumeTicks(ticks));
        }
    }

    pub(in crate::window) fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta) {
        let win_size_logical = self.window.as_ref().map(|window| {
            let scale = effective_overlay_scale(sanitize_scale(window.scale_factor()));
            let inner = window.inner_size();
            (
                f64::from(inner.width) / scale,
                f64::from(inner.height) / scale,
            )
        });
        self.handle_mouse_wheel_at_size(delta, win_size_logical);
    }
}
