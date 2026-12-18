//! 既存 `windows-sys` を用いた Windows デスクトップ通知（新規外部クレート追加ゼロ）。
//!
//! 単一ワーカースレッド＋有界キュー＋終了シグナル連動で
//! `Shell_NotifyIconW`（`NIF_INFO` バルーン通知）を送出し、
//! 待機中は `Condvar::wait` による完全ブロッキング待機（ポーリング 0）を維持する。
//! アプリ終了時は `shutdown_notification_worker()` で表示中のトレイアイコンを
//! 確実に `NIM_DELETE` してワーカースレッドをタイムアウト付きで回収する。

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 通知キューの最大保留件数（有界上限）。
const MAX_PENDING_NOTIFICATIONS: usize = 16;

/// バルーン通知の表示後にトレイアイコンを自動撤去するまでの既定時間。
#[cfg(windows)]
const DEFAULT_DISPLAY_DURATION: Duration = Duration::from_secs(6);

/// 通知バックエンドの抽象化（本番は Win32 `Shell_NotifyIconW`、テストはモック）。
#[cfg(any(windows, test))]
trait NotificationBackend: Send + 'static {
    fn show(&mut self, title: &str, body: &str) -> Result<(), String>;
    fn hide(&mut self);
    fn cleanup(&mut self);
}

#[cfg(any(windows, test))]
struct WorkerState {
    queue: VecDeque<(String, String)>,
    shutdown: bool,
    exited: bool,
}

/// 単一ワーカースレッド＋有界キューによる通知ディスパッチャ。
#[cfg(any(windows, test))]
struct NotificationWorker {
    shared: Arc<(Mutex<WorkerState>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(windows, test))]
impl NotificationWorker {
    fn spawn<B: NotificationBackend>(
        mut backend: B,
        display_duration: Duration,
    ) -> Result<Self, String> {
        let shared = Arc::new((
            Mutex::new(WorkerState {
                queue: VecDeque::new(),
                shutdown: false,
                exited: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("ytb-win-notify".to_string())
            .spawn(move || {
                run_worker_loop(&worker_shared, &mut backend, display_duration);
            })
            .map_err(|e| format!("通知ワーカーの起動に失敗: {e}"))?;
        Ok(Self {
            shared,
            handle: Some(handle),
        })
    }

    fn enqueue(&self, title: String, body: String) -> Result<(), String> {
        let (lock, cvar) = &*self.shared;
        let mut state = lock
            .lock()
            .map_err(|_| "通知キューロックが汚染されています".to_string())?;
        if state.shutdown {
            return Ok(());
        }
        if state.queue.len() >= MAX_PENDING_NOTIFICATIONS {
            state.queue.pop_front();
            tracing::warn!(
                max = MAX_PENDING_NOTIFICATIONS,
                "Windows 通知キューが上限に達したため最古の未送出通知を破棄しました"
            );
        }
        state.queue.push_back((title, body));
        cvar.notify_one();
        Ok(())
    }

    /// 終了シグナルを送り、表示中の通知を即時撤去してタイムアウト付きでスレッドを回収する。
    ///
    /// タイムアウト内にワーカーが終了・回収できた場合 `true` を返す。
    fn shutdown(mut self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.shared;
        let exited = if let Ok(mut state) = lock.lock() {
            state.shutdown = true;
            state.queue.clear();
            cvar.notify_all();

            let deadline = Instant::now() + timeout;
            loop {
                if state.exited {
                    break true;
                }
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break false;
                };
                if rem.is_zero() {
                    break false;
                }
                match cvar.wait_timeout(state, rem) {
                    Ok((next, _)) => state = next,
                    Err(_) => break false,
                }
            }
        } else {
            false
        };

        if exited {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
        exited
    }
}

#[cfg(any(windows, test))]
fn run_worker_loop<B: NotificationBackend>(
    shared: &Arc<(Mutex<WorkerState>, Condvar)>,
    backend: &mut B,
    display_duration: Duration,
) {
    let (lock, cvar) = &**shared;
    let mut active = false;
    let mut hide_deadline = Instant::now();

    loop {
        let next_item = {
            let Ok(mut state) = lock.lock() else {
                break;
            };
            loop {
                if state.shutdown {
                    break None;
                }
                if let Some(item) = state.queue.pop_front() {
                    break Some(item);
                }
                if active {
                    let now = Instant::now();
                    if now >= hide_deadline {
                        break None;
                    }
                    let rem = hide_deadline.saturating_duration_since(now);
                    match cvar.wait_timeout(state, rem) {
                        Ok((next, _)) => state = next,
                        Err(_) => break None,
                    }
                } else {
                    // 非表示・キュー空時は完全ブロッキング待機（ポーリング 0）
                    match cvar.wait(state) {
                        Ok(next) => state = next,
                        Err(_) => break None,
                    }
                }
            }
        };

        match next_item {
            Some((title, body)) => match backend.show(&title, &body) {
                Ok(()) => {
                    active = true;
                    hide_deadline = Instant::now() + display_duration;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Windows バルーン通知の送出に失敗");
                }
            },
            None => {
                let shutting_down = lock.lock().map(|s| s.shutdown).unwrap_or(true);
                if shutting_down {
                    break;
                }
                if active && Instant::now() >= hide_deadline {
                    backend.hide();
                    active = false;
                }
            }
        }
    }

    if active {
        backend.hide();
    }
    backend.cleanup();

    if let Ok(mut state) = lock.lock() {
        state.exited = true;
        cvar.notify_all();
    }
}

#[cfg(windows)]
struct GlobalNotificationSlot {
    worker: Option<NotificationWorker>,
    shutting_down: bool,
}

#[cfg(windows)]
static NOTIFICATION_SLOT: Mutex<GlobalNotificationSlot> = Mutex::new(GlobalNotificationSlot {
    worker: None,
    shutting_down: false,
});

/// デスクトップ通知を 1 件送出する。
#[cfg(windows)]
pub fn show_notification(title: &str, body: &str) -> Result<(), String> {
    let mut slot = NOTIFICATION_SLOT
        .lock()
        .map_err(|_| "通知ワーカー管理ロックが汚染されています".to_string())?;
    if slot.shutting_down {
        return Ok(());
    }
    if slot.worker.is_none() {
        slot.worker = Some(NotificationWorker::spawn(
            WinNotificationBackend::new(),
            DEFAULT_DISPLAY_DURATION,
        )?);
    }
    if let Some(worker) = slot.worker.as_ref() {
        worker.enqueue(title.to_string(), body.to_string())?;
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn show_notification(_title: &str, _body: &str) -> Result<(), String> {
    Ok(())
}

/// アプリ終了時に通知ワーカーへ終了シグナルを送り、表示中トレイアイコンを撤去して回収する。
#[cfg(windows)]
pub fn shutdown_notification_worker(timeout: Duration) {
    let worker = match NOTIFICATION_SLOT.lock() {
        Ok(mut slot) => {
            slot.shutting_down = true;
            slot.worker.take()
        }
        Err(_) => None,
    };
    if let Some(worker) = worker {
        if !worker.shutdown(timeout) {
            tracing::warn!(
                timeout_ms = timeout.as_millis() as u64,
                "Windows 通知ワーカーの回収がタイムアウトしました"
            );
        }
    }
}

#[cfg(not(windows))]
pub fn shutdown_notification_worker(_timeout: Duration) {}

#[cfg(windows)]
fn copy_wide_truncated(dst: &mut [u16], src: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max_units = dst.len() - 1;
    let mut written = 0usize;
    for ch in src.chars() {
        let mut buf = [0u16; 2];
        let encoded = ch.encode_utf16(&mut buf);
        if written + encoded.len() > max_units {
            break;
        }
        dst[written..written + encoded.len()].copy_from_slice(encoded);
        written += encoded.len();
    }
}

#[cfg(windows)]
struct WinNotificationBackend {
    hwnd: isize,
    icon_added: bool,
}

#[cfg(windows)]
impl WinNotificationBackend {
    fn new() -> Self {
        Self {
            hwnd: 0,
            icon_added: false,
        }
    }

    fn ensure_hwnd(&mut self) -> Result<isize, String> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, HWND_MESSAGE};

        if self.hwnd != 0 {
            return Ok(self.hwnd);
        }
        let class_name: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // SAFETY: `class_name` は NUL 終端済み UTF-16 文字列で呼び出し中生存する。
        // `HWND_MESSAGE` を親とする不可視メッセージウィンドウを作成し、成功時の `HWND` 所有権は
        // `self.hwnd` へ保持して `cleanup()` / `Drop` で 1 回だけ `DestroyWindow` する。
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(format!(
                "通知用メッセージウィンドウの作成に失敗: {}",
                std::io::Error::last_os_error()
            ));
        }
        self.hwnd = hwnd as isize;
        Ok(self.hwnd)
    }

    fn delete_icon(&mut self) {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::Shell::{Shell_NotifyIconW, NIM_DELETE, NOTIFYICONDATAW};

        if !self.icon_added || self.hwnd == 0 {
            return;
        }
        // SAFETY: `NOTIFYICONDATAW` は Win32 の POD C 構造体であり全ビット 0 初期化が有効。
        // 直後に `cbSize` と対象フィールドを設定する。
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd as HWND;
        nid.uID = 1;
        // SAFETY: `nid` は `cbSize` 設定済みの有効な参照であり、`self.hwnd` は自構造体が
        // 所有する有効なメッセージウィンドウのため `NIM_DELETE` 呼び出しは安全。
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        self.icon_added = false;
    }
}

#[cfg(windows)]
impl NotificationBackend for WinNotificationBackend {
    fn show(&mut self, title: &str, body: &str) -> Result<(), String> {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::Shell::{
            Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_MODIFY,
            NOTIFYICONDATAW,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            LoadIconW, LoadImageW, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED,
        };

        let hwnd = self.ensure_hwnd()?;
        // SAFETY: `NOTIFYICONDATAW` は Win32 の POD C 構造体であり全ビット 0 初期化が有効。
        // 直後に `cbSize` および各フィールドを設定する。
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd as HWND;
        nid.uID = 1;
        nid.uFlags = NIF_ICON | NIF_TIP | NIF_INFO;
        // 実行ファイル埋め込みアイコン（IDI_ICON = 1）を優先使用し、未埋め込み時は既定アイコンへフォールバックする
        // SAFETY: `GetModuleHandleW(NULL)` は現実行モジュールの不変ハンドル（解放不要）を返す。
        // `LoadImageW` はリソース ID 1（`MAKEINTRESOURCEW(1)` 相当）を `LR_SHARED` で読み込むため
        // OS 共有ハンドルとなり `DestroyIcon` 不要。
        let app_icon = unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            if !hinst.is_null() {
                LoadImageW(
                    hinst,
                    std::ptr::without_provenance::<u16>(1),
                    IMAGE_ICON,
                    0,
                    0,
                    LR_DEFAULTSIZE | LR_SHARED,
                ) as HICON
            } else {
                std::ptr::null_mut()
            }
        };
        nid.hIcon = if !app_icon.is_null() {
            app_icon
        } else {
            // SAFETY: システム定義アイコン `IDI_APPLICATION` を共有ハンドルとして取得するため解放不要。
            unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) }
        };
        nid.dwInfoFlags = NIIF_INFO;
        copy_wide_truncated(&mut nid.szTip, "yt-browser");
        copy_wide_truncated(&mut nid.szInfoTitle, title);
        copy_wide_truncated(&mut nid.szInfo, body);

        if self.icon_added {
            // SAFETY: `nid` は `cbSize` と全 NUL 終端 UTF-16 フィールドを初期化済みの有効な参照、
            // `nid.hWnd` は自所有ウィンドウであり `NIM_MODIFY` の前提を満たす。
            let modified = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
            if modified != 0 {
                return Ok(());
            }
            // Explorer 再起動後などで既存アイコン参照が失効した場合は再登録へフォールバックする
            self.delete_icon();
        }

        // SAFETY: `nid` は `cbSize` と全 NUL 終端 UTF-16 フィールドを初期化済みの有効な参照、
        // `nid.hWnd` は自所有ウィンドウ。登録成功時は `icon_added = true` とし後続で必ず削除する。
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
        if added == 0 {
            return Err("Shell_NotifyIconW(NIM_ADD) に失敗".to_string());
        }
        self.icon_added = true;
        Ok(())
    }

    fn hide(&mut self) {
        self.delete_icon();
    }

    fn cleanup(&mut self) {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;

        self.delete_icon();
        if self.hwnd != 0 {
            let hwnd = self.hwnd as HWND;
            self.hwnd = 0;
            // SAFETY: `hwnd` は `CreateWindowExW` で本構造体が所有権を得たメッセージウィンドウであり、
            // 直前で `self.hwnd = 0` にしたため 1 回だけ `DestroyWindow` される。
            unsafe {
                DestroyWindow(hwnd);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for WinNotificationBackend {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum MockEvent {
        Show(String, String),
        Hide,
        Cleanup,
    }

    struct MockBackend {
        tx: mpsc::Sender<MockEvent>,
        gate: Option<Arc<(Mutex<bool>, Condvar)>>,
    }

    impl MockBackend {
        fn new(tx: mpsc::Sender<MockEvent>) -> Self {
            Self { tx, gate: None }
        }

        fn with_show_gate(tx: mpsc::Sender<MockEvent>, gate: Arc<(Mutex<bool>, Condvar)>) -> Self {
            Self {
                tx,
                gate: Some(gate),
            }
        }
    }

    impl NotificationBackend for MockBackend {
        fn show(&mut self, title: &str, body: &str) -> Result<(), String> {
            let _ = self
                .tx
                .send(MockEvent::Show(title.to_string(), body.to_string()));
            if let Some(gate) = &self.gate {
                let (lock, cvar) = &**gate;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cvar.wait(open).unwrap();
                }
            }
            Ok(())
        }

        fn hide(&mut self) {
            let _ = self.tx.send(MockEvent::Hide);
        }

        fn cleanup(&mut self) {
            let _ = self.tx.send(MockEvent::Cleanup);
        }
    }

    /// NTF-01: 通知表示中（自動撤去前）に shutdown すると即時 hide + cleanup して回収される。
    #[test]
    fn ntf_01_shutdown_during_active_notification_deletes_icon_immediately() {
        let (tx, rx) = mpsc::channel();
        // 自動撤去時間を十分長く設定し、終了シグナルで即時撤去されることを検証する
        let worker =
            NotificationWorker::spawn(MockBackend::new(tx), Duration::from_secs(60)).unwrap();

        worker
            .enqueue("配信開始".to_string(), "テスト動画".to_string())
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            MockEvent::Show("配信開始".to_string(), "テスト動画".to_string())
        );

        let started = Instant::now();
        assert!(worker.shutdown(Duration::from_secs(2)));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown は表示期限（60 秒）を待たず即時完了すること"
        );

        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            MockEvent::Hide
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            MockEvent::Cleanup
        );
    }

    /// NTF-02: 表示期限の経過後は自動で hide され、その後の shutdown で重複 hide しない。
    #[test]
    fn ntf_02_auto_hide_after_display_duration_and_clean_shutdown() {
        let (tx, rx) = mpsc::channel();
        let worker =
            NotificationWorker::spawn(MockBackend::new(tx), Duration::from_millis(20)).unwrap();

        worker
            .enqueue("通知".to_string(), "本文".to_string())
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            MockEvent::Show("通知".to_string(), "本文".to_string())
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            MockEvent::Hide
        );

        assert!(worker.shutdown(Duration::from_secs(2)));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            MockEvent::Cleanup
        );
    }

    /// NTF-03: 有界キュー上限を超える投入時は最古を破棄して最新件数を上限内に収める。
    #[test]
    fn ntf_03_bounded_queue_drops_oldest_entries_beyond_capacity() {
        let (tx, rx) = mpsc::channel();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let worker = NotificationWorker::spawn(
            MockBackend::with_show_gate(tx, Arc::clone(&gate)),
            Duration::from_secs(60),
        )
        .unwrap();

        // 1 件目でワーカーをゲート停止させる
        worker.enqueue("t0".to_string(), "b0".to_string()).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            MockEvent::Show("t0".to_string(), "b0".to_string())
        );

        // キュー上限 + 4 件を追加投入（最古の t1..=t4 が破棄されるはず）
        let extra = MAX_PENDING_NOTIFICATIONS + 4;
        for i in 1..=extra {
            worker.enqueue(format!("t{i}"), format!("b{i}")).unwrap();
        }

        // ゲート開放して残りを処理させる
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }

        let mut received = Vec::new();
        for _ in 0..MAX_PENDING_NOTIFICATIONS {
            match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
                MockEvent::Show(t, _) => received.push(t),
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(received.len(), MAX_PENDING_NOTIFICATIONS);
        assert_eq!(received.first().map(String::as_str), Some("t5"));
        assert_eq!(
            received.last().map(String::as_str),
            Some(format!("t{extra}").as_str())
        );

        assert!(worker.shutdown(Duration::from_secs(2)));
    }

    /// NTF-04: 非表示待機中の即時 shutdown で hide せず cleanup して回収される。
    #[test]
    fn ntf_04_idle_worker_shuts_down_without_spurious_hide() {
        let (tx, rx) = mpsc::channel();
        let worker =
            NotificationWorker::spawn(MockBackend::new(tx), Duration::from_secs(60)).unwrap();

        assert!(worker.shutdown(Duration::from_secs(2)));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            MockEvent::Cleanup
        );
    }

    /// NTF-05: `copy_wide_truncated` の UTF-16 サロゲートペア境界と NUL 終端を保持する。
    #[cfg(windows)]
    #[test]
    fn copy_wide_truncated_preserves_utf16_boundaries_and_null_terminator() {
        let mut buf = [0u16; 6];
        copy_wide_truncated(&mut buf, "あいうえお");
        assert_eq!(buf[5], 0);
        let decoded = String::from_utf16_lossy(&buf[..5]);
        assert_eq!(decoded, "あいうえお");

        let mut small = [0u16; 4];
        // サロゲートペア（😀 = 2 u16）が境界で分断されないことを確認
        copy_wide_truncated(&mut small, "a😀b");
        assert_eq!(small[3], 0);
        let decoded_small = String::from_utf16_lossy(&small[..3]);
        assert_eq!(decoded_small, "a😀");
    }
}
