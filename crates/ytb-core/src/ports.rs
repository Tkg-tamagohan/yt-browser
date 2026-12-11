//! UI ホスト（Tauri / 将来の GPUI）と `ytb-core` ドメイン層を疎結合につなぐポート定義。
//!
//! 下位共有層に配置することで、ドメイン層の各モジュールが相互循環を起こさずに
//! イベント送出・デスクトップ通知・ポップアップ窓閉鎖・モニター列挙へアクセスできる。

/// アプリケーションイベントの送出先（Tauri の `Emitter` や将来の GPUI イベントバスを抽象化）。
pub trait EventSink: Send + Sync {
    /// 指定イベント名と JSON ペイロードを送出する。
    ///
    /// 実装側（例: `TauriEventSink`）はイベント種別に応じて
    /// WebView サスペンド中の抑止・dirty マーク・復帰（wake）などを透過的に処理できる。
    fn emit_json(&self, event: &str, payload: serde_json::Value);

    /// バックグラウンド要因（ライブ待機の自動再生や deep link 等）により
    /// UI ホストのサスペンド復帰が必要なときに呼ぶ。既定実装は何もしない。
    fn wake_host(&self) {}
}

/// シリアライズ可能なペイロードを `EventSink::emit_json` へ送出するヘルパ。
pub fn emit_event<T: serde::Serialize>(sink: &dyn EventSink, event: &str, payload: &T) {
    match serde_json::to_value(payload) {
        Ok(value) => sink.emit_json(event, value),
        Err(e) => tracing::warn!(event, error = %e, "イベントペイロードの直列化に失敗"),
    }
}

/// テストやヘッドレス実行向けの何もしない `EventSink`。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn emit_json(&self, _event: &str, _payload: serde_json::Value) {}
}

/// デスクトップ通知の送出ポート（`feed` の新着通知で利用）。
pub trait NotifierPort: Send + Sync {
    /// タイトルと本文で OS 通知を 1 件送出する。失敗は実装側でログに留める。
    fn notify(&self, title: &str, body: &str);
}

/// テストやヘッドレス実行向けの何もしない `NotifierPort`。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopNotifier;

impl NotifierPort for NoopNotifier {
    fn notify(&self, _title: &str, _body: &str) {}
}

/// チャットポップアップ窓の閉鎖ポート（`chat::popup` / `chat::poller` で利用）。
pub trait PopupWindowPort: Send + Sync {
    /// 指定動画のチャットポップアップ窓が開いていれば閉じる。存在しなければ何もしない。
    fn close_popup(&self, video_id: &str);
}

/// テストやヘッドレス実行向けの何もしない `PopupWindowPort`。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPopupWindow;

impl PopupWindowPort for NoopPopupWindow {
    fn close_popup(&self, _video_id: &str) {}
}

/// 接続中モニターの一覧取得ポート（`mpv::manager` の `--screen` 解決・再生窓整列で利用）。
pub trait MonitorProvider: Send + Sync {
    /// 現在接続中モニターの表示名一覧を返す（列挙失敗時は `None`）。
    fn monitor_names(&self) -> Option<Vec<Option<String>>>;

    /// 現在接続中モニターの詳細一覧（座標・解像度・プライマリ）を返す。
    fn list_monitors(&self) -> Vec<crate::model::MonitorInfo> {
        Vec::new()
    }

    /// 指定ネイティブ窓 ID（Windows では HWND）が現在表示中のモニター情報を返す。
    /// 取得できない場合や非対応環境では `None` を返す。
    fn monitor_for_window_id(&self, _window_id: u64) -> Option<crate::model::MonitorInfo> {
        None
    }
}

/// テストやヘッドレス実行向けの何もしない `MonitorProvider`。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMonitorProvider;

impl MonitorProvider for NoopMonitorProvider {
    fn monitor_names(&self) -> Option<Vec<Option<String>>> {
        None
    }
}
