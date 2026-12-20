//! Windows 単一インスタンス制御（`CreateMutexW` + Named Pipe + 現ユーザー SID 限定 ACL + 既存窓前面化）。

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;

#[cfg(windows)]
use std::ffi::OsStr;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

/// 単一インスタンス Mutex 名と Named Pipe 名の既定プレフィックス。
pub const DEFAULT_MUTEX_NAME: &str =
    "Local\\io.github.tkg-tamagohan.yt-browser.gpui.single-instance";
pub const DEFAULT_PIPE_NAME: &str =
    r"\\.\pipe\io.github.tkg-tamagohan.yt-browser.gpui.single-instance";

/// 既定 Named Pipe 名プレフィックスとユーザー SID からユーザー別パイプ名を構築する。
pub fn pipe_name_for_sid(base_pipe_name: &str, sid: &str) -> String {
    format!("{base_pipe_name}.{sid}")
}

/// 現ユーザーの SID で分離された既定の単一インスタンス Named Pipe 名を解決する。
#[cfg(windows)]
pub fn resolve_default_pipe_name() -> Result<String, String> {
    let sid = current_user_sid()?;
    Ok(pipe_name_for_sid(DEFAULT_PIPE_NAME, &sid))
}

#[cfg(not(windows))]
pub fn resolve_default_pipe_name() -> Result<String, String> {
    Ok(DEFAULT_PIPE_NAME.to_string())
}

/// 単一インスタンス Named Pipe の 1 接続あたり最大受信サイズ（64 KiB）。
pub const MAX_ARGV_BYTES: usize = 64 * 1024;
/// 単一インスタンス Named Pipe の 1 接続あたり読み取りタイムアウト。
pub const PIPE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// 単一インスタンス Named Pipe の同時接続処理タスク上限。
pub const MAX_CONCURRENT_PIPE_CLIENTS: usize = 8;

/// 単一インスタンス獲得結果。
pub enum SingleInstanceOutcome {
    /// 初回起動（Mutex 所有権あり）。ドロップまで所有権を維持する。
    Primary(SingleInstanceGuard),
    /// 既存インスタンスへ引数を転送済みのため、このプロセスは終了すべき。
    SecondaryForwarded,
}

/// 単一インスタンス Mutex ハンドルを保持する RAII ガード。
pub struct SingleInstanceGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    pipe_name: String,
}

// SAFETY: Win32 の名前付き Mutex カーネルハンドルはプロセス共通のハンドルテーブル上の値であり、
// `CreateMutexW(..., bInitialOwner = 0, ...)` でスレッド所有権を取らないため任意スレッドへ移動して
// `Drop` 時に 1 回だけ `CloseHandle` できる。
#[cfg(windows)]
unsafe impl Send for SingleInstanceGuard {}
// SAFETY: `&SingleInstanceGuard` 経由では `handle` へアクセスせず不変の `pipe_name` のみを参照する。
#[cfg(windows)]
unsafe impl Sync for SingleInstanceGuard {}

impl SingleInstanceGuard {
    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` は `CreateMutexW` で取得した本ガード所有の非 null カーネルハンドルであり、
            // `Drop` 時に 1 回だけ閉じる。
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

/// 送信メッセージ（1 行 JSON）を直列化する。
pub fn serialize_argv_payload(argv: &[String]) -> Result<String, String> {
    let mut json = serde_json::to_string(argv).map_err(|e| format!("argv JSON 化に失敗: {e}"))?;
    json.push('\n');
    Ok(json)
}

/// 受信メッセージ（1 行 JSON）を argv 配列へ復元する。
pub fn deserialize_argv_payload(line: &str) -> Result<Vec<String>, String> {
    serde_json::from_str(line.trim()).map_err(|e| format!("argv JSON の解釈に失敗: {e}"))
}

/// 長さ上限（`max_bytes`）とタイムアウト付きで 1 行の argv ペイロードを読み取る。
///
/// 上限到達時に改行が含まれない場合は不正フレームとしてエラーを返す。
pub async fn read_bounded_argv_line<R>(
    reader: R,
    max_bytes: usize,
    timeout: std::time::Duration,
) -> Result<Option<String>, String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let mut limited = BufReader::new(reader.take((max_bytes + 1) as u64));
    let mut line = String::new();
    let n = tokio::time::timeout(timeout, limited.read_line(&mut line))
        .await
        .map_err(|_| "単一インスタンス Pipe 読み取りがタイムアウトしました".to_string())?
        .map_err(|e| format!("単一インスタンス Pipe からの読み取りに失敗: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() > max_bytes || (!line.ends_with('\n') && line.len() >= max_bytes) {
        return Err(format!(
            "単一インスタンス転送ペイロードが上限（{max_bytes} B）を超過しました"
        ));
    }
    Ok(Some(line))
}

/// 単一インスタンス獲得を試みる。既存インスタンスがいる場合は `argv` を Named Pipe へ転送する。
#[cfg(windows)]
pub fn acquire_or_forward(
    mutex_name: &str,
    pipe_name: &str,
    argv: &[String],
) -> Result<SingleInstanceOutcome, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let wide = to_wide_null(mutex_name);
    // SAFETY: `wide` は NUL 終端済み UTF-16 文字列で呼び出し中生存する。
    // 取得したカーネルハンドルは直後の重複分岐で `CloseHandle` するか `SingleInstanceGuard` へ所有権移転する。
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    if handle.is_null() {
        return Err(format!(
            "CreateMutexW に失敗: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: 直前の `CreateMutexW` 呼び出しのスレッドローカル最終エラー照会のみで副作用はない。
    let already_exists = unsafe { GetLastError() == ERROR_ALREADY_EXISTS };
    if already_exists {
        // SAFETY: `handle` は直前の `CreateMutexW` が返した非 null ハンドルでありここで 1 回だけ閉じる。
        // `AllowSetForegroundWindow(ASFW_ANY)` はフォアグラウンド許可フラグ設定のみでメモリ安全上の副作用はない。
        unsafe {
            CloseHandle(handle);
            // 既存プロセスが自身のウィンドウを前面化できるようフォアグラウンド権を委譲する
            windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                windows_sys::Win32::UI::WindowsAndMessaging::ASFW_ANY,
            );
        }
        if let Err(e) = send_argv_to_pipe(pipe_name, argv) {
            tracing::warn!(error = %e, pipe = %pipe_name, "既存インスタンスへの引数転送に失敗");
        }
        return Ok(SingleInstanceOutcome::SecondaryForwarded);
    }

    Ok(SingleInstanceOutcome::Primary(SingleInstanceGuard {
        handle,
        pipe_name: pipe_name.to_string(),
    }))
}

#[cfg(not(windows))]
pub fn acquire_or_forward(
    _mutex_name: &str,
    pipe_name: &str,
    _argv: &[String],
) -> Result<SingleInstanceOutcome, String> {
    Ok(SingleInstanceOutcome::Primary(SingleInstanceGuard {
        pipe_name: pipe_name.to_string(),
    }))
}

#[cfg(windows)]
fn send_argv_to_pipe(pipe_name: &str, argv: &[String]) -> Result<(), String> {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::time::Duration;

    let payload = serialize_argv_payload(argv)?;
    let mut last_err = String::new();
    for attempt in 0..10 {
        match OpenOptions::new().write(true).open(pipe_name) {
            Ok(mut pipe) => {
                pipe.write_all(payload.as_bytes())
                    .map_err(|e| format!("Named Pipe 書き込みに失敗: {e}"))?;
                let _ = pipe.flush();
                return Ok(());
            }
            Err(e) => {
                last_err = e.to_string();
                if attempt < 9 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
    Err(format!("Named Pipe 接続に失敗: {last_err}"))
}

/// 現ユーザー SID 限定 ACL（`reject_remote_clients(true)` 併用）で Named Pipe リスナを起動する。
///
/// 接続を受信するたびに既存窓を前面化し、受信した `argv` を `on_argv` へ渡す。
#[cfg(windows)]
pub async fn run_pipe_server(
    pipe_name: String,
    mut shutdown: ytb_core::util::ShutdownToken,
    on_argv: Arc<dyn Fn(Vec<String>) + Send + Sync>,
) {
    let sddl = match current_user_sddl() {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "現ユーザー SID の取得に失敗したため単一インスタンス Pipe を起動できません");
            return;
        }
    };

    let mut server = match create_restricted_pipe_server(&pipe_name, &sddl, true) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, pipe = %pipe_name, "単一インスタンス Named Pipe の作成に失敗");
            return;
        }
    };

    let conn_limit = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_PIPE_CLIENTS));

    loop {
        let accepted = tokio::select! {
            _ = shutdown.cancelled() => break,
            res = server.connect() => res,
        };
        if let Err(e) = accepted {
            tracing::warn!(error = %e, "単一インスタンス Named Pipe の接続待機に失敗");
            break;
        }
        let connected = server;
        let next_server = create_restricted_pipe_server(&pipe_name, &sddl, false);
        match conn_limit.clone().try_acquire_owned() {
            Ok(permit) => {
                let handler = Arc::clone(&on_argv);
                tokio::spawn(async move {
                    let _permit = permit;
                    match read_bounded_argv_line(connected, MAX_ARGV_BYTES, PIPE_READ_TIMEOUT).await
                    {
                        Ok(Some(line)) => {
                            bring_current_process_window_to_front();
                            match deserialize_argv_payload(&line) {
                                Ok(argv) => handler(argv),
                                Err(e) => {
                                    tracing::warn!(error = %e, "単一インスタンス転送データの解釈に失敗")
                                }
                            }
                        }
                        Ok(None) => {
                            bring_current_process_window_to_front();
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "単一インスタンス Pipe 受信を拒否");
                        }
                    }
                });
            }
            Err(_) => {
                tracing::warn!(
                    limit = MAX_CONCURRENT_PIPE_CLIENTS,
                    "単一インスタンス Pipe の同時接続上限に達したため接続を破棄"
                );
                drop(connected);
            }
        }
        match next_server {
            Ok(s) => server = s,
            Err(e) => {
                tracing::warn!(error = %e, "単一インスタンス次 Pipe インスタンスの作成に失敗");
                break;
            }
        }
    }
}

#[cfg(not(windows))]
pub async fn run_pipe_server(
    _pipe_name: String,
    shutdown: ytb_core::util::ShutdownToken,
    _on_argv: Arc<dyn Fn(Vec<String>) + Send + Sync>,
) {
    shutdown.cancelled().await;
}

/// `TokenUser` 受信用 `Vec<usize>` バッファのワード数とバイト長を検証付きで計算する。
#[cfg(windows)]
fn token_user_buffer_layout(needed: u32) -> Result<(usize, u32), String> {
    use windows_sys::Win32::Security::TOKEN_USER;

    const _: () = assert!(std::mem::align_of::<usize>() >= std::mem::align_of::<TOKEN_USER>());

    let min_bytes = std::mem::size_of::<TOKEN_USER>();
    let needed_usize = needed as usize;
    if needed_usize < min_bytes {
        return Err(format!(
            "TokenUser バッファサイズ不足: needed={needed}, min={min_bytes}"
        ));
    }
    let word_size = std::mem::size_of::<usize>();
    let word_len = needed_usize.div_ceil(word_size);
    let buf_byte_len = word_len
        .checked_mul(word_size)
        .and_then(|bytes| u32::try_from(bytes).ok())
        .ok_or_else(|| format!("TokenUser バッファサイズが u32 上限を超過: needed={needed}"))?;
    Ok((word_len, buf_byte_len))
}

/// 現プロセストークンのユーザー SID 文字列を取得する。
#[cfg(windows)]
fn current_user_sid() -> Result<String, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` は解放不要の擬似ハンドル、`&mut token` は有効な出力先。
    // 成功時に得た `token` ハンドルは関数内の全経路で必ず 1 回 `CloseHandle` する。
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return Err(format!(
            "OpenProcessToken 失敗: {}",
            std::io::Error::last_os_error()
        ));
    }

    let mut needed: u32 = 0;
    // SAFETY: `token` は `TOKEN_QUERY` 権限付きの有効ハンドル。バッファ NULL・長さ 0 で必要サイズのみ問い合わせる。
    unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
    }
    let (word_len, buf_byte_len) = match token_user_buffer_layout(needed) {
        Ok(layout) => layout,
        Err(err) => {
            // SAFETY: `token` は `OpenProcessToken` で取得した有効ハンドルであり早期エラー経路で 1 回だけ閉じる。
            unsafe { CloseHandle(token) };
            return Err(err);
        }
    };

    let mut buf = vec![0usize; word_len];
    let mut returned_len: u32 = 0;
    // SAFETY: `token` は有効ハンドル、`buf` は `usize` アラインかつ `buf_byte_len` バイト確保済みの
    // 書き込み可能バッファ、`&mut returned_len` は有効な出力先。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr() as *mut _,
            buf_byte_len,
            &mut returned_len,
        )
    };
    // SAFETY: `token` は `OpenProcessToken` で取得した有効ハンドルでありここで 1 回だけ閉じて解放する。
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return Err(format!(
            "GetTokenInformation 失敗: {}",
            std::io::Error::last_os_error()
        ));
    }
    if (returned_len as usize) < std::mem::size_of::<TOKEN_USER>() {
        return Err(format!(
            "GetTokenInformation の返却サイズ不足: returned={returned_len}"
        ));
    }

    // SAFETY: `buf` は `usize` アライン（`TOKEN_USER` のアライン要件以上）かつ
    // `returned_len >= size_of::<TOKEN_USER>()` を確認済みであり、直前の `GetTokenInformation` が
    // 初期化した有効な `TOKEN_USER` への共有参照となる。寿命は `buf` に束縛される。
    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut sid_wstr: *mut u16 = std::ptr::null_mut();
    // SAFETY: `token_user.User.Sid` は `buf` 内に格納された有効な SID、`&mut sid_wstr` は出力先。
    // 成功時に OS がローカルヒープ確保した文字列は直後のブロックで `LocalFree` する。
    let ok = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_wstr) };
    if ok == 0 || sid_wstr.is_null() {
        return Err(format!(
            "ConvertSidToStringSidW 失敗: {}",
            std::io::Error::last_os_error()
        ));
    }

    // SAFETY: `sid_wstr` は `ConvertSidToStringSidW` 成功かつ非 null 確認済みの NUL 終端 UTF-16 文字列。
    // NUL まで読み取って `String` へ複製した後に `LocalFree` で 1 回だけ解放する。
    let sid = unsafe {
        let mut len = 0usize;
        while *sid_wstr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(sid_wstr, len);
        let s = String::from_utf16_lossy(slice);
        LocalFree(sid_wstr as _);
        s
    };

    Ok(sid)
}

/// 現プロセストークンのユーザー SID のみにフルアクセスを許可する SDDL 文字列を構築する。
#[cfg(windows)]
fn current_user_sddl() -> Result<String, String> {
    let sid = current_user_sid()?;
    // D:(A;;GA;;;{SID}) : 現ユーザー SID のみに Generic All を許可し他ユーザーを拒否する
    Ok(format!("D:(A;;GA;;;{sid})"))
}

#[cfg(windows)]
fn create_restricted_pipe_server(
    pipe_name: &str,
    sddl: &str,
    first_instance: bool,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

    let wide_sddl = to_wide_null(sddl);
    let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `wide_sddl` は NUL 終端済み UTF-16 文字列、`&mut sd` は有効な出力先。
    // 成功時に OS がローカルヒープ確保したセキュリティ記述子 `sd` は関数末尾で必ず `LocalFree` する。
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide_sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        return Err(std::io::Error::last_os_error());
    }

    let mut sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };

    let mut opts = ServerOptions::new();
    opts.reject_remote_clients(true);
    if first_instance {
        opts.first_pipe_instance(true);
    }

    // SAFETY: `sa` は `nLength` 設定済みかつ有効な `sd` を参照する `SECURITY_ATTRIBUTES` であり、
    // `create_with_security_attributes_raw` 呼び出し完了までスタック上で生存する。
    let result =
        unsafe { opts.create_with_security_attributes_raw(pipe_name, &mut sa as *mut _ as *mut _) };
    // SAFETY: `sd` は直前の `ConvertStringSecurityDescriptorToSecurityDescriptorW` が確保した
    // 非 null バッファであり、Named Pipe 作成完了後に 1 回だけ `LocalFree` で解放する。
    unsafe {
        LocalFree(sd);
    }
    result
}

/// メインウィンドウ（`ShellView`）の `HWND`（`0` は未登録）。
/// サブウィンドウ（`/chat` ポップアップ等、特に `HWND_TOPMOST`）が開いている間も
/// `wake_host()` / 二重起動通知でメイン窓を確実に前面化するために保持する。
static MAIN_WINDOW_HWND: AtomicIsize = AtomicIsize::new(0);

/// メインウィンドウ（`ShellView`）の `HWND` を登録する。
pub fn register_main_window_hwnd(hwnd: isize) {
    MAIN_WINDOW_HWND.store(hwnd, Ordering::SeqCst);
}

/// 登録済みメインウィンドウ `HWND` を解除する（終了時クリーンアップ用）。
pub fn clear_main_window_hwnd() {
    MAIN_WINDOW_HWND.store(0, Ordering::SeqCst);
}

/// 前面化対象の `HWND` を決定する純粋ヘルパ。
/// 登録済みメイン窓が有効なら Z オーダー先頭のサブウィンドウより優先し、
/// 未登録または無効な場合のみ列挙フォールバックを使用する。
fn select_front_window_hwnd<FValid, FFallback>(
    registered_main: isize,
    is_valid: FValid,
    fallback: FFallback,
) -> Option<isize>
where
    FValid: FnOnce(isize) -> bool,
    FFallback: FnOnce() -> Option<isize>,
{
    if registered_main != 0 && is_valid(registered_main) {
        return Some(registered_main);
    }
    fallback()
}

#[cfg(windows)]
fn enumerate_first_visible_process_window() -> Option<isize> {
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };

    struct Target {
        pid: u32,
        hwnd: HWND,
    }

    /// `EnumWindows` コールバック。自プロセスに属する最初の可視トップレベルウィンドウを特定する。
    ///
    /// # Safety
    ///
    /// `EnumWindows` から同一スレッド上で同期呼び出しされ、`lparam` は呼び出し元の
    /// `&mut target`（非 null・適切アライン・列挙完了まで生存）を指すこと。
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` は呼び出し元の `&mut target`（非 null・適切アライン・列挙完了まで生存）であり、
        // `EnumWindows` の同期逐次呼び出しのため可変参照の競合は起きない。
        let target = unsafe { &mut *(lparam as *mut Target) };
        let mut pid: u32 = 0;
        // SAFETY: `hwnd` は `EnumWindows` が列挙したハンドル、`&mut pid` は有効な出力先。
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        // SAFETY: `hwnd` は `EnumWindows` が列挙したハンドルであり、可視判定のみで副作用はない。
        if pid == target.pid && unsafe { IsWindowVisible(hwnd) } != 0 {
            target.hwnd = hwnd;
            return 0;
        }
        1
    }

    let mut target = Target {
        pid: std::process::id(),
        hwnd: std::ptr::null_mut(),
    };
    // SAFETY: `enum_proc` は `WNDENUMPROC` 規約を満たし、`&mut target` は
    // `EnumWindows` が同期的に返るまでスタック上で有効かつ他から参照されない。
    unsafe {
        EnumWindows(Some(enum_proc), &mut target as *mut Target as LPARAM);
    }
    if target.hwnd.is_null() {
        None
    } else {
        Some(target.hwnd as isize)
    }
}

/// 現プロセスに属する最初の可視トップレベルウィンドウ `HWND` を返す（メイン窓起動直後の登録用）。
#[cfg(windows)]
pub fn find_current_process_first_window() -> Option<isize> {
    enumerate_first_visible_process_window()
}

#[cfg(not(windows))]
pub fn find_current_process_first_window() -> Option<isize> {
    None
}

/// 登録済みメイン窓 `HWND` が生存しており、かつ自プロセス所有であることを検証する。
fn is_window_owned_by_pid<FIsWindow, FGetPid>(
    hwnd: isize,
    current_pid: u32,
    is_window: FIsWindow,
    get_window_pid: FGetPid,
) -> bool
where
    FIsWindow: FnOnce(isize) -> bool,
    FGetPid: FnOnce(isize) -> u32,
{
    is_window(hwnd) && get_window_pid(hwnd) == current_pid
}

/// 現プロセスに属するメインウィンドウ（未登録時は可視トップレベルウィンドウ）を復元・前面化する。
#[cfg(windows)]
pub fn bring_current_process_window_to_front() {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowThreadProcessId, IsIconic, IsWindow, SetForegroundWindow, ShowWindow, SW_RESTORE,
        SW_SHOW,
    };

    let registered = MAIN_WINDOW_HWND.load(Ordering::SeqCst);
    let current_pid = std::process::id();
    let target = select_front_window_hwnd(
        registered,
        |h| {
            is_window_owned_by_pid(
                h,
                current_pid,
                // SAFETY: `hw` は非 0 確認済みの登録ハンドル候補。`IsWindow` は無効ハンドルに対しても安全に 0 を返す。
                |hw| unsafe { IsWindow(hw as HWND) != 0 },
                // SAFETY: `hw` は直前の `IsWindow` で存在確認済みの `HWND`、`&mut pid` は有効な出力先。
                |hw| unsafe {
                    let mut pid: u32 = 0;
                    GetWindowThreadProcessId(hw as HWND, &mut pid);
                    pid
                },
            )
        },
        enumerate_first_visible_process_window,
    );
    if let Some(hwnd_val) = target {
        let hwnd = hwnd_val as HWND;
        // SAFETY: `hwnd` は直前で存在・自プロセス所有を確認済み（または列挙取得済み）のウィンドウハンドル。
        // 復元・前面化 API はハンドル所有権を変更しない。
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_SHOW);
            }
            SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(not(windows))]
pub fn bring_current_process_window_to_front() {}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_payload_round_trip() {
        let args = vec![
            "yt-browser.exe".to_string(),
            "yt-browser://open?url=https%3A%2F%2Fyoutu.be%2FjNQXAC9IVRw".to_string(),
        ];
        let wire = serialize_argv_payload(&args).unwrap();
        assert!(wire.ends_with('\n'));
        let decoded = deserialize_argv_payload(&wire).unwrap();
        assert_eq!(decoded, args);
    }

    #[tokio::test]
    async fn read_bounded_argv_line_rejects_oversized_and_stalled_clients() {
        // 1. 改行なし上限超過フレームを拒否する
        let oversized = vec![b'a'; 128];
        let err =
            read_bounded_argv_line(oversized.as_slice(), 64, std::time::Duration::from_secs(1))
                .await
                .unwrap_err();
        assert!(err.contains("上限"), "unexpected error: {err}");

        // 2. 無送信のまま滞留する接続をタイムアウトで切断する
        let (client, _server_keepalive) = tokio::io::duplex(64);
        let timeout_err = read_bounded_argv_line(client, 64, std::time::Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(
            timeout_err.contains("タイムアウト"),
            "unexpected error: {timeout_err}"
        );
    }

    /// SI-01: `TOKEN_USER` バッファの整列・最小サイズ検証・切り上げ・オーバーフロー拒否を確認する。
    #[cfg(windows)]
    #[test]
    fn token_user_buffer_layout_aligns_and_rejects_short_or_overflow() {
        use windows_sys::Win32::Security::TOKEN_USER;

        let min_bytes = std::mem::size_of::<TOKEN_USER>() as u32;
        assert!(token_user_buffer_layout(0).is_err());
        assert!(token_user_buffer_layout(min_bytes - 1).is_err());

        for needed in [min_bytes, min_bytes + 1, min_bytes + 3, min_bytes + 44] {
            let (word_len, buf_byte_len) = token_user_buffer_layout(needed).unwrap();
            assert_eq!(
                buf_byte_len as usize,
                word_len * std::mem::size_of::<usize>()
            );
            assert!(buf_byte_len >= needed);
            let buf = vec![0usize; word_len];
            assert_eq!(
                (buf.as_ptr() as usize) % std::mem::align_of::<TOKEN_USER>(),
                0
            );
        }

        // u32::MAX は word_size 切り上げで u32 上限を超過するため拒否される
        assert!(token_user_buffer_layout(u32::MAX).is_err());
    }

    /// GU-03: ユーザー SID ごとに異なる単一インスタンス Named Pipe 名が生成されることを確認する。
    #[test]
    fn pipe_name_for_sid_isolates_users() {
        let sid_a = "S-1-5-21-1000-2000-3000-1001";
        let sid_b = "S-1-5-21-1000-2000-3000-1002";
        let pipe_a = pipe_name_for_sid(DEFAULT_PIPE_NAME, sid_a);
        let pipe_b = pipe_name_for_sid(DEFAULT_PIPE_NAME, sid_b);
        let expected_prefix = format!("{DEFAULT_PIPE_NAME}.");

        assert_ne!(pipe_a, pipe_b);
        assert!(pipe_a.starts_with(&expected_prefix));
        assert!(pipe_b.starts_with(&expected_prefix));
        assert!(pipe_a.ends_with(sid_a));
        assert!(pipe_b.ends_with(sid_b));
        assert_eq!(pipe_a, pipe_name_for_sid(DEFAULT_PIPE_NAME, sid_a));
    }

    /// GU-03: Windows 実トークンのユーザー SID が既定パイプ名に付与されることを確認する。
    #[cfg(windows)]
    #[test]
    fn resolve_default_pipe_name_includes_current_user_sid() {
        let sid = current_user_sid().unwrap();
        let pipe_name = resolve_default_pipe_name().unwrap();

        assert!(sid.starts_with("S-1-"), "unexpected SID: {sid}");
        assert_eq!(pipe_name, pipe_name_for_sid(DEFAULT_PIPE_NAME, &sid));
        assert!(pipe_name.starts_with(&format!("{DEFAULT_PIPE_NAME}.")));
        assert!(pipe_name.ends_with(&sid));
    }

    /// SI-02: 実トークンから現ユーザー SID 限定の SDDL を生成できることを確認する。
    #[cfg(windows)]
    #[test]
    fn current_user_sddl_builds_valid_sid_acl() {
        let sddl = current_user_sddl().unwrap();
        assert!(
            sddl.starts_with("D:(A;;GA;;;S-1-"),
            "unexpected SDDL: {sddl}"
        );
        assert!(sddl.ends_with(')'));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn restricted_pipe_forwards_argv_end_to_end() {
        let pipe_name = format!(
            r"\\.\pipe\ytb-gpui-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let shutdown = ytb_core::util::ShutdownToken::new();
        let (tx, rx) = tokio::sync::oneshot::channel::<Vec<String>>();
        let tx = Arc::new(std::sync::Mutex::new(Some(tx)));

        let server_pipe = pipe_name.clone();
        let server_shutdown = shutdown.clone();
        let server_handle = tokio::spawn(run_pipe_server(
            server_pipe,
            server_shutdown,
            Arc::new(move |argv| {
                if let Ok(mut guard) = tx.lock() {
                    if let Some(sender) = guard.take() {
                        let _ = sender.send(argv);
                    }
                }
            }),
        ));

        let args = vec![
            "yt-browser.exe".to_string(),
            "yt-browser://open?url=https%3A%2F%2Fyoutu.be%2Ftest1234567".to_string(),
        ];
        let client_pipe = pipe_name.clone();
        let client_args = args.clone();
        tokio::task::spawn_blocking(move || send_argv_to_pipe(&client_pipe, &client_args))
            .await
            .unwrap()
            .unwrap();

        let received = tokio::time::timeout(std::time::Duration::from_secs(3), rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, args);

        shutdown.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server_handle).await;
    }

    /// SI-01: 登録済みメイン窓 `HWND` が有効なら最前面サブウィンドウより優先し、無効/未登録時のみフォールバックする。
    #[test]
    fn si_01_select_front_window_hwnd_prefers_valid_registered_main() {
        let mut fallback_called = false;
        let selected = select_front_window_hwnd(
            0x1000,
            |h| h == 0x1000,
            || {
                fallback_called = true;
                Some(0x2000)
            },
        );
        assert_eq!(selected, Some(0x1000));
        assert!(!fallback_called);

        // 登録済みが無効（閉鎖済み）ならフォールバックを使う
        let selected_stale = select_front_window_hwnd(0x1000, |_| false, || Some(0x2000));
        assert_eq!(selected_stale, Some(0x2000));

        // 未登録（0）ならフォールバックを使う
        let selected_unset = select_front_window_hwnd(0, |_| true, || Some(0x3000));
        assert_eq!(selected_unset, Some(0x3000));
    }

    /// SI-03: 登録済み `HWND` が生存していても他プロセス PID に再利用されていれば拒否し、自プロセス列挙へフォールバックする。
    #[test]
    fn si_03_is_window_owned_by_pid_rejects_reused_foreign_hwnd() {
        let current_pid = 4242;
        assert!(is_window_owned_by_pid(
            0x1000,
            current_pid,
            |_| true,
            |_| current_pid
        ));
        assert!(!is_window_owned_by_pid(
            0x1000,
            current_pid,
            |_| true,
            |_| 9999
        ));
        let mut pid_checked = false;
        assert!(!is_window_owned_by_pid(
            0x1000,
            current_pid,
            |_| false,
            |_| {
                pid_checked = true;
                current_pid
            }
        ));
        assert!(!pid_checked);

        let selected = select_front_window_hwnd(
            0x1000,
            |h| is_window_owned_by_pid(h, current_pid, |_| true, |_| 9999),
            || Some(0x2000),
        );
        assert_eq!(selected, Some(0x2000));
    }
}
