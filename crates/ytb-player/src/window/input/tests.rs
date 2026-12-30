//! `window::input` モジュールの単体テスト。

use super::super::geometry::OVERLAY_AUTO_HIDE_DELAY;
use super::*;
use crate::overlay::{PopoverKind, SEEK_SKIP_SECONDS};
use crate::window::{WindowInputEvent, WindowPlaybackLink};
use std::sync::Arc;
use std::time::Instant;
use winit::keyboard::{Key, ModifiersState, NamedKey};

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

/// P1-KEY-01: 無修飾 `s`/`S` が `RequestScreenshot` へ解決され、修飾キー押下時は拒否されること。
#[test]
fn p1_key_01_screenshot_key_s_requires_no_modifiers() {
    for ch in ["s", "S"] {
        assert_eq!(
            resolve_player_key_action(
                &Key::Character(ch.into()),
                ModifiersState::empty(),
                false,
                false,
                false,
                Some(120.0),
            ),
            Some(WindowKeyAction::InputEvent(
                WindowInputEvent::RequestScreenshot
            )),
            "unmodified {ch} should request screenshot"
        );
        for mods in [
            ModifiersState::CONTROL,
            ModifiersState::SHIFT,
            ModifiersState::ALT,
            ModifiersState::SUPER,
        ] {
            assert_eq!(
                resolve_player_key_action(
                    &Key::Character(ch.into()),
                    mods,
                    false,
                    false,
                    false,
                    Some(120.0),
                ),
                None,
                "modified {ch} ({mods:?}) must be ignored"
            );
        }
    }

    let link = Arc::new(WindowPlaybackLink::new());
    let mut app = PlayerWindowApp::new(Arc::clone(&link), "test".to_string(), None);
    app.apply_player_key_action(
        WindowKeyAction::InputEvent(WindowInputEvent::RequestScreenshot),
        false,
    );
    assert_eq!(
        link.drain_input_events(),
        vec![WindowInputEvent::RequestScreenshot]
    );
}
