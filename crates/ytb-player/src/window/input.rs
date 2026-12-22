#[cfg(not(windows))]
use std::time::Duration;
use std::time::Instant;

use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::CursorIcon;

use crate::model::SidSelection;
use crate::overlay::{
    compute_control_bar_layout, effective_overlay_scale, hit_test_window_with_context,
    is_pos_in_window, quantize_duration_sec, quantize_position_sec, seek_ratio_at_x,
    volume_percent_at_x, ControlWidget, HitTestContext, HitZone, PopoverItemId, PopoverKind,
    TitleBarButton, RIGHT_CLICK_SLOP_LOGICAL, SEEK_SKIP_SECONDS,
};

#[cfg(not(windows))]
use super::borderless_win32::resize_edge_to_winit;
#[cfg(windows)]
use super::borderless_win32::{
    win32_cursor_pos, win32_frame_extra, win32_hwnd, win32_set_capture, win32_window_rect,
    win32_work_area, ActiveWindowDrag,
};
#[cfg(windows)]
use super::geometry::PixelRect;
#[cfg(not(windows))]
use super::geometry::{
    compute_non_windows_dar_corrected_size, decide_non_windows_resize_action,
    NonWindowsResizeAction,
};
use super::geometry::{
    cursor_icon_for_hit, sanitize_scale, OVERLAY_AUTO_HIDE_DELAY, SEEK_DRAG_THROTTLE_INTERVAL,
};
use super::link::WindowInputEvent;
use super::PlayerWindowApp;

/// 下部コントロールバーのスライダードラッグ状態。
#[derive(Debug, Clone, Copy)]
pub(super) enum ActiveControlDrag {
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
pub(super) fn should_emit_seek_on_release(
    last_emitted_seconds: Option<f64>,
    final_target: f64,
) -> bool {
    last_emitted_seconds.is_none_or(|prev| (prev - final_target).abs() > 1e-3)
}

pub(super) fn mouse_wheel_volume_ticks(delta: MouseScrollDelta) -> f64 {
    match delta {
        MouseScrollDelta::LineDelta(_, y) => f64::from(y),
        MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => y / 30.0,
    }
}

/// ポップオーバー展開中の左押下に対する処理分岐。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PopoverLeftPressDecision {
    PressItem(PopoverItemId),
    ConsumeBackground,
    PressAnchor(ControlWidget),
    PassthroughResize,
    DismissOutside,
}

/// ポップオーバー展開中の左押下を分類する。
/// Zone 1 リサイズ帯（`HitZone::Resize`）はポップオーバーと幾何的に非重複のため
/// 外クリック閉鎖へ吸収せず通常のリサイズ開始経路へ通す。
pub(super) fn classify_left_press_while_popover_open(hit: HitZone) -> PopoverLeftPressDecision {
    match hit {
        HitZone::PopoverItem(id) => PopoverLeftPressDecision::PressItem(id),
        HitZone::PopoverBackground => PopoverLeftPressDecision::ConsumeBackground,
        HitZone::ControlBarWidget(
            widget @ (ControlWidget::SpeedButton | ControlWidget::SubtitleButton),
        ) => PopoverLeftPressDecision::PressAnchor(widget),
        HitZone::Resize(_) => PopoverLeftPressDecision::PassthroughResize,
        _ => PopoverLeftPressDecision::DismissOutside,
    }
}

/// ポップオーバー内のマウスホイール移動量を端数蓄積しつつ新しいスクロール先頭インデックスを計算する。
/// 下方向ホイール（負の ticks）でオフセットを増やし、上方向ホイール（正の ticks）で減らす。
/// 高分解能マウスやタッチパッドの微小連続入力は `|accum| >= 1.0` に達した整数分だけ進める。
pub(super) fn accumulate_popover_wheel_scroll(
    current_offset: usize,
    max_offset: usize,
    accum: &mut f64,
    ticks: f64,
) -> usize {
    if !ticks.is_finite() || ticks == 0.0 || max_offset == 0 {
        if max_offset == 0 {
            *accum = 0.0;
        }
        return current_offset.min(max_offset);
    }
    if *accum != 0.0 && accum.signum() != ticks.signum() {
        *accum = 0.0;
    }
    *accum += ticks;
    let whole = accum.trunc();
    if whole == 0.0 {
        return current_offset.min(max_offset);
    }
    *accum -= whole;
    let lines = whole.abs() as usize;
    let next = if whole < 0.0 {
        current_offset.saturating_add(lines).min(max_offset)
    } else {
        current_offset.saturating_sub(lines).min(max_offset)
    };
    if next == 0 || next == max_offset {
        *accum = 0.0;
    }
    next
}

/// 再生窓の無修飾キーボード操作から解決される実行アクション。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum WindowKeyAction {
    InputEvent(WindowInputEvent),
    ToggleFullscreen,
    ClosePopover,
    ExitFullscreen,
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

/// 無修飾キーの再生窓キーボード操作を解決する。
/// 修飾キー押下中は誤発火防止のため常に `None` を返す。
/// `Escape` はポップオーバー展開中の閉鎖をフルスクリーン解除より優先する。
pub(super) fn resolve_player_key_action(
    key: &Key,
    modifiers: ModifiersState,
    popover_open: bool,
    is_fullscreen: bool,
    is_live: bool,
    duration: Option<f64>,
) -> Option<WindowKeyAction> {
    if !modifiers.is_empty() {
        return None;
    }
    match key {
        Key::Character(text) => {
            if let Some(event) = unmodified_frame_step_key(text, modifiers) {
                return Some(WindowKeyAction::InputEvent(event));
            }
            if text == " " {
                Some(WindowKeyAction::InputEvent(WindowInputEvent::TogglePause))
            } else if text.eq_ignore_ascii_case("m") {
                Some(WindowKeyAction::InputEvent(WindowInputEvent::ToggleMute))
            } else if text.eq_ignore_ascii_case("f") {
                Some(WindowKeyAction::ToggleFullscreen)
            } else {
                None
            }
        }
        Key::Named(NamedKey::Space) => {
            Some(WindowKeyAction::InputEvent(WindowInputEvent::TogglePause))
        }
        Key::Named(NamedKey::ArrowLeft) => (!is_live).then_some(WindowKeyAction::InputEvent(
            WindowInputEvent::SeekRelative(-SEEK_SKIP_SECONDS),
        )),
        Key::Named(NamedKey::ArrowRight) => (!is_live).then_some(WindowKeyAction::InputEvent(
            WindowInputEvent::SeekRelative(SEEK_SKIP_SECONDS),
        )),
        Key::Named(NamedKey::Home) => (!is_live).then_some(WindowKeyAction::InputEvent(
            WindowInputEvent::SeekAbsolute(0.0),
        )),
        Key::Named(NamedKey::End) => {
            if is_live {
                None
            } else {
                duration
                    .filter(|d| d.is_finite() && *d > 0.0)
                    .map(|d| WindowKeyAction::InputEvent(WindowInputEvent::SeekAbsolute(d)))
            }
        }
        Key::Named(NamedKey::ArrowUp) => Some(WindowKeyAction::InputEvent(
            WindowInputEvent::AdjustVolumeTicks(1.0),
        )),
        Key::Named(NamedKey::ArrowDown) => Some(WindowKeyAction::InputEvent(
            WindowInputEvent::AdjustVolumeTicks(-1.0),
        )),
        Key::Named(NamedKey::Escape) => {
            if popover_open {
                Some(WindowKeyAction::ClosePopover)
            } else if is_fullscreen {
                Some(WindowKeyAction::ExitFullscreen)
            } else {
                None
            }
        }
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
                let flags = self.link.window_control_flags();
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
                    flags.fullscreen || flags.maximized || actual_fs_or_max,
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
            let raw_scale = self
                .window
                .as_ref()
                .map(|w| sanitize_scale(w.scale_factor()))
                .unwrap_or_else(|| sanitize_scale(self.last_scale_factor));
            let scale = effective_overlay_scale(raw_scale);
            self.validate_open_popover_for_size(
                (
                    f64::from(size.width) / scale,
                    f64::from(size.height) / scale,
                ),
                scale,
                size.width,
            );
            self.pending_resize = Some((size.width, size.height));
            #[cfg(windows)]
            self.pending_resize_since.get_or_insert_with(Instant::now);
            self.force_repaint = true;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    pub(super) fn handle_moved(&mut self) {
        #[cfg(windows)]
        if let (Some(surface), Some(renderer)) = (self.surface.as_mut(), self.renderer.as_ref()) {
            if surface.refresh_capabilities_if_monitor_changed(renderer) {
                self.force_repaint = true;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
        }
    }

    pub(super) fn handle_cursor_moved(&mut self, position: PhysicalPosition<f64>) {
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

    pub(super) fn handle_cursor_left(&mut self) {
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

    pub(super) fn handle_mouse_input(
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

    pub(super) fn toggle_popover(&mut self, kind: PopoverKind, win_size_logical: (f64, f64)) {
        if self.open_popover == Some(kind) {
            self.close_popover();
            return;
        }
        let snap = self.link.overlay_snapshot();
        let position_sec = quantize_position_sec(self.current_playback_position_seconds());
        let duration_sec = quantize_duration_sec(snap.duration);
        let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
        self.open_popover = Some(kind);
        self.popover_scroll_offset = 0;
        self.popover_wheel_accum = 0.0;
        self.hovered_popover_item = None;
        self.pressed_popover_item = None;
        if self
            .current_popover_layout(win_size_logical, &snap, has_hour)
            .is_none()
        {
            // 極小高さ等で 3 行すら収まらない場合は開いたままにしない
            self.close_popover();
        }
    }

    pub(super) fn apply_popover_item_selection(&mut self, item: PopoverItemId) {
        match item {
            PopoverItemId::Speed(centi) => {
                self.link
                    .push_input_event(WindowInputEvent::SetSpeed(f64::from(centi) / 100.0));
            }
            PopoverItemId::SubtitleNo => {
                self.link
                    .push_input_event(WindowInputEvent::SetSid(SidSelection::No));
            }
            PopoverItemId::SubtitleAuto => {
                self.link
                    .push_input_event(WindowInputEvent::SetSid(SidSelection::Auto));
            }
            PopoverItemId::SubtitleTrack(id) => {
                self.link
                    .push_input_event(WindowInputEvent::SetSid(SidSelection::Track(id)));
            }
        }
        self.close_popover();
    }

    pub(super) fn dismiss_popover_outside_click(
        &mut self,
        win_size_logical: (f64, f64),
        scale: f64,
        surface_width: u32,
    ) -> Option<HitZone> {
        self.close_popover();
        self.pressed_button = None;
        self.pressed_control = None;
        self.refresh_hover_and_hide_deadline(win_size_logical, scale, surface_width)
    }

    pub(super) fn handle_mouse_wheel_at_size(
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

    pub(super) fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta) {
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

    fn apply_player_key_action(&mut self, action: WindowKeyAction, is_fullscreen: bool) {
        match action {
            WindowKeyAction::InputEvent(input) => {
                self.link.push_input_event(input);
            }
            WindowKeyAction::ToggleFullscreen => {
                self.link.set_fullscreen_from_ui(!is_fullscreen);
                self.request_overlay_repaint_if_changed();
            }
            WindowKeyAction::ClosePopover => {
                self.close_popover();
                if let Some((w, h)) = self.effective_overlay_pixel_dimensions() {
                    let (_, scale) = self.resolve_overlay_scale_and_milli();
                    self.refresh_hover_and_hide_deadline(
                        (f64::from(w) / scale, f64::from(h) / scale),
                        scale,
                        w,
                    );
                } else {
                    self.overlay_hide_deadline = None;
                }
                self.request_overlay_repaint_if_changed();
            }
            WindowKeyAction::ExitFullscreen => {
                self.link.set_fullscreen_from_ui(false);
                self.request_overlay_repaint_if_changed();
            }
        }
    }

    pub(super) fn handle_keyboard_input(&mut self, event: &KeyEvent) {
        if event.state != ElementState::Pressed || event.repeat || !self.modifiers.is_empty() {
            return;
        }
        let snap = self.link.overlay_snapshot();
        let is_fullscreen = self.link.window_control_state().fullscreen;
        if let Some(action) = resolve_player_key_action(
            &event.logical_key,
            self.modifiers,
            self.open_popover.is_some(),
            is_fullscreen,
            snap.is_live,
            snap.duration,
        ) {
            self.apply_player_key_action(action, is_fullscreen);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::WindowPlaybackLink;
    use std::sync::Arc;

    #[test]
    fn ux_b_03_standard_player_keys_map_without_modifiers_and_reject_modified_chords() {
        let empty = ModifiersState::empty();
        // 既存コマ送り
        assert_eq!(
            resolve_player_key_action(
                &Key::Character(",".into()),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(
                WindowInputEvent::SilentFrameBackStep
            ))
        );
        assert_eq!(
            resolve_player_key_action(
                &Key::Character(".".into()),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(
                WindowInputEvent::SilentFrameStep
            ))
        );
        // 再生/一時停止（Space は NamedKey と Character の両方を許容）
        assert_eq!(
            resolve_player_key_action(
                &Key::Named(NamedKey::Space),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(WindowInputEvent::TogglePause))
        );
        assert_eq!(
            resolve_player_key_action(
                &Key::Character(" ".into()),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(WindowInputEvent::TogglePause))
        );
        // シーク（←/→ は既存 SEEK_SKIP_SECONDS を流用、Home/End は絶対位置シーク）
        assert_eq!(
            resolve_player_key_action(
                &Key::Named(NamedKey::ArrowLeft),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(WindowInputEvent::SeekRelative(
                -SEEK_SKIP_SECONDS
            )))
        );
        assert_eq!(
            resolve_player_key_action(
                &Key::Named(NamedKey::ArrowRight),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(WindowInputEvent::SeekRelative(
                SEEK_SKIP_SECONDS
            )))
        );
        assert_eq!(
            resolve_player_key_action(
                &Key::Named(NamedKey::Home),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(WindowInputEvent::SeekAbsolute(
                0.0
            )))
        );
        assert_eq!(
            resolve_player_key_action(
                &Key::Named(NamedKey::End),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(WindowInputEvent::SeekAbsolute(
                120.0
            )))
        );
        // ライブ配信中および総尺未確定/異常時のシーク抑止
        for live_key in [
            Key::Named(NamedKey::ArrowLeft),
            Key::Named(NamedKey::ArrowRight),
            Key::Named(NamedKey::Home),
            Key::Named(NamedKey::End),
        ] {
            assert_eq!(
                resolve_player_key_action(&live_key, empty, false, false, true, Some(120.0)),
                None,
                "live key should be ignored: {live_key:?}"
            );
        }
        for invalid_dur in [
            None,
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(-1.0),
            Some(0.0),
        ] {
            assert_eq!(
                resolve_player_key_action(
                    &Key::Named(NamedKey::End),
                    empty,
                    false,
                    false,
                    false,
                    invalid_dur
                ),
                None,
                "End should be ignored for duration={invalid_dur:?}"
            );
        }
        // 音量（↑/↓ は既存 AdjustVolumeTicks = wheel_volume_delta を流用）
        assert_eq!(
            resolve_player_key_action(
                &Key::Named(NamedKey::ArrowUp),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(
                WindowInputEvent::AdjustVolumeTicks(1.0)
            ))
        );
        assert_eq!(
            resolve_player_key_action(
                &Key::Named(NamedKey::ArrowDown),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(
                WindowInputEvent::AdjustVolumeTicks(-1.0)
            ))
        );
        // ミュート・フルスクリーン（CapsLock 等で修飾キー無し大文字が来た場合も許容）
        assert_eq!(
            resolve_player_key_action(
                &Key::Character("m".into()),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(WindowInputEvent::ToggleMute))
        );
        assert_eq!(
            resolve_player_key_action(
                &Key::Character("M".into()),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::InputEvent(WindowInputEvent::ToggleMute))
        );
        assert_eq!(
            resolve_player_key_action(
                &Key::Character("f".into()),
                empty,
                false,
                false,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::ToggleFullscreen)
        );
        assert_eq!(
            resolve_player_key_action(
                &Key::Character("F".into()),
                empty,
                false,
                true,
                false,
                Some(120.0)
            ),
            Some(WindowKeyAction::ToggleFullscreen)
        );

        // Ctrl / Alt / Shift / Super の誤発火防止
        let all_keys = [
            Key::Character(",".into()),
            Key::Character(".".into()),
            Key::Named(NamedKey::Space),
            Key::Character(" ".into()),
            Key::Named(NamedKey::ArrowLeft),
            Key::Named(NamedKey::ArrowRight),
            Key::Named(NamedKey::Home),
            Key::Named(NamedKey::End),
            Key::Named(NamedKey::ArrowUp),
            Key::Named(NamedKey::ArrowDown),
            Key::Character("m".into()),
            Key::Character("f".into()),
            Key::Named(NamedKey::Escape),
        ];
        for mods in [
            ModifiersState::CONTROL,
            ModifiersState::ALT,
            ModifiersState::SHIFT,
            ModifiersState::SUPER,
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        ] {
            for key in &all_keys {
                assert_eq!(
                    resolve_player_key_action(key, mods, true, true, false, Some(120.0)),
                    None,
                    "modified key should be ignored: key={key:?}, mods={mods:?}"
                );
            }
        }
    }

    #[test]
    fn ux_b_03_escape_prefers_closing_popover_over_exiting_fullscreen() {
        let empty = ModifiersState::empty();
        let esc = Key::Named(NamedKey::Escape);

        // ポップオーバー展開中かつフルスクリーン中 → ポップオーバー閉鎖のみ
        assert_eq!(
            resolve_player_key_action(&esc, empty, true, true, false, Some(120.0)),
            Some(WindowKeyAction::ClosePopover)
        );
        // ポップオーバー展開中かつ通常窓 → ポップオーバー閉鎖のみ
        assert_eq!(
            resolve_player_key_action(&esc, empty, true, false, false, Some(120.0)),
            Some(WindowKeyAction::ClosePopover)
        );
        // ポップオーバー未展開かつフルスクリーン中 → フルスクリーン解除
        assert_eq!(
            resolve_player_key_action(&esc, empty, false, true, false, Some(120.0)),
            Some(WindowKeyAction::ExitFullscreen)
        );
        // ポップオーバー未展開かつ通常窓 → 何もしない
        assert_eq!(
            resolve_player_key_action(&esc, empty, false, false, false, Some(120.0)),
            None
        );

        // PlayerWindowApp 経路での状態遷移（ポップオーバー閉鎖時はフルスクリーン維持、再押下で解除）
        let link = Arc::new(WindowPlaybackLink::new());
        let mut app = PlayerWindowApp::new(Arc::clone(&link), "key-test".to_string(), None);
        app.open_popover = Some(PopoverKind::Speed);
        app.link.set_fullscreen_from_ui(true);
        app.overlay_hide_deadline = Some(Instant::now() + OVERLAY_AUTO_HIDE_DELAY);

        let first = resolve_player_key_action(
            &esc,
            empty,
            app.open_popover.is_some(),
            app.link.window_control_state().fullscreen,
            false,
            Some(120.0),
        )
        .expect("first Escape should close popover");
        assert_eq!(first, WindowKeyAction::ClosePopover);
        app.apply_player_key_action(first, app.link.window_control_state().fullscreen);
        assert_eq!(app.open_popover, None);
        assert!(app.link.window_control_state().fullscreen);
        assert_eq!(app.overlay_hide_deadline, None);

        let second = resolve_player_key_action(
            &esc,
            empty,
            app.open_popover.is_some(),
            app.link.window_control_state().fullscreen,
            false,
            Some(120.0),
        )
        .expect("second Escape should exit fullscreen");
        assert_eq!(second, WindowKeyAction::ExitFullscreen);
        app.apply_player_key_action(second, app.link.window_control_state().fullscreen);
        assert!(!app.link.window_control_state().fullscreen);

        // F トグルと InputEvent 配線
        app.apply_player_key_action(WindowKeyAction::ToggleFullscreen, false);
        assert!(app.link.window_control_state().fullscreen);
        app.apply_player_key_action(
            WindowKeyAction::InputEvent(WindowInputEvent::TogglePause),
            true,
        );
        app.apply_player_key_action(
            WindowKeyAction::InputEvent(WindowInputEvent::SeekRelative(SEEK_SKIP_SECONDS)),
            true,
        );
        app.apply_player_key_action(
            WindowKeyAction::InputEvent(WindowInputEvent::AdjustVolumeTicks(1.0)),
            true,
        );
        app.apply_player_key_action(
            WindowKeyAction::InputEvent(WindowInputEvent::ToggleMute),
            true,
        );
        assert_eq!(
            link.drain_input_events(),
            vec![
                WindowInputEvent::TogglePause,
                WindowInputEvent::SeekRelative(SEEK_SKIP_SECONDS),
                WindowInputEvent::AdjustVolumeTicks(1.0),
                WindowInputEvent::ToggleMute,
            ]
        );
    }
}
