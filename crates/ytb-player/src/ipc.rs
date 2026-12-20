use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Semaphore;

use crate::error::YtbError;
use crate::protocol::{CommandRequest, CommandResponse};
use crate::session::{PlayerSession, SessionEvent};

pub const MAX_IPC_LINE_BYTES: usize = 256 * 1024;
/// IPC サーバーの同時接続クライアント上限（CWE-400 対策）。
pub const MAX_IPC_CONCURRENT_CLIENTS: usize = 16;
/// サーバー全体での `screenshot-to-file` 同時実行上限（過大なタスク積上防止）。
pub const MAX_CONCURRENT_SCREENSHOTS: usize = 2;

/// OS ごとの mpv 互換 IPC エンドポイントを返す。
/// Unix はソケットファイル、Windows は名前付きパイプ名を使う。
#[cfg(unix)]
pub fn ipc_endpoint(socket_dir: &Path, instance_id: u32) -> PathBuf {
    socket_dir.join(format!("ytb-player-{instance_id}.sock"))
}

/// Windows の名前付きパイプはファイルシステムへ実体を作らない。
/// アプリ多重起動での衝突を避けるため PID を入れる。
#[cfg(windows)]
pub fn ipc_endpoint(_socket_dir: &Path, instance_id: u32) -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\ytb-player-{instance_id}-{}",
        std::process::id()
    ))
}

/// mpv 互換 JSON Lines IPC サーバーを実行する。
pub async fn run_ipc_server(endpoint: &Path, session: Arc<PlayerSession>) -> Result<(), YtbError> {
    #[cfg(unix)]
    {
        run_unix_server(endpoint, session).await
    }
    #[cfg(windows)]
    {
        run_windows_pipe_server(endpoint, session).await
    }
}

#[cfg(unix)]
async fn run_unix_server(endpoint: &Path, session: Arc<PlayerSession>) -> Result<(), YtbError> {
    let listener = tokio::net::UnixListener::bind(endpoint)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(endpoint, std::fs::Permissions::from_mode(0o600))?;
    }
    let permits = Arc::new(Semaphore::new(MAX_IPC_CONCURRENT_CLIENTS));
    let screenshot_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_SCREENSHOTS));
    let mut shutdown = session.shutdown_receiver();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                            tracing::warn!(
                                limit = MAX_IPC_CONCURRENT_CLIENTS,
                                "IPC 同時接続上限に達したため接続を拒否しました"
                            );
                            drop(stream);
                            continue;
                        };
                        let client_id = session.register_client();
                        let session_clone = Arc::clone(&session);
                        let screenshot_permits_clone = Arc::clone(&screenshot_permits);
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_client(
                                stream,
                                session_clone,
                                client_id,
                                screenshot_permits_clone,
                            )
                            .await;
                        });
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
        if *shutdown.borrow() {
            break;
        }
    }
    let _ = std::fs::remove_file(endpoint);
    Ok(())
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `TokenUser` 受信用 `Vec<usize>` バッファのワード数とバイト長を検証付きで計算する。
#[cfg(windows)]
fn token_user_buffer_layout(needed: u32) -> Result<(usize, u32), std::io::Error> {
    use windows_sys::Win32::Security::TOKEN_USER;

    const _: () = assert!(std::mem::align_of::<usize>() >= std::mem::align_of::<TOKEN_USER>());

    let min_bytes = std::mem::size_of::<TOKEN_USER>();
    let needed_usize = needed as usize;
    if needed_usize < min_bytes {
        return Err(std::io::Error::other(format!(
            "TokenUser バッファサイズ不足: needed={needed}, min={min_bytes}"
        )));
    }
    let word_size = std::mem::size_of::<usize>();
    let word_len = needed_usize.div_ceil(word_size);
    let buf_byte_len = word_len
        .checked_mul(word_size)
        .and_then(|bytes| u32::try_from(bytes).ok())
        .ok_or_else(|| {
            std::io::Error::other(format!(
                "TokenUser バッファサイズが u32 上限を超過: needed={needed}"
            ))
        })?;
    Ok((word_len, buf_byte_len))
}

/// 現プロセストークンのユーザー SID のみにフルアクセスを許可する SDDL 文字列を構築する（CWE-276 対策）。
#[cfg(windows)]
fn current_user_sddl() -> Result<String, std::io::Error> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` は解放不要の擬似ハンドル、`&mut token` は有効な出力先。
    // 成功時に得た `token` ハンドルは関数内の全経路で必ず 1 回 `CloseHandle` する。
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }

    let mut needed: u32 = 0;
    // SAFETY: `token` は `TOKEN_QUERY` 権限付きの有効ハンドル。バッファ NULL・長さ 0 で必要サイズのみ取得する。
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
        return Err(std::io::Error::last_os_error());
    }
    if (returned_len as usize) < std::mem::size_of::<TOKEN_USER>() {
        return Err(std::io::Error::other(format!(
            "GetTokenInformation の返却サイズ不足: returned={returned_len}"
        )));
    }

    // SAFETY: `buf` は `usize` アライン（`TOKEN_USER` のアライン要件以上）かつ
    // `returned_len >= size_of::<TOKEN_USER>()` を確認済みであり、初期化済み `TOKEN_USER` への共有参照となる。
    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut sid_wstr: *mut u16 = std::ptr::null_mut();
    // SAFETY: `token_user.User.Sid` は `buf` 内の有効な SID、`&mut sid_wstr` は出力先。
    // 成功時に OS がローカルヒープ確保した文字列は直後のブロックで `LocalFree` する。
    let ok = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_wstr) };
    if ok == 0 || sid_wstr.is_null() {
        return Err(std::io::Error::last_os_error());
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

    // D:(A;;GA;;;{SID}) : 現ユーザー SID のみに Generic All を許可し他ユーザーを拒否する
    Ok(format!("D:(A;;GA;;;{sid})"))
}

/// 現ユーザー SID 限定 DACL とリモートクライアント拒否を適用した名前付きパイプを作成する。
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

#[cfg(windows)]
async fn run_windows_pipe_server(
    endpoint: &Path,
    session: Arc<PlayerSession>,
) -> Result<(), YtbError> {
    const ERROR_NO_DATA: i32 = 232;

    let pipe_name = endpoint.to_string_lossy().to_string();
    let sddl = current_user_sddl()?;
    let mut server = create_restricted_pipe_server(&pipe_name, &sddl, true)?;
    let permits = Arc::new(Semaphore::new(MAX_IPC_CONCURRENT_CLIENTS));
    let screenshot_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_SCREENSHOTS));
    let mut shutdown = session.shutdown_receiver();
    loop {
        tokio::select! {
            connected = server.connect() => {
                match connected {
                    Ok(()) => {
                        let connected_server = server;
                        server = create_restricted_pipe_server(&pipe_name, &sddl, false)?;
                        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                            tracing::warn!(
                                limit = MAX_IPC_CONCURRENT_CLIENTS,
                                "IPC 同時接続上限に達したため接続を拒否しました"
                            );
                            drop(connected_server);
                            continue;
                        };
                        let client_id = session.register_client();
                        let session_clone = Arc::clone(&session);
                        let screenshot_permits_clone = Arc::clone(&screenshot_permits);
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_client(
                                connected_server,
                                session_clone,
                                client_id,
                                screenshot_permits_clone,
                            )
                            .await;
                        });
                    }
                    // wait_for_socket のプローブが CreateFileW -> 即 CloseHandle を ConnectNamedPipe より先に
                    // 完了すると Win32 は ERROR_NO_DATA (232) を返す。パイプ名が瞬間的に消えないよう
                    // 次インスタンスを先に作って旧ハンドルを破棄し、待機を継続する。
                    Err(err) if err.raw_os_error() == Some(ERROR_NO_DATA) => {
                        let stale_server = server;
                        server = create_restricted_pipe_server(&pipe_name, &sddl, false)?;
                        drop(stale_server);
                        continue;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
        if *shutdown.borrow() {
            break;
        }
    }
    Ok(())
}

const MAX_IPC_BATCH_MESSAGES: usize = 32;
const MAX_IPC_BATCH_BYTES: usize = 64 * 1024;
const IPC_BUFFER_SHRINK_CAPACITY: usize = 4096;

enum IpcOutbound {
    Message(Value),
    Shutdown,
}

async fn handle_client<S>(
    stream: S,
    session: Arc<PlayerSession>,
    client_id: u64,
    screenshot_permits: Arc<Semaphore>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let (outbound_tx, outbound_rx) = tokio::sync::mpsc::channel::<IpcOutbound>(256);
    let writer_session = Arc::clone(&session);
    tokio::spawn(run_ipc_writer(writer, outbound_rx, writer_session));
    let (command_tx, mut command_rx) =
        tokio::sync::mpsc::channel::<Result<CommandRequest, ()>>(256);
    {
        let worker_session = Arc::clone(&session);
        let worker_outbound = outbound_tx.clone();
        tokio::spawn(async move {
            while let Some(request) = command_rx.recv().await {
                let is_screenshot = request
                    .as_ref()
                    .ok()
                    .and_then(|request| request.command.first())
                    .and_then(Value::as_str)
                    == Some("screenshot-to-file");
                if is_screenshot {
                    let Ok(permit) = Arc::clone(&screenshot_permits).try_acquire_owned() else {
                        let request_id = request.as_ref().ok().and_then(|req| req.request_id);
                        if let Ok(value) =
                            serde_json::to_value(CommandResponse::operation_error(request_id))
                        {
                            let _ = worker_outbound.send(IpcOutbound::Message(value)).await;
                        }
                        continue;
                    };
                    let session = Arc::clone(&worker_session);
                    let outbound = worker_outbound.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let blocking_session = Arc::clone(&session);
                        let outcome = tokio::task::spawn_blocking(move || {
                            compute_client_command(blocking_session, client_id, request)
                        })
                        .await;
                        if let Ok(outcome) = outcome {
                            dispatch_command_outcome(session, client_id, outcome, outbound).await;
                        }
                    });
                } else {
                    let session = Arc::clone(&worker_session);
                    let outcome = tokio::task::spawn_blocking(move || {
                        compute_client_command(session, client_id, request)
                    })
                    .await;
                    if let Ok(outcome) = outcome {
                        dispatch_command_outcome(
                            Arc::clone(&worker_session),
                            client_id,
                            outcome,
                            worker_outbound.clone(),
                        )
                        .await;
                    }
                }
            }
        });
    }
    let mut lines = BufReader::new(reader);
    let mut pending_line = Vec::new();
    let mut events = session.subscribe();
    loop {
        tokio::select! {
            line = read_bounded_line(&mut lines, &mut pending_line) => {
                match line {
                    Ok(Some(BoundedLine::Line(line))) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        let request = serde_json::from_str::<CommandRequest>(&line).map_err(|_| ());
                        let inline = request
                            .as_ref()
                            .ok()
                            .is_some_and(is_inline_control_command);
                        if inline || request.is_err() {
                            let outcome = compute_client_command(
                                Arc::clone(&session),
                                client_id,
                                request,
                            );
                            dispatch_command_outcome(
                                Arc::clone(&session),
                                client_id,
                                outcome,
                                outbound_tx.clone(),
                            )
                            .await;
                        } else if command_tx.send(request).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(BoundedLine::TooLong)) => break,
                    Ok(None) | Err(_) => break,
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        if event_targets_client(&event, client_id)
                            && outbound_tx
                                .send(IpcOutbound::Message(event_value(event)))
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    session.unregister_client(client_id);
}

enum BoundedLine {
    Line(String),
    TooLong,
}

async fn read_bounded_line<R>(
    reader: &mut R,
    pending: &mut Vec<u8>,
) -> std::io::Result<Option<BoundedLine>>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        let mut fast_line: Option<String> = None;
        let (consumed, has_newline, too_long) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                if pending.is_empty() {
                    return Ok(None);
                }
                let line = String::from_utf8_lossy(pending).into_owned();
                pending.clear();
                if pending.capacity() > IPC_BUFFER_SHRINK_CAPACITY {
                    pending.shrink_to(IPC_BUFFER_SHRINK_CAPACITY);
                }
                return Ok(Some(BoundedLine::Line(line)));
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let end = newline.map_or(available.len(), |position| position + 1);
            // コピー前に MAX_IPC_LINE_BYTES 上限を検証する（P9B-IPC-001）。
            if pending.len() + end > MAX_IPC_LINE_BYTES {
                (0, false, true)
            } else if pending.is_empty() && newline.is_some() {
                let mut slice = &available[..end - 1];
                if slice.last() == Some(&b'\r') {
                    slice = &slice[..slice.len() - 1];
                }
                fast_line = Some(String::from_utf8_lossy(slice).into_owned());
                (end, true, false)
            } else {
                pending.extend_from_slice(&available[..end]);
                (end, newline.is_some(), false)
            }
        };
        if too_long {
            pending.clear();
            if pending.capacity() > IPC_BUFFER_SHRINK_CAPACITY {
                pending.shrink_to(IPC_BUFFER_SHRINK_CAPACITY);
            }
            return Ok(Some(BoundedLine::TooLong));
        }
        reader.consume(consumed);
        if let Some(line) = fast_line {
            return Ok(Some(BoundedLine::Line(line)));
        }
        if has_newline {
            if pending.last() == Some(&b'\n') {
                pending.pop();
            }
            if pending.last() == Some(&b'\r') {
                pending.pop();
            }
            let line = String::from_utf8_lossy(pending).into_owned();
            pending.clear();
            if pending.capacity() > IPC_BUFFER_SHRINK_CAPACITY {
                pending.shrink_to(IPC_BUFFER_SHRINK_CAPACITY);
            }
            return Ok(Some(BoundedLine::Line(line)));
        }
    }
}

fn is_inline_control_command(request: &CommandRequest) -> bool {
    matches!(
        request.command.first().and_then(Value::as_str),
        Some("get_property" | "observe_property" | "unobserve_property" | "request_log_messages")
    )
}

fn compute_client_command(
    session: Arc<PlayerSession>,
    client_id: u64,
    request: Result<CommandRequest, ()>,
) -> crate::session::CommandOutcome {
    match request {
        Ok(request) => session.handle_command(client_id, request),
        Err(()) => crate::session::CommandOutcome {
            response: crate::protocol::CommandResponse::invalid_parameter(None),
            events: Vec::new(),
            shutdown: false,
        },
    }
}

async fn dispatch_command_outcome(
    session: Arc<PlayerSession>,
    client_id: u64,
    outcome: crate::session::CommandOutcome,
    outbound: tokio::sync::mpsc::Sender<IpcOutbound>,
) {
    let response_value = serde_json::to_value(&outcome.response).unwrap_or_else(|error| {
        tracing::error!(%error, "IPC コマンド応答の JSON 化に失敗しました");
        serde_json::json!({
            "error": "internal serialization error",
            "request_id": outcome.response.request_id,
        })
    });
    let mut client_connected = outbound
        .send(IpcOutbound::Message(response_value))
        .await
        .is_ok();
    let shutdown = outcome.shutdown;
    for event in outcome.events {
        if !event_targets_client(&event, client_id) {
            session.emit_events(vec![event]);
            continue;
        }
        if client_connected
            && outbound
                .send(IpcOutbound::Message(event_value(event)))
                .await
                .is_err()
        {
            client_connected = false;
        }
    }
    if shutdown && (!client_connected || outbound.send(IpcOutbound::Shutdown).await.is_err()) {
        session.request_shutdown();
    }
}

fn event_targets_client(event: &SessionEvent, client_id: u64) -> bool {
    match event {
        SessionEvent::Broadcast(_) => true,
        SessionEvent::Targeted {
            client_id: target, ..
        } => *target == client_id,
    }
}

fn event_value(event: SessionEvent) -> Value {
    match event {
        SessionEvent::Broadcast(value) | SessionEvent::Targeted { value, .. } => value,
    }
}

async fn run_ipc_writer<W>(
    mut writer: W,
    mut outbound_rx: tokio::sync::mpsc::Receiver<IpcOutbound>,
    writer_session: Arc<PlayerSession>,
) where
    W: AsyncWrite + Unpin,
{
    let mut write_buf = Vec::with_capacity(IPC_BUFFER_SHRINK_CAPACITY);
    while let Some(first) = outbound_rx.recv().await {
        write_buf.clear();
        let mut shutdown_after_flush = false;
        let mut batch_count = match first {
            IpcOutbound::Message(value) => {
                if append_event_json(&mut write_buf, &value).is_err() {
                    continue;
                }
                1usize
            }
            IpcOutbound::Shutdown => {
                writer_session.request_shutdown();
                continue;
            }
        };
        while batch_count < MAX_IPC_BATCH_MESSAGES && write_buf.len() < MAX_IPC_BATCH_BYTES {
            match outbound_rx.try_recv() {
                Ok(IpcOutbound::Message(value)) => {
                    if append_event_json(&mut write_buf, &value).is_ok() {
                        batch_count += 1;
                    }
                }
                Ok(IpcOutbound::Shutdown) => {
                    // 先行メッセージ（quit 応答等）を書き出してから Shutdown を発火する。
                    shutdown_after_flush = true;
                    break;
                }
                Err(_) => break,
            }
        }
        if write_batch(&mut writer, &write_buf).await.is_err() {
            outbound_rx.close();
            let mut shutdown_requested = shutdown_after_flush;
            while let Some(value) = outbound_rx.recv().await {
                shutdown_requested |= matches!(value, IpcOutbound::Shutdown);
            }
            if shutdown_requested {
                writer_session.request_shutdown();
            }
            break;
        }
        if write_buf.capacity() > IPC_BUFFER_SHRINK_CAPACITY {
            write_buf.clear();
            write_buf.shrink_to(IPC_BUFFER_SHRINK_CAPACITY);
        }
        if shutdown_after_flush {
            writer_session.request_shutdown();
        }
    }
}

fn append_event_json(buf: &mut Vec<u8>, event: &Value) -> serde_json::Result<()> {
    serde_json::to_writer(&mut *buf, event)?;
    buf.push(b'\n');
    Ok(())
}

async fn write_batch<W>(writer: &mut W, encoded: &[u8]) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(encoded).await?;
    writer.flush().await
}

#[cfg(all(test, windows))]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    #[tokio::test]
    async fn p0_pipe_001_windows_named_pipe_accepts_probe_then_real_client() {
        let pipe_name = format!(
            r"\\.\pipe\ytb-player-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut listening = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
            .unwrap();

        let probe = tokio::spawn({
            let pipe_name = pipe_name.clone();
            async move { ClientOptions::new().open(pipe_name).unwrap() }
        });
        listening.connect().await.unwrap();
        let connected_probe = listening;
        listening = ServerOptions::new().create(&pipe_name).unwrap();
        drop(connected_probe);
        drop(probe.await.unwrap());

        let client_task = tokio::spawn({
            let pipe_name = pipe_name.clone();
            async move {
                let mut client = BufReader::new(ClientOptions::new().open(pipe_name).unwrap());
                client
                    .write_all(br#"{"command":["get_property","mpv-version"],"request_id":1}"#)
                    .await
                    .unwrap();
                client.write_all(b"\n").await.unwrap();
                let mut response = String::new();
                client.read_line(&mut response).await.unwrap();
                response
            }
        });

        listening.connect().await.unwrap();
        let mut server = BufReader::new(listening);
        let mut request = String::new();
        server.read_line(&mut request).await.unwrap();
        assert_eq!(
            request.trim_end_matches(['\r', '\n']),
            r#"{"command":["get_property","mpv-version"],"request_id":1}"#
        );
        server
            .write_all(
                br#"{"data":"ytb-player 0.1.0","error":"success","request_id":1}
"#,
            )
            .await
            .unwrap();
        let response = client_task.await.unwrap();
        assert!(response.contains(r#""error":"success""#));
    }

    #[tokio::test]
    async fn restricted_pipe_server_allows_current_user_and_enforces_first_instance() {
        let sddl = super::current_user_sddl().expect("現ユーザー SDDL 取得に成功すること");
        assert!(
            sddl.starts_with("D:(A;;GA;;;S-1-"),
            "現ユーザー SID 限定 DACL 形式であること: {sddl}"
        );

        let pipe_name = format!(
            r"\\.\pipe\ytb-player-acl-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let server = super::create_restricted_pipe_server(&pipe_name, &sddl, true)
            .expect("初回制限付きパイプ作成に成功すること");

        // 同名パイプで first_instance=true の重複作成は拒否される
        assert!(
            super::create_restricted_pipe_server(&pipe_name, &sddl, true).is_err(),
            "同名パイプの重複 first_pipe_instance 作成は失敗すること"
        );

        let client = tokio::spawn({
            let pipe_name = pipe_name.clone();
            async move { ClientOptions::new().open(pipe_name) }
        });
        server
            .connect()
            .await
            .expect("同一ユーザー接続を受理すること");
        client
            .await
            .unwrap()
            .expect("同一ユーザークライアントが開けること");
    }

    #[test]
    fn token_user_buffer_layout_rejects_too_small_and_aligns_valid() {
        assert!(super::token_user_buffer_layout(0).is_err());
        assert!(super::token_user_buffer_layout(1).is_err());
        let (words, bytes) = super::token_user_buffer_layout(64).unwrap();
        assert!(words >= 1);
        assert!(bytes >= 64);
        assert_eq!(bytes as usize, words * std::mem::size_of::<usize>());
    }

    #[test]
    fn ipc_concurrency_semaphore_caps_and_releases() {
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(
            super::MAX_IPC_CONCURRENT_CLIENTS,
        ));
        let mut held = Vec::new();
        for _ in 0..super::MAX_IPC_CONCURRENT_CLIENTS {
            held.push(std::sync::Arc::clone(&sem).try_acquire_owned().unwrap());
        }
        assert!(
            std::sync::Arc::clone(&sem).try_acquire_owned().is_err(),
            "上限超過の接続許可は拒否されること"
        );
        held.pop();
        assert!(
            std::sync::Arc::clone(&sem).try_acquire_owned().is_ok(),
            "切断で許可が解放されること"
        );
    }

    #[tokio::test]
    async fn windows_pipe_server_survives_immediate_probe_disconnect_before_real_client() {
        let pipe_name = format!(
            r"\\.\pipe\ytb-player-probe-race-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let endpoint = std::path::PathBuf::from(&pipe_name);
        let session = crate::session::PlayerSession::new(
            std::sync::Arc::new(crate::audio::NullAudioSink::new()),
            true,
            100.0,
            1.0,
            "auto".to_string(),
        );
        let server_task = tokio::spawn({
            let endpoint = endpoint.clone();
            let session = std::sync::Arc::clone(&session);
            async move { super::run_windows_pipe_server(&endpoint, session).await }
        });

        // 複数回の即時 open -> drop プローブを連続送信して ERROR_NO_DATA (232) 競合を起こしても
        // サーバーが終了せず後続の本クライアントへ正常応答することを確認する
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut probed = 0usize;
        while probed < 5 && std::time::Instant::now() < deadline {
            match ClientOptions::new().open(&pipe_name) {
                Ok(client) => {
                    drop(client);
                    probed += 1;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
            }
        }
        assert_eq!(probed, 5, "プローブ接続が 5 回成立すること");

        let mut client = loop {
            match ClientOptions::new().open(&pipe_name) {
                Ok(c) => break BufReader::new(c),
                Err(_) if std::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                Err(e) => panic!("本クライアント接続に失敗: {e}"),
            }
        };
        client
            .write_all(br#"{"command":["get_property","mpv-version"],"request_id":1}"#)
            .await
            .unwrap();
        client.write_all(b"\n").await.unwrap();
        client.flush().await.unwrap();
        let mut response = String::new();
        client.read_line(&mut response).await.unwrap();
        assert!(
            response.contains(r#""error":"success""#),
            "プローブ連続切断後も本クライアントが応答を得られること: {response}"
        );

        session.request_shutdown();
        let server_res = tokio::time::timeout(std::time::Duration::from_secs(3), server_task)
            .await
            .expect("サーバーが停止すること")
            .unwrap();
        assert!(
            server_res.is_ok(),
            "サーバーが正常終了すること: {server_res:?}"
        );
    }

    #[tokio::test]
    async fn restricted_pipe_connect_returns_error_no_data_on_pre_connect_probe_drop_and_recovers()
    {
        const ERROR_NO_DATA: i32 = 232;
        let sddl = super::current_user_sddl().expect("現ユーザー SDDL 取得に成功すること");
        let pipe_name = format!(
            r"\\.\pipe\ytb-player-232-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let first = super::create_restricted_pipe_server(&pipe_name, &sddl, true).unwrap();

        // ConnectNamedPipe (connect().await) の前に同期で open -> 即 drop する。
        // 環境・Tokio バージョンにより Ok(()) または ERROR_NO_DATA (232) が返り得るが、
        // いずれの場合も次インスタンス生成＋旧ハンドル破棄で本クライアントを受理できること。
        drop(ClientOptions::new().open(&pipe_name).unwrap());
        if let Err(err) = first.connect().await {
            assert_eq!(err.raw_os_error(), Some(ERROR_NO_DATA));
        }

        // 復帰手順: 旧ハンドル保持中に次インスタンスを先に生成してから旧ハンドルを破棄する
        let next = super::create_restricted_pipe_server(&pipe_name, &sddl, false).unwrap();
        drop(first);

        let client = tokio::spawn({
            let pipe_name = pipe_name.clone();
            async move { ClientOptions::new().open(pipe_name) }
        });
        next.connect()
            .await
            .expect("復帰後の次パイプインスタンスで本クライアントを受理すること");
        client.await.unwrap().expect("本クライアントが開けること");
    }

    #[tokio::test]
    async fn w2b_2_read_bounded_line_reuses_buffer_and_enforces_limit_before_copy() {
        use tokio::io::BufReader;

        let input = b"first-line\r\nsecond-line\nthird-tail";
        let mut reader = BufReader::with_capacity(4, &input[..]);
        let mut pending = Vec::new();

        match super::read_bounded_line(&mut reader, &mut pending)
            .await
            .unwrap()
        {
            Some(super::BoundedLine::Line(line)) => assert_eq!(line, "first-line"),
            _ => panic!("1 行目が読み取れること"),
        }
        let reused_cap = pending.capacity();
        assert!(
            reused_cap > 0,
            "複数チャンク読込後に pending バッファ容量が再利用保持されること"
        );

        match super::read_bounded_line(&mut reader, &mut pending)
            .await
            .unwrap()
        {
            Some(super::BoundedLine::Line(line)) => assert_eq!(line, "second-line"),
            _ => panic!("2 行目が読み取れること"),
        }
        assert!(pending.capacity() >= reused_cap);

        match super::read_bounded_line(&mut reader, &mut pending)
            .await
            .unwrap()
        {
            Some(super::BoundedLine::Line(line)) => assert_eq!(line, "third-tail"),
            _ => panic!("改行なし末尾行が読み取れること"),
        }
        assert!(super::read_bounded_line(&mut reader, &mut pending)
            .await
            .unwrap()
            .is_none());

        // MAX_IPC_LINE_BYTES 超過時はコピー前に TooLong を返すこと（P9B-IPC-001）
        let oversized = vec![b'x'; super::MAX_IPC_LINE_BYTES + 1];
        let mut oversized_reader = BufReader::new(&oversized[..]);
        let mut fresh_pending = Vec::new();
        assert!(matches!(
            super::read_bounded_line(&mut oversized_reader, &mut fresh_pending)
                .await
                .unwrap(),
            Some(super::BoundedLine::TooLong)
        ));
        assert!(fresh_pending.is_empty());
    }

    #[tokio::test]
    async fn w2b_2_ipc_batch_writer_flushes_before_shutdown_and_handles_write_error() {
        use tokio::io::AsyncReadExt;

        // (1) 40 件（32 件上限超）+ 大ペイロード + Shutdown が先行フラッシュ付きで全件届くこと。
        let (mut client_read, server_write) = tokio::io::duplex(256 * 1024);
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let session = crate::session::PlayerSession::new(
            std::sync::Arc::new(crate::audio::NullAudioSink::new()),
            true,
            100.0,
            1.0,
            "auto".to_string(),
        );
        let shutdown_rx = session.shutdown_receiver();
        for i in 0..40_u64 {
            tx.send(super::IpcOutbound::Message(serde_json::json!({ "seq": i })))
                .await
                .unwrap();
        }
        tx.send(super::IpcOutbound::Message(
            serde_json::json!({ "big": "x".repeat(8192) }),
        ))
        .await
        .unwrap();
        tx.send(super::IpcOutbound::Shutdown).await.unwrap();
        drop(tx);

        super::run_ipc_writer(server_write, rx, std::sync::Arc::clone(&session)).await;
        assert!(
            *shutdown_rx.borrow(),
            "IpcOutbound::Shutdown 処理後に request_shutdown が呼ばれること"
        );
        let mut received = String::new();
        client_read.read_to_string(&mut received).await.unwrap();
        let lines: Vec<&str> = received.lines().collect();
        assert_eq!(
            lines.len(),
            41,
            "先行 41 メッセージが欠損なくフラッシュされること"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(lines[0]).unwrap()["seq"],
            0
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(lines[39]).unwrap()["seq"],
            39
        );

        // (2) 書き出しエラー時でも後続キュー内の Shutdown を拾って request_shutdown() を呼ぶこと（P5-IPC-002）。
        let (client_drop, server_broken) = tokio::io::duplex(64);
        drop(client_drop);
        let (tx2, rx2) = tokio::sync::mpsc::channel(16);
        let session2 = crate::session::PlayerSession::new(
            std::sync::Arc::new(crate::audio::NullAudioSink::new()),
            true,
            100.0,
            1.0,
            "auto".to_string(),
        );
        let shutdown_rx2 = session2.shutdown_receiver();
        tx2.send(super::IpcOutbound::Message(
            serde_json::json!({ "error": "success" }),
        ))
        .await
        .unwrap();
        tx2.send(super::IpcOutbound::Shutdown).await.unwrap();
        drop(tx2);
        super::run_ipc_writer(server_broken, rx2, std::sync::Arc::clone(&session2)).await;
        assert!(
            *shutdown_rx2.borrow(),
            "書き出し失敗時でもキュー内の Shutdown で request_shutdown() が実行されること"
        );
    }

    #[tokio::test]
    async fn pr20_screenshot_to_file_is_bounded_by_semaphore() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let session = crate::session::PlayerSession::new(
            std::sync::Arc::new(crate::audio::NullAudioSink::new()),
            true,
            100.0,
            1.0,
            "auto".to_string(),
        );
        let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(
            super::MAX_CONCURRENT_SCREENSHOTS,
        ));
        let held1 = std::sync::Arc::clone(&permits)
            .try_acquire_owned()
            .expect("permit 1");
        let held2 = std::sync::Arc::clone(&permits)
            .try_acquire_owned()
            .expect("permit 2");
        assert!(std::sync::Arc::clone(&permits).try_acquire_owned().is_err());

        let (mut client, server) = tokio::io::duplex(4096);
        let client_task = tokio::spawn(super::handle_client(
            server,
            std::sync::Arc::clone(&session),
            1,
            std::sync::Arc::clone(&permits),
        ));

        let payload = serde_json::json!({
            "command": ["screenshot-to-file", "unused.png"],
            "request_id": 77
        })
        .to_string()
            + "\n";
        client.write_all(payload.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            reader.read_line(&mut line),
        )
        .await
        .expect("上限超過時は即座にエラー応答が返ること")
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["request_id"], 77);
        assert_eq!(resp["error"], "error");
        assert_eq!(permits.available_permits(), 0);

        drop(held1);
        drop(held2);
        assert_eq!(
            permits.available_permits(),
            super::MAX_CONCURRENT_SCREENSHOTS
        );

        // 1 枠解放後はセマフォに阻害されず処理経路まで到達できる（映像なしのため即応答）。
        let mut client = reader.into_inner();
        let payload2 = serde_json::json!({
            "command": ["get_property", "volume"],
            "request_id": 78
        })
        .to_string()
            + "\n";
        client.write_all(payload2.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        line.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            reader.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let resp2: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp2["request_id"], 78);
        assert_eq!(resp2["error"], "success");
        drop(reader);
        client_task.await.unwrap();
    }
}
