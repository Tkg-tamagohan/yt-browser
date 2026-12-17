//! `ytb-core` のポートトレイトに対する GPUI / Windows アダプタ実装。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;
use ytb_core::ports::{AppEvent, EventSink, MonitorProvider, NotifierPort, PopupWindowPort};

use crate::platform;

type WakeCallback = Arc<dyn Fn() + Send + Sync>;
type PopupCloser = Box<dyn Fn() + Send + Sync>;

/// バックグラウンドからのイベントを broadcast チャネルで UI 側へ配信する `EventSink` 実装。
///
/// アイドル時はポーリングを行わず、イベント受信時のみ購読者へ通知する（`M5 == 0.0` 維持）。
#[derive(Clone)]
pub struct GpuiEventSink {
    tx: broadcast::Sender<Arc<AppEvent>>,
    on_wake: Arc<Mutex<Option<WakeCallback>>>,
}

impl Default for GpuiEventSink {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuiEventSink {
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(256);
        Self {
            tx,
            on_wake: Arc::new(Mutex::new(None)),
        }
    }

    /// UI 側でイベントを購読するための受信端を返す。
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<AppEvent>> {
        self.tx.subscribe()
    }

    /// `wake_host()` 時に前面化や再描画を行うコールバックを登録する。
    pub fn set_wake_handler(&self, handler: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.on_wake.lock() {
            *guard = Some(handler);
        }
    }
}

impl EventSink for GpuiEventSink {
    fn emit(&self, event: Arc<AppEvent>) {
        let _ = self.tx.send(event);
    }

    fn wake_host(&self) {
        let handler = self.on_wake.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = handler {
            cb();
        }
    }
}

/// チャットポップアップ窓の閉鎖ポート。
#[derive(Clone, Default)]
pub struct GpuiPopupWindow {
    closers: Arc<Mutex<HashMap<String, PopupCloser>>>,
}

impl GpuiPopupWindow {
    pub fn new() -> Self {
        Self::default()
    }

    /// 指定 `video_id` のポップアップ窓クローズハンドラを登録する。
    pub fn register_popup<F>(&self, video_id: &str, close_fn: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        if let Ok(mut map) = self.closers.lock() {
            map.insert(video_id.to_string(), Box::new(close_fn));
        }
    }

    /// 指定 `video_id` のポップアップ窓クローズハンドラを解除する。
    pub fn unregister_popup(&self, video_id: &str) {
        if let Ok(mut map) = self.closers.lock() {
            map.remove(video_id);
        }
    }

    /// 登録済みの全ポップアップ窓クローズハンドラを実行して取り除く（終了時整合用）。
    pub fn close_all_popups(&self) {
        let closers: Vec<PopupCloser> = self
            .closers
            .lock()
            .ok()
            .map(|mut m| m.drain().map(|(_, cb)| cb).collect())
            .unwrap_or_default();
        for close_fn in closers {
            close_fn();
        }
    }
}

impl crate::shell::PopupWindowRegistry for GpuiPopupWindow {
    fn register_popup(&self, video_id: &str, close_fn: Box<dyn Fn() + Send + Sync>) {
        GpuiPopupWindow::register_popup(self, video_id, close_fn);
    }

    fn unregister_popup(&self, video_id: &str) {
        GpuiPopupWindow::unregister_popup(self, video_id);
    }
}

impl PopupWindowPort for GpuiPopupWindow {
    fn close_popup(&self, video_id: &str) {
        let closer = self
            .closers
            .lock()
            .ok()
            .and_then(|mut m| m.remove(video_id));
        if let Some(close_fn) = closer {
            close_fn();
        }
    }
}

/// Win32 API により接続中モニター名一覧を取得する `MonitorProvider` 実装。
#[derive(Clone, Default)]
pub struct GpuiMonitorProvider;

impl GpuiMonitorProvider {
    pub fn new() -> Self {
        Self
    }
}

impl MonitorProvider for GpuiMonitorProvider {
    fn monitor_names(&self) -> Option<Vec<Option<String>>> {
        platform::enumerate_monitor_names()
    }

    fn list_monitors(&self) -> Vec<ytb_core::model::MonitorInfo> {
        platform::enumerate_monitors()
    }

    fn monitor_for_window_id(&self, window_id: u64) -> Option<ytb_core::model::MonitorInfo> {
        platform::monitor_for_window_id(window_id)
    }
}

/// 既存 `windows-sys` を用いたデスクトップ通知（`NotifierPort` 実装）。
#[derive(Clone, Default)]
pub struct WinNotifier {
    suppressed: bool,
}

impl WinNotifier {
    pub fn new(suppressed: bool) -> Self {
        Self { suppressed }
    }
}

impl NotifierPort for WinNotifier {
    fn notify(&self, title: &str, body: &str) {
        if self.suppressed {
            return;
        }
        if let Err(e) = platform::notification::show_notification(title, body) {
            tracing::warn!(error = %e, "デスクトップ通知の送出に失敗");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[test]
    fn event_sink_broadcasts_and_wakes() {
        let sink = GpuiEventSink::new();
        let mut rx = sink.subscribe();
        let woke = Arc::new(AtomicBool::new(false));
        let woke_clone = Arc::clone(&woke);
        sink.set_wake_handler(Arc::new(move || {
            woke_clone.store(true, Ordering::SeqCst);
        }));

        sink.wake_host();
        assert!(woke.load(Ordering::SeqCst));

        sink.emit(Arc::new(AppEvent::OpenUrl(ytb_core::model::OpenUrlItem {
            seq: 1,
            url: "yt-browser://open".to_string(),
        })));
        let ev = rx.try_recv().expect("event received");
        assert_eq!(ev.event_name(), "app://open_url");
        match ev.as_ref() {
            AppEvent::OpenUrl(item) => {
                assert_eq!(item.seq, 1);
                assert_eq!(item.url, "yt-browser://open");
            }
            other => panic!("expected OpenUrl, got {other:?}"),
        }
    }

    #[test]
    fn popup_window_invokes_registered_closer_once() {
        let popup = GpuiPopupWindow::new();
        let closed = Arc::new(AtomicBool::new(false));
        let closed_clone = Arc::clone(&closed);
        popup.register_popup("abc12345678", move || {
            closed_clone.store(true, Ordering::SeqCst);
        });
        popup.close_popup("abc12345678");
        assert!(closed.load(Ordering::SeqCst));
        // 2 回目は no-op
        popup.close_popup("abc12345678");
    }

    /// AD-02: `close_all_popups` は登録済みの全ポップアップを 1 回ずつ閉じ、解除済みは呼ばない。
    #[test]
    fn popup_window_close_all_invokes_all_registered_and_respects_unregister() {
        let popup = GpuiPopupWindow::new();
        let a = Arc::new(AtomicBool::new(false));
        let b = Arc::new(AtomicBool::new(false));
        let c = Arc::new(AtomicBool::new(false));
        let a_c = Arc::clone(&a);
        let b_c = Arc::clone(&b);
        let c_c = Arc::clone(&c);
        popup.register_popup("vidA0000001", move || a_c.store(true, Ordering::SeqCst));
        popup.register_popup("vidB0000002", move || b_c.store(true, Ordering::SeqCst));
        popup.register_popup("vidC0000003", move || c_c.store(true, Ordering::SeqCst));
        popup.unregister_popup("vidB0000002");

        popup.close_all_popups();
        assert!(a.load(Ordering::SeqCst));
        assert!(!b.load(Ordering::SeqCst));
        assert!(c.load(Ordering::SeqCst));
    }

    /// AD-01: 先行 `subscribe()` しておけば UI 起動前に発火した複数イベントを欠落なく順序保持して受信できる。
    #[test]
    fn early_subscribe_buffers_multiple_startup_events_without_loss() {
        let sink = GpuiEventSink::new();
        let mut early_rx = sink.subscribe();

        let emitted = [
            Arc::new(AppEvent::FeedNewItems(ytb_core::model::FeedNewItems {
                count: 3,
            })),
            Arc::new(AppEvent::PlayerClosed { instance_id: 1 }),
            Arc::new(AppEvent::OpenUrl(ytb_core::model::OpenUrlItem {
                seq: 1,
                url: "https://youtu.be/dQw4w9WgXcQ".to_string(),
            })),
        ];
        for ev in &emitted {
            sink.emit(Arc::clone(ev));
        }

        // 発火後に購読開始した受信端は起動前イベントを受け取れない（遅延 subscribe 時の欠落再現）
        let mut late_rx = sink.subscribe();
        assert!(matches!(
            late_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));

        // 先行 subscribe 済み受信端は全件を FIFO 順で欠落なく受信でき、同一 Arc を共有する
        for expected in &emitted {
            let actual = early_rx
                .try_recv()
                .expect("early subscriber must receive startup event");
            assert!(Arc::ptr_eq(&actual, expected));
        }
        assert!(matches!(
            early_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}
