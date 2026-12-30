//! 単一 `Popover` 階層メニュー（設定ルート・再生速度・字幕・音声出力先）のヒット分類・スクロール・開閉操作。

use crate::model::SidSelection;
use crate::overlay::{
    quantize_duration_sec, quantize_position_sec, ControlWidget, HitZone, PopoverItemId,
    PopoverKind,
};

use super::super::link::WindowInputEvent;
use super::super::PlayerWindowApp;

/// ポップオーバー展開中の左押下に対する処理分岐。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::window) enum PopoverLeftPressDecision {
    PressItem(PopoverItemId),
    ConsumeBackground,
    PressAnchor(ControlWidget),
    PassthroughResize,
    DismissOutside,
}

/// ポップオーバー展開中の左押下を分類する。
/// Zone 1 リサイズ帯（`HitZone::Resize`）はポップオーバーと幾何的に非重複のため
/// 外クリック閉鎖へ吸収せず通常のリサイズ開始経路へ通す。
pub(in crate::window) fn classify_left_press_while_popover_open(
    hit: HitZone,
) -> PopoverLeftPressDecision {
    match hit {
        HitZone::PopoverItem(id) => PopoverLeftPressDecision::PressItem(id),
        HitZone::PopoverBackground => PopoverLeftPressDecision::ConsumeBackground,
        HitZone::ControlBarWidget(widget @ ControlWidget::SettingsButton) => {
            PopoverLeftPressDecision::PressAnchor(widget)
        }
        HitZone::Resize(_) => PopoverLeftPressDecision::PassthroughResize,
        _ => PopoverLeftPressDecision::DismissOutside,
    }
}

/// ポップオーバー内のマウスホイール移動量を端数蓄積しつつ新しいスクロール先頭インデックスを計算する。
/// 下方向ホイール（負の ticks）でオフセットを増やし、上方向ホイール（正の ticks）で減らす。
/// 高分解能マウスやタッチパッドの微小連続入力は `|accum| >= 1.0` に達した整数分だけ進める。
pub(in crate::window) fn accumulate_popover_wheel_scroll(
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

impl PlayerWindowApp {
    pub(in crate::window) fn toggle_settings_popover(&mut self, win_size_logical: (f64, f64)) {
        if self.open_popover.is_some() {
            self.close_popover();
            return;
        }
        self.navigate_popover(PopoverKind::SettingsRoot, win_size_logical);
    }

    pub(in crate::window) fn navigate_popover(
        &mut self,
        next: PopoverKind,
        win_size_logical: (f64, f64),
    ) {
        let snap = self.link.overlay_snapshot();
        let position_sec = quantize_position_sec(self.current_playback_position_seconds());
        let duration_sec = quantize_duration_sec(snap.duration);
        let has_hour = position_sec >= 3600 || duration_sec.unwrap_or(0) >= 3600;
        self.open_popover = Some(next);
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

    pub(in crate::window) fn apply_popover_item_selection(
        &mut self,
        item: PopoverItemId,
        win_size_logical: (f64, f64),
    ) {
        match item {
            // 1) 階層遷移（閉じない）
            PopoverItemId::BackToSettings => {
                self.navigate_popover(PopoverKind::SettingsRoot, win_size_logical);
            }
            PopoverItemId::OpenQuality => {
                self.navigate_popover(PopoverKind::Quality, win_size_logical);
            }
            PopoverItemId::OpenSpeed => {
                self.navigate_popover(PopoverKind::Speed, win_size_logical);
            }
            PopoverItemId::OpenSubtitle => {
                self.navigate_popover(PopoverKind::Subtitle, win_size_logical);
            }
            PopoverItemId::OpenAudioDevice => {
                self.navigate_popover(PopoverKind::AudioDevice, win_size_logical);
                if self.open_popover == Some(PopoverKind::AudioDevice) {
                    let snap = self.link.overlay_snapshot();
                    if !snap.audio_devices_loaded && !snap.audio_devices_loading {
                        self.link
                            .push_input_event(WindowInputEvent::RefreshAudioDevices);
                    }
                }
            }
            // 2) 維持アクション（閉じない）
            PopoverItemId::AudioDeviceRefresh => {
                let snap = self.link.overlay_snapshot();
                if !snap.audio_devices_loading {
                    self.link
                        .push_input_event(WindowInputEvent::RefreshAudioDevices);
                }
            }
            PopoverItemId::CycleLoop => {
                self.link
                    .push_input_event(WindowInputEvent::RequestCycleLoop);
            }
            PopoverItemId::CycleAbLoop => {
                self.link.push_input_event(WindowInputEvent::CycleAbLoop);
            }
            // 3) 完了閉鎖
            PopoverItemId::QualityOption { rev, index } => {
                self.link
                    .push_input_event(WindowInputEvent::SelectQuality { rev, index });
                self.close_popover();
            }
            PopoverItemId::CopyLink => {
                self.link
                    .push_input_event(WindowInputEvent::RequestCopyLink);
                self.close_popover();
            }
            PopoverItemId::AddBookmark => {
                self.link
                    .push_input_event(WindowInputEvent::RequestAddBookmark);
                self.close_popover();
            }
            PopoverItemId::ChatPopout => {
                self.link
                    .push_input_event(WindowInputEvent::RequestChatPopout);
                self.close_popover();
            }
            PopoverItemId::Speed(centi) => {
                self.link
                    .push_input_event(WindowInputEvent::SetSpeed(f64::from(centi) / 100.0));
                self.close_popover();
            }
            PopoverItemId::SubtitleNo => {
                self.link
                    .push_input_event(WindowInputEvent::SetSid(SidSelection::No));
                self.close_popover();
            }
            PopoverItemId::SubtitleAuto => {
                self.link
                    .push_input_event(WindowInputEvent::SetSid(SidSelection::Auto));
                self.close_popover();
            }
            PopoverItemId::SubtitleTrack(id) => {
                self.link
                    .push_input_event(WindowInputEvent::SetSid(SidSelection::Track(id)));
                self.close_popover();
            }
            PopoverItemId::AudioDeviceAuto => {
                self.link
                    .push_input_event(WindowInputEvent::SelectAudioDeviceAuto);
                self.close_popover();
            }
            PopoverItemId::AudioDevice { rev, index } => {
                self.link
                    .push_input_event(WindowInputEvent::SelectAudioDevice { rev, index });
                self.close_popover();
            }
        }
    }

    pub(in crate::window) fn dismiss_popover_outside_click(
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
}
