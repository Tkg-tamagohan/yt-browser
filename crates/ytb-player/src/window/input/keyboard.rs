//! 再生窓の無修飾キーボード操作の解決と適用。

use winit::event::{ElementState, KeyEvent};
use winit::keyboard::{Key, ModifiersState, NamedKey};

use crate::overlay::SEEK_SKIP_SECONDS;

use super::super::link::WindowInputEvent;
use super::super::PlayerWindowApp;

/// 再生窓の無修飾キーボード操作から解決される実行アクション。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::window) enum WindowKeyAction {
    InputEvent(WindowInputEvent),
    ToggleFullscreen,
    ClosePopover,
    ExitFullscreen,
}

pub(in crate::window) fn unmodified_frame_step_key(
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
pub(in crate::window) fn resolve_player_key_action(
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
            } else if text.eq_ignore_ascii_case("s") {
                Some(WindowKeyAction::InputEvent(
                    WindowInputEvent::RequestScreenshot,
                ))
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

impl PlayerWindowApp {
    pub(super) fn apply_player_key_action(&mut self, action: WindowKeyAction, is_fullscreen: bool) {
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

    pub(in crate::window) fn handle_keyboard_input(&mut self, event: &KeyEvent) {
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
