//! 再生窓の入力イベント・リサイズ／移動・ポップオーバー操作モジュール。

mod keyboard;
mod mouse_button;
mod pointer;
mod popover;
#[cfg(test)]
mod tests;

#[cfg(not(windows))]
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use winit::dpi::PhysicalSize;

use crate::overlay::effective_overlay_scale;

use super::geometry::sanitize_scale;
#[cfg(not(windows))]
use super::geometry::{
    compute_non_windows_dar_corrected_size, decide_non_windows_resize_action,
    NonWindowsResizeAction,
};
use super::PlayerWindowApp;

#[cfg(test)]
pub(super) use keyboard::{resolve_player_key_action, unmodified_frame_step_key, WindowKeyAction};
pub(super) use pointer::ActiveControlDrag;
pub use pointer::RightClickPauseTracker;
#[cfg(test)]
pub(super) use pointer::{mouse_wheel_volume_ticks, should_emit_seek_on_release};
#[cfg(test)]
pub(super) use popover::{
    accumulate_popover_wheel_scroll, classify_left_press_while_popover_open,
    PopoverLeftPressDecision,
};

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
}
