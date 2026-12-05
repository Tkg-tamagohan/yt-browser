//! `ytb-core` のポートトレイトに対する Tauri アダプタ実装。
//!
//! WebView2 サスペンド中のイベント抑止・dirty マーク・復帰（`util::webview_suspend`）や
//! Tauri プラグイン（通知・ウィンドウ・モニター列挙）をここに閉じ込める。

use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;

use crate::util::webview_suspend::{
    suppress_emit_if_suspended, DirtyDomain, WebviewSuspendController,
};
use ytb_core::ports::{EventSink, MonitorProvider, NotifierPort, PopupWindowPort};

/// Tauri の `AppHandle` をバックエンドに持つ `EventSink` 実装。
///
/// イベント名のプレフィックスに応じて `DirtyDomain` を判定し、
/// WebView2 サスペンド中は送出を抑止して dirty フラグだけ立てる。
#[derive(Clone)]
pub(crate) struct TauriEventSink {
    app: AppHandle,
}

impl TauriEventSink {
    pub(crate) fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl EventSink for TauriEventSink {
    fn emit_json(&self, event: &str, payload: serde_json::Value) {
        let domain = if event.starts_with("feed://") {
            Some(DirtyDomain::Feed)
        } else if event.starts_with("livewait://") {
            Some(DirtyDomain::Live)
        } else if event.starts_with("player://") || event.starts_with("sponsor://") {
            Some(DirtyDomain::Player)
        } else {
            None
        };
        if let Some(d) = domain {
            if suppress_emit_if_suspended(&self.app, d) {
                return;
            }
        }
        if let Err(e) = self.app.emit(event, payload) {
            tracing::warn!(event, error = %e, "イベントの送出に失敗");
        }
    }

    fn wake_host(&self) {
        if let Some(ctrl) = self.app.try_state::<WebviewSuspendController>() {
            ctrl.wake_for_background_ipc(&self.app);
        }
    }
}

/// Tauri 通知プラグインによる `NotifierPort` 実装。
#[derive(Clone)]
pub(crate) struct TauriNotifier {
    app: AppHandle,
}

impl TauriNotifier {
    pub(crate) fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl NotifierPort for TauriNotifier {
    fn notify(&self, title: &str, body: &str) {
        if let Err(e) = self
            .app
            .notification()
            .builder()
            .title(title)
            .body(body)
            .show()
        {
            tracing::warn!(error = %e, "新着のデスクトップ通知に失敗");
        }
    }
}

/// Tauri の `WebviewWindow` による `PopupWindowPort` 実装。
#[derive(Clone)]
pub(crate) struct TauriPopupWindow {
    app: AppHandle,
}

impl TauriPopupWindow {
    pub(crate) fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl PopupWindowPort for TauriPopupWindow {
    fn close_popup(&self, video_id: &str) {
        let label = ytb_core::chat::popup_label(video_id);
        if let Some(w) = self.app.get_webview_window(&label) {
            if let Err(e) = w.close() {
                tracing::warn!(video_id, error = %e, "チャットポップアップ窓の自動クローズに失敗");
            }
        }
    }
}

/// Tauri の `available_monitors` による `MonitorProvider` 実装。
#[derive(Clone)]
pub(crate) struct TauriMonitorProvider {
    app: AppHandle,
}

impl TauriMonitorProvider {
    pub(crate) fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl MonitorProvider for TauriMonitorProvider {
    fn monitor_names(&self) -> Option<Vec<Option<String>>> {
        self.app.available_monitors().ok().map(|list| {
            list.iter()
                .map(|m| m.name().map(|n| n.to_string()))
                .collect()
        })
    }
}
