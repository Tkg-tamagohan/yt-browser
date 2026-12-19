//! Windows SystemMediaTransportControls（SMTC）連携と純粋差分フィルタ。
//!
//! 再生状態・タイトル・アーティスト・前後曲可否の変化エッジでのみ WinRT SMTC を更新し、
//! 10Hz の `time-pos` 経路や定常描画ループからの重複呼び出しを抑止する。

use super::link::WindowSmtcState;

#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use windows::core::{factory, HSTRING};
#[cfg(windows)]
use windows::Foundation::TypedEventHandler;
#[cfg(windows)]
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls,
    SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
};
#[cfg(windows)]
use windows::Win32::Foundation::HWND;
#[cfg(windows)]
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
#[cfg(windows)]
use winit::window::Window;

#[cfg(windows)]
use super::borderless_win32::win32_hwnd;
#[cfg(windows)]
use super::link::{WindowInputEvent, WindowPlaybackLink};

/// OS メディアコントロールへ通知する再生状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SmtcPlaybackStatus {
    Closed,
    Stopped,
    Playing,
    Paused,
}

/// ウィンドウとセッションの現在状態から SMTC の再生状態を導出する。
pub(crate) fn derive_playback_status(
    enabled: bool,
    has_media: bool,
    paused: bool,
    eof_reached: bool,
) -> SmtcPlaybackStatus {
    if !enabled || !has_media {
        SmtcPlaybackStatus::Closed
    } else if eof_reached {
        SmtcPlaybackStatus::Stopped
    } else if paused {
        SmtcPlaybackStatus::Paused
    } else {
        SmtcPlaybackStatus::Playing
    }
}

/// SMTC へ反映すべき理想状態。前回適用済み状態との差分検出に用いる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SmtcDesiredState {
    pub enabled: bool,
    pub playback_status: SmtcPlaybackStatus,
    pub title: String,
    pub artist: String,
    pub can_next: bool,
    pub can_previous: bool,
}

impl SmtcDesiredState {
    /// `WindowSmtcState` とウィンドウ再生状態から SMTC の理想状態を組み立てる。
    pub(crate) fn from_window_state(
        smtc: &WindowSmtcState,
        fallback_title: &str,
        has_media: bool,
        paused: bool,
        eof_reached: bool,
    ) -> Self {
        let title = smtc
            .title
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(fallback_title)
            .to_string();
        let artist = smtc
            .artist
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        Self {
            enabled: smtc.enabled,
            playback_status: derive_playback_status(smtc.enabled, has_media, paused, eof_reached),
            title,
            artist,
            can_next: smtc.can_next,
            can_previous: smtc.can_previous,
        }
    }
}

/// 前回適用済み状態と次状態の差分種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SmtcStateDiff {
    pub enabled_changed: bool,
    pub status_changed: bool,
    pub metadata_changed: bool,
    pub nav_changed: bool,
}

impl SmtcStateDiff {
    /// 全項目を更新対象とした差分を返す。
    pub(crate) fn all() -> Self {
        Self {
            enabled_changed: true,
            status_changed: true,
            metadata_changed: true,
            nav_changed: true,
        }
    }

    /// すべての項目が前回適用値と一致していれば `true` を返す。
    pub(crate) fn is_empty(self) -> bool {
        !self.enabled_changed && !self.status_changed && !self.metadata_changed && !self.nav_changed
    }
}

/// 前回適用済みの `SmtcDesiredState` を保持し、同一状態の重複更新を抑止する純粋フィルタ。
#[derive(Debug, Default)]
pub(crate) struct SmtcDiffFilter {
    applied: Option<SmtcDesiredState>,
}

impl SmtcDiffFilter {
    /// 次状態との差分を計算する。
    /// `Closed` の出入りでは OS 側表示のクリア・再設定が必要なため `metadata_changed` を立てる。
    pub(crate) fn compute_diff(&self, next: &SmtcDesiredState) -> SmtcStateDiff {
        match &self.applied {
            None => SmtcStateDiff::all(),
            Some(prev) => {
                let closed_edge = (prev.playback_status == SmtcPlaybackStatus::Closed)
                    != (next.playback_status == SmtcPlaybackStatus::Closed);
                SmtcStateDiff {
                    enabled_changed: prev.enabled != next.enabled,
                    status_changed: prev.playback_status != next.playback_status,
                    metadata_changed: prev.title != next.title
                        || prev.artist != next.artist
                        || closed_edge,
                    nav_changed: prev.can_next != next.can_next
                        || prev.can_previous != next.can_previous,
                }
            }
        }
    }

    /// 適用完了した状態を記録する。
    pub(crate) fn mark_applied(&mut self, state: SmtcDesiredState) {
        self.applied = Some(state);
    }

    /// 記録済み状態を消去する（再初期化時、終了時、反映失敗時）。
    pub(crate) fn reset(&mut self) {
        self.applied = None;
    }

    /// 適用結果を反映する。成功時のみ記録し、失敗時は次回エッジで全項目を再適用できるよう消去する。
    pub(crate) fn record_apply_result(&mut self, desired: &SmtcDesiredState, succeeded: bool) {
        if succeeded {
            self.mark_applied(desired.clone());
        } else {
            self.reset();
        }
    }
}

#[cfg(windows)]
fn map_playback_status(status: SmtcPlaybackStatus) -> MediaPlaybackStatus {
    match status {
        SmtcPlaybackStatus::Closed => MediaPlaybackStatus::Closed,
        SmtcPlaybackStatus::Stopped => MediaPlaybackStatus::Stopped,
        SmtcPlaybackStatus::Playing => MediaPlaybackStatus::Playing,
        SmtcPlaybackStatus::Paused => MediaPlaybackStatus::Paused,
    }
}

#[cfg(windows)]
fn map_smtc_button(button: SystemMediaTransportControlsButton) -> Option<WindowInputEvent> {
    match button {
        SystemMediaTransportControlsButton::Play => Some(WindowInputEvent::MediaPlay),
        SystemMediaTransportControlsButton::Pause => Some(WindowInputEvent::MediaPause),
        SystemMediaTransportControlsButton::Stop => Some(WindowInputEvent::MediaStop),
        SystemMediaTransportControlsButton::Next => Some(WindowInputEvent::MediaNext),
        SystemMediaTransportControlsButton::Previous => Some(WindowInputEvent::MediaPrevious),
        _ => None,
    }
}

/// WinRT `SystemMediaTransportControls` インスタンスと `ButtonPressed` トークンを所有する RAII ハンドル。
#[cfg(windows)]
struct WinrtSmtcHandle {
    controls: SystemMediaTransportControls,
    button_token: Option<i64>,
}

#[cfg(windows)]
impl WinrtSmtcHandle {
    fn acquire(hwnd: HWND, link: Arc<WindowPlaybackLink>) -> windows::core::Result<Self> {
        let interop: ISystemMediaTransportControlsInterop =
            factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
        // SAFETY: `hwnd` は呼び出し側が保持するウィンドウハンドル（無効時は OS 側が HRESULT エラーを返す）であり、
        // 返却される `SystemMediaTransportControls` の COM 参照寿命は `windows::core` ラッパが管理する。
        let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd) }?;
        controls.SetIsPlayEnabled(true)?;
        controls.SetIsPauseEnabled(true)?;
        controls.SetIsStopEnabled(true)?;
        controls.SetIsNextEnabled(false)?;
        controls.SetIsPreviousEnabled(false)?;

        let weak_link = Arc::downgrade(&link);
        let handler = TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_sender, args| {
            let Some(args) = args.as_ref() else {
                return Ok(());
            };
            let Ok(button) = args.Button() else {
                return Ok(());
            };
            let Some(event) = map_smtc_button(button) else {
                return Ok(());
            };
            if let Some(link) = weak_link.upgrade() {
                link.push_input_event(event);
            }
            Ok(())
        });
        let token = controls.ButtonPressed(&handler)?;
        Ok(Self {
            controls,
            button_token: Some(token),
        })
    }

    fn apply_state(
        &self,
        desired: &SmtcDesiredState,
        diff: SmtcStateDiff,
    ) -> windows::core::Result<()> {
        if diff.enabled_changed {
            self.controls.SetIsEnabled(desired.enabled)?;
        }
        if diff.nav_changed {
            self.controls.SetIsNextEnabled(desired.can_next)?;
            self.controls.SetIsPreviousEnabled(desired.can_previous)?;
        }
        if diff.status_changed {
            self.controls
                .SetPlaybackStatus(map_playback_status(desired.playback_status))?;
        }
        if diff.metadata_changed {
            let updater = self.controls.DisplayUpdater()?;
            if desired.playback_status == SmtcPlaybackStatus::Closed {
                updater.ClearAll()?;
                updater.Update()?;
            } else {
                updater.SetType(MediaPlaybackType::Music)?;
                let music = updater.MusicProperties()?;
                music.SetTitle(&HSTRING::from(desired.title.as_str()))?;
                music.SetArtist(&HSTRING::from(desired.artist.as_str()))?;
                updater.Update()?;
            }
        }
        Ok(())
    }

    fn shutdown(&mut self) {
        if let Some(token) = self.button_token.take() {
            if let Err(error) = self.controls.RemoveButtonPressed(token) {
                tracing::warn!(%error, "Windows SMTC ButtonPressed ハンドラの解除に失敗しました");
            }
        }
        let _ = self.controls.SetPlaybackStatus(MediaPlaybackStatus::Closed);
        if let Ok(updater) = self.controls.DisplayUpdater() {
            let _ = updater.ClearAll();
            let _ = updater.Update();
        }
        let _ = self.controls.SetIsEnabled(false);
    }
}

#[cfg(windows)]
impl Drop for WinrtSmtcHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// ウィンドウ単位の Windows SMTC ライフサイクルと差分反映を管理するコントローラ。
#[cfg(windows)]
pub(super) struct WindowSmtcController {
    hwnd: Option<HWND>,
    link: Arc<WindowPlaybackLink>,
    filter: SmtcDiffFilter,
    handle: Option<WinrtSmtcHandle>,
    unavailable: bool,
}

#[cfg(windows)]
impl WindowSmtcController {
    pub(super) fn new(link: Arc<WindowPlaybackLink>) -> Self {
        Self {
            hwnd: None,
            link,
            filter: SmtcDiffFilter::default(),
            handle: None,
            unavailable: false,
        }
    }

    pub(super) fn attach_window(&mut self, window: &Window, initial: &SmtcDesiredState) {
        if let Some(raw_hwnd) = win32_hwnd(window) {
            self.attach_raw_hwnd(HWND(raw_hwnd), initial);
        }
    }

    pub(super) fn attach_raw_hwnd(&mut self, hwnd: HWND, initial: &SmtcDesiredState) {
        self.hwnd = Some(hwnd);
        self.filter.reset();
        self.sync(initial);
    }

    pub(super) fn sync(&mut self, desired: &SmtcDesiredState) {
        let diff = self.filter.compute_diff(desired);
        if diff.is_empty() {
            return;
        }
        if !desired.enabled {
            if let Some(mut handle) = self.handle.take() {
                handle.shutdown();
            }
            self.filter.mark_applied(desired.clone());
            return;
        }
        if self.unavailable {
            self.filter.mark_applied(desired.clone());
            return;
        }
        let mut effective_diff = diff;
        if self.handle.is_none() {
            let Some(hwnd) = self.hwnd else {
                return;
            };
            match WinrtSmtcHandle::acquire(hwnd, Arc::clone(&self.link)) {
                Ok(handle) => {
                    self.handle = Some(handle);
                    effective_diff = SmtcStateDiff::all();
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "Windows SMTC の初期化に失敗したため SMTC を無効化して通常再生を継続します"
                    );
                    self.unavailable = true;
                    self.filter.mark_applied(desired.clone());
                    return;
                }
            }
        }
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        let succeeded = match handle.apply_state(desired, effective_diff) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, "Windows SMTC 状態の反映に失敗しました");
                false
            }
        };
        self.filter.record_apply_result(desired, succeeded);
    }

    pub(super) fn shutdown(&mut self) {
        if let Some(mut handle) = self.handle.take() {
            handle.shutdown();
        }
        self.hwnd = None;
        self.filter.reset();
    }
}

#[cfg(windows)]
impl Drop for WindowSmtcController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> SmtcDesiredState {
        SmtcDesiredState {
            enabled: true,
            playback_status: SmtcPlaybackStatus::Playing,
            title: "Sample Video".to_string(),
            artist: "Sample Channel".to_string(),
            can_next: false,
            can_previous: false,
        }
    }

    #[test]
    fn derive_playback_status_maps_all_states() {
        assert_eq!(
            derive_playback_status(false, true, false, false),
            SmtcPlaybackStatus::Closed
        );
        assert_eq!(
            derive_playback_status(true, false, false, false),
            SmtcPlaybackStatus::Closed
        );
        assert_eq!(
            derive_playback_status(true, true, false, true),
            SmtcPlaybackStatus::Stopped
        );
        assert_eq!(
            derive_playback_status(true, true, true, true),
            SmtcPlaybackStatus::Stopped
        );
        assert_eq!(
            derive_playback_status(true, true, true, false),
            SmtcPlaybackStatus::Paused
        );
        assert_eq!(
            derive_playback_status(true, true, false, false),
            SmtcPlaybackStatus::Playing
        );
    }

    #[test]
    fn desired_state_from_window_state_uses_override_or_fallback_title() {
        let mut smtc = WindowSmtcState::default();
        let fallback_only =
            SmtcDesiredState::from_window_state(&smtc, "Fallback Title", true, false, false);
        assert_eq!(fallback_only.title, "Fallback Title");
        assert_eq!(fallback_only.artist, "");
        assert_eq!(fallback_only.playback_status, SmtcPlaybackStatus::Playing);
        assert!(!fallback_only.can_next);
        assert!(!fallback_only.can_previous);

        smtc.title = Some("  Override Title  ".to_string());
        smtc.artist = Some("  Channel Name ".to_string());
        smtc.can_next = true;
        smtc.can_previous = true;
        let overridden =
            SmtcDesiredState::from_window_state(&smtc, "Fallback Title", true, true, false);
        assert_eq!(overridden.title, "Override Title");
        assert_eq!(overridden.artist, "Channel Name");
        assert_eq!(overridden.playback_status, SmtcPlaybackStatus::Paused);
        assert!(overridden.can_next);
        assert!(overridden.can_previous);
    }

    #[test]
    fn diff_filter_suppresses_duplicates_and_detects_each_edge() {
        let mut filter = SmtcDiffFilter::default();
        let base = sample_state();

        // 初回は全項目が変更扱いになること。
        assert_eq!(filter.compute_diff(&base), SmtcStateDiff::all());
        filter.mark_applied(base.clone());

        // 同一状態の再適用は空差分になること。
        assert!(filter.compute_diff(&base).is_empty());

        // 再生状態のみ変化（Playing -> Paused）。
        let mut paused = base.clone();
        paused.playback_status = SmtcPlaybackStatus::Paused;
        assert_eq!(
            filter.compute_diff(&paused),
            SmtcStateDiff {
                enabled_changed: false,
                status_changed: true,
                metadata_changed: false,
                nav_changed: false,
            }
        );
        filter.mark_applied(paused.clone());
        assert!(filter.compute_diff(&paused).is_empty());

        // タイトル変化。
        let mut title_changed = paused.clone();
        title_changed.title = "Next Video".to_string();
        assert_eq!(
            filter.compute_diff(&title_changed),
            SmtcStateDiff {
                enabled_changed: false,
                status_changed: false,
                metadata_changed: true,
                nav_changed: false,
            }
        );
        filter.mark_applied(title_changed.clone());

        // アーティスト変化。
        let mut artist_changed = title_changed.clone();
        artist_changed.artist = "Another Channel".to_string();
        assert_eq!(
            filter.compute_diff(&artist_changed),
            SmtcStateDiff {
                enabled_changed: false,
                status_changed: false,
                metadata_changed: true,
                nav_changed: false,
            }
        );
        filter.mark_applied(artist_changed.clone());

        // can_next / can_previous 変化。
        let mut nav_changed = artist_changed.clone();
        nav_changed.can_next = true;
        assert_eq!(
            filter.compute_diff(&nav_changed),
            SmtcStateDiff {
                enabled_changed: false,
                status_changed: false,
                metadata_changed: false,
                nav_changed: true,
            }
        );
        filter.mark_applied(nav_changed.clone());

        let mut prev_changed = nav_changed.clone();
        prev_changed.can_previous = true;
        assert_eq!(
            filter.compute_diff(&prev_changed),
            SmtcStateDiff {
                enabled_changed: false,
                status_changed: false,
                metadata_changed: false,
                nav_changed: true,
            }
        );
        filter.mark_applied(prev_changed.clone());

        // Closed への遷移および Closed からの復帰では metadata_changed も立つこと。
        let mut closed = prev_changed.clone();
        closed.playback_status = SmtcPlaybackStatus::Closed;
        assert_eq!(
            filter.compute_diff(&closed),
            SmtcStateDiff {
                enabled_changed: false,
                status_changed: true,
                metadata_changed: true,
                nav_changed: false,
            }
        );
        filter.mark_applied(closed.clone());

        let mut reopened = closed.clone();
        reopened.playback_status = SmtcPlaybackStatus::Playing;
        assert_eq!(
            filter.compute_diff(&reopened),
            SmtcStateDiff {
                enabled_changed: false,
                status_changed: true,
                metadata_changed: true,
                nav_changed: false,
            }
        );
        filter.mark_applied(reopened.clone());

        // enabled 切替。
        let mut disabled = reopened.clone();
        disabled.enabled = false;
        disabled.playback_status = SmtcPlaybackStatus::Closed;
        assert_eq!(
            filter.compute_diff(&disabled),
            SmtcStateDiff {
                enabled_changed: true,
                status_changed: true,
                metadata_changed: true,
                nav_changed: false,
            }
        );
        filter.mark_applied(disabled);

        // reset 後は再度全項目変更扱いになること。
        filter.reset();
        assert_eq!(filter.compute_diff(&base), SmtcStateDiff::all());
    }

    #[test]
    fn diff_filter_resets_on_apply_failure_and_reapplies_all_on_next_edge() {
        let mut filter = SmtcDiffFilter::default();
        let applied = sample_state();
        filter.record_apply_result(&applied, true);
        assert!(filter.compute_diff(&applied).is_empty());

        // タイトルと再生状態を同時変更したが途中失敗したケースを模擬する。
        let mut failed_next = applied.clone();
        failed_next.title = "Updated Title".to_string();
        failed_next.playback_status = SmtcPlaybackStatus::Paused;
        assert_eq!(
            filter.compute_diff(&failed_next),
            SmtcStateDiff {
                enabled_changed: false,
                status_changed: true,
                metadata_changed: true,
                nav_changed: false,
            }
        );
        filter.record_apply_result(&failed_next, false);

        // 次の実状態変化エッジ（例: Paused -> Playing、タイトルは同じ）で全項目が再適用対象になること。
        let mut subsequent = failed_next.clone();
        subsequent.playback_status = SmtcPlaybackStatus::Playing;
        assert_eq!(filter.compute_diff(&subsequent), SmtcStateDiff::all());

        // 成功後は同一状態の重複更新が再び抑止されること。
        filter.record_apply_result(&subsequent, true);
        assert!(filter.compute_diff(&subsequent).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn windows_smtc_button_mapping_and_invalid_hwnd_fallback_do_not_panic() {
        assert_eq!(
            map_smtc_button(SystemMediaTransportControlsButton::Play),
            Some(WindowInputEvent::MediaPlay)
        );
        assert_eq!(
            map_smtc_button(SystemMediaTransportControlsButton::Pause),
            Some(WindowInputEvent::MediaPause)
        );
        assert_eq!(
            map_smtc_button(SystemMediaTransportControlsButton::Stop),
            Some(WindowInputEvent::MediaStop)
        );
        assert_eq!(
            map_smtc_button(SystemMediaTransportControlsButton::Next),
            Some(WindowInputEvent::MediaNext)
        );
        assert_eq!(
            map_smtc_button(SystemMediaTransportControlsButton::Previous),
            Some(WindowInputEvent::MediaPrevious)
        );
        assert_eq!(
            map_smtc_button(SystemMediaTransportControlsButton::Record),
            None
        );

        // 無効な HWND（ヘッドレス・非対応環境相当）でもパニックせず SMTC 無効フォールバックになること。
        let link = Arc::new(WindowPlaybackLink::new());
        let mut controller = WindowSmtcController::new(Arc::clone(&link));
        let desired = sample_state();
        controller.attach_raw_hwnd(HWND(std::ptr::null_mut()), &desired);
        assert!(controller.unavailable);
        assert!(controller.handle.is_none());

        // 以降の更新・無効化・shutdown・Drop でもパニックしないこと。
        let mut paused = desired.clone();
        paused.playback_status = SmtcPlaybackStatus::Paused;
        controller.sync(&paused);
        let mut disabled = paused.clone();
        disabled.enabled = false;
        disabled.playback_status = SmtcPlaybackStatus::Closed;
        controller.sync(&disabled);
        controller.shutdown();
        drop(controller);
    }

    #[cfg(windows)]
    #[test]
    fn windows_smtc_disabled_at_startup_skips_winrt_initialization() {
        let link = Arc::new(WindowPlaybackLink::new());
        let mut controller = WindowSmtcController::new(link);
        let mut desired = sample_state();
        desired.enabled = false;
        desired.playback_status = SmtcPlaybackStatus::Closed;
        controller.attach_raw_hwnd(HWND(std::ptr::null_mut()), &desired);
        // 起動時無効では WinRT 取得自体を行わないため unavailable にならず、ハンドルも未作成。
        assert!(!controller.unavailable);
        assert!(controller.handle.is_none());
        controller.shutdown();
    }
}
