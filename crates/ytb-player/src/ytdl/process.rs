//! yt-dlp 子プロセス起動、パイプ回収、プロセスツリー終了ガード、stderr 診断抽出。

use std::io::{ErrorKind, Read};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(unix)]
use std::process::Stdio;

use crate::error::{redact_ytdl_sensitive_text, YtbError};

use super::{CancelToken, YtdlDiagnostic};

#[cfg(windows)]
pub(super) const CREATE_NO_WINDOW: u32 = 0x08000000;

pub(super) const DEFAULT_YTDL_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const DEFAULT_MAX_YTDL_STDOUT_BYTES: usize = 16 * 1024 * 1024;
pub(super) const DEFAULT_MAX_YTDL_STDERR_BYTES: usize = 1024 * 1024;
const DEFAULT_PIPE_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const PIPE_READ_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy)]
pub(super) struct YtdlExecLimits {
    pub(super) timeout: Duration,
    pub(super) max_stdout_bytes: usize,
    pub(super) max_stderr_bytes: usize,
    pub(super) pipe_join_timeout: Duration,
}

impl Default for YtdlExecLimits {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_YTDL_TIMEOUT,
            max_stdout_bytes: DEFAULT_MAX_YTDL_STDOUT_BYTES,
            max_stderr_bytes: DEFAULT_MAX_YTDL_STDERR_BYTES,
            pipe_join_timeout: DEFAULT_PIPE_JOIN_TIMEOUT,
        }
    }
}

struct PipeCloseGuard {
    open_pipes: Arc<AtomicUsize>,
    cancel: Option<CancelToken>,
}

impl Drop for PipeCloseGuard {
    fn drop(&mut self) {
        if self.open_pipes.fetch_sub(1, Ordering::AcqRel) == 1 {
            if let Some(cancel) = &self.cancel {
                cancel.notify_state_change();
            }
        }
    }
}

pub(super) enum PipeReadResult {
    Ok(Vec<u8>),
    LimitExceeded,
    IoError(std::io::Error),
}

pub(super) fn spawn_pipe_reader(
    mut reader: impl Read + Send + 'static,
    limit: usize,
    abort_on_limit: bool,
    exceeded_flag: Option<Arc<AtomicBool>>,
    open_pipes: Arc<AtomicUsize>,
    wake: CancelToken,
) -> mpsc::Receiver<PipeReadResult> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _guard = PipeCloseGuard {
            open_pipes,
            cancel: Some(wake.clone()),
        };
        let mut output = Vec::new();
        let mut buf = vec![0u8; PIPE_READ_CHUNK_BYTES];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    let _ = tx.send(PipeReadResult::Ok(output));
                    break;
                }
                Ok(n) => {
                    if output.len().saturating_add(n) <= limit {
                        output.extend_from_slice(&buf[..n]);
                    } else if abort_on_limit {
                        if let Some(flag) = &exceeded_flag {
                            flag.store(true, Ordering::Release);
                        }
                        wake.notify_state_change();
                        let _ = tx.send(PipeReadResult::LimitExceeded);
                        break;
                    } else {
                        // stderr は上限までのみ保持し、超過分はパイプ詰まり防止のため読み捨てる。
                        let remain = limit.saturating_sub(output.len());
                        if remain > 0 {
                            output.extend_from_slice(&buf[..remain]);
                        }
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => {
                    let _ = tx.send(PipeReadResult::IoError(error));
                    break;
                }
            }
        }
    });
    rx
}

pub(super) fn collect_pipe_output(
    rx: &mpsc::Receiver<PipeReadResult>,
    deadline: Instant,
    label: &str,
    child: &mut Child,
    tree_guard: &ChildProcessTreeGuard,
) -> Result<Vec<u8>, YtbError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(PipeReadResult::Ok(bytes)) => Ok(bytes),
        Ok(PipeReadResult::LimitExceeded) => {
            tree_guard.terminate(child);
            Err(YtbError::StreamResolution(format!(
                "yt-dlp {label} が上限サイズを超えました"
            )))
        }
        Ok(PipeReadResult::IoError(error)) => Err(YtbError::StreamResolution(format!(
            "yt-dlp {label} を読めません: {error}"
        ))),
        Err(RecvTimeoutError::Disconnected) => Err(YtbError::StreamResolution(format!(
            "yt-dlp {label} 読み取りに失敗しました"
        ))),
        Err(RecvTimeoutError::Timeout) => {
            tree_guard.terminate(child);
            Err(YtbError::StreamResolution(format!(
                "yt-dlp {label} の読み取りがタイムアウトしました"
            )))
        }
    }
}

pub(super) fn configure_child_command(command: &mut Command) {
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        command.process_group(0);
    }
}

/// 子プロセスおよびその子孫プロセスツリーを終了させるためのガード。
/// Windows では子プロセス専用 Job Object（`KILL_ON_JOB_CLOSE`、親プロセス非登録、
/// `BREAKAWAY_OK` 非付与）、Unix では独立プロセスグループへの `SIGKILL` を使用する。
pub(super) struct ChildProcessTreeGuard {
    #[cfg(windows)]
    job: Option<windows_sys::Win32::Foundation::HANDLE>,
    #[cfg(unix)]
    pgid: Option<u32>,
}

impl ChildProcessTreeGuard {
    /// `command.spawn()` 前に終了管理リソースを準備する。
    /// Windows では `CreateJobObjectW` + `SetInformationJobObject` を前倒しし、
    /// `spawn()` から `AssignProcessToJobObject` までの未登録窓を最小化する
    /// （`spawn()` 失敗時は `Drop` で `CloseHandle` される）。
    #[cfg(windows)]
    pub(super) fn prepare() -> Self {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        // SAFETY: NULL セキュリティ属性（既定 DACL・非継承）および無名 Job の生成。
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            // SAFETY: 直前の Win32 API エラーコード取得のみで副作用はない。
            let err = unsafe { GetLastError() };
            tracing::warn!(
                win32_error = err,
                "yt-dlp 終了管理用 Win32 Job Object の生成に失敗しました（child.kill で継続）"
            );
            return Self { job: None };
        }
        // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` はゼロ初期化可能な C 構造体。
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `handle` は直前の `CreateJobObjectW` が返した有効なローカル所有ハンドルで、
        // `info` の正確なバイト長を渡している。所有権移転は発生しない。
        let set_ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if set_ok == 0 {
            // SAFETY: 直前の Win32 API エラーコード取得のみで副作用はない。
            let err = unsafe { GetLastError() };
            // SAFETY: `handle` は直前の `CreateJobObjectW` で取得したローカル所有の有効な
            // Job Object ハンドルであり、失敗経路で 1 回だけ閉じて解放する。
            unsafe {
                CloseHandle(handle);
            }
            tracing::warn!(
                win32_error = err,
                "yt-dlp 用 Win32 Job Object への KILL_ON_JOB_CLOSE 設定に失敗しました（child.kill で継続）"
            );
            return Self { job: None };
        }
        Self { job: Some(handle) }
    }

    #[cfg(windows)]
    pub(super) fn attach(&mut self, child: &Child) {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

        let Some(handle) = self.job else {
            return;
        };
        let process_handle = child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        // SAFETY: `handle` は有効な Job Object、`process_handle` は生存中 `child` が所有するプロセスハンドル。
        // 親プロセス自身（`GetCurrentProcess()`）は登録しない。
        let assign_ok = unsafe { AssignProcessToJobObject(handle, process_handle) };
        if assign_ok == 0 {
            // SAFETY: 直前の Win32 API エラーコード取得のみで副作用はない。
            let err = unsafe { GetLastError() };
            if let Some(owned_handle) = self.job.take() {
                // SAFETY: `owned_handle` は `prepare` で取得したローカル所有の有効な
                // Job Object ハンドルであり、`take()` により失敗経路で 1 回だけ閉じて解放する。
                unsafe {
                    CloseHandle(owned_handle);
                }
            }
            tracing::debug!(
                win32_error = err,
                "yt-dlp の Win32 Job Object 登録に失敗しました（短命終了または制約環境、child.kill で継続）"
            );
        }
    }

    #[cfg(unix)]
    pub(super) fn prepare() -> Self {
        Self { pgid: None }
    }

    #[cfg(unix)]
    pub(super) fn attach(&mut self, child: &Child) {
        self.pgid = Some(child.id());
    }

    #[cfg(not(any(windows, unix)))]
    pub(super) fn prepare() -> Self {
        Self {}
    }

    #[cfg(not(any(windows, unix)))]
    pub(super) fn attach(&mut self, _child: &Child) {}

    #[cfg(test)]
    fn none() -> Self {
        #[cfg(windows)]
        {
            Self { job: None }
        }
        #[cfg(unix)]
        {
            Self { pgid: None }
        }
        #[cfg(not(any(windows, unix)))]
        {
            Self {}
        }
    }

    pub(super) fn terminate(&self, child: &mut Child) {
        #[cfg(windows)]
        {
            let mut killed_tree = false;
            if let Some(handle) = self.job {
                // SAFETY: `handle` は本ガードが所有する有効な Job Object ハンドルであり、
                // 配下の yt-dlp と子孫プロセスを一括終了する。
                killed_tree = unsafe {
                    windows_sys::Win32::System::JobObjects::TerminateJobObject(handle, 1)
                } != 0;
            }
            if !killed_tree {
                let _ = child.kill();
            }
        }
        #[cfg(unix)]
        {
            let killed_group = self.pgid.is_some_and(|pgid| {
                Command::new("kill")
                    .args(["-KILL", "--", &format!("-{pgid}")])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            });
            if !killed_group {
                let _ = child.kill();
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

impl Drop for ChildProcessTreeGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(handle) = self.job.take() {
            // SAFETY: 本ガードが所有する Job Object ハンドルをドロップ時に 1 回だけ閉じる。
            // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` により残留子孫プロセスも回収される。
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

#[cfg(test)]
pub(super) fn wait_for_child_exit(
    child: &mut Child,
    open_pipes: &AtomicUsize,
    cancel: Option<&CancelToken>,
) -> Result<ExitStatus, YtbError> {
    let wake = cancel.cloned().unwrap_or_else(CancelToken::new);
    let stdout_exceeded = AtomicBool::new(false);
    let tree_guard = ChildProcessTreeGuard::none();
    wait_for_child_exit_with_limits(
        child,
        &tree_guard,
        open_pipes,
        &wake,
        cancel,
        &stdout_exceeded,
        DEFAULT_YTDL_TIMEOUT,
    )
}

pub(super) fn wait_for_child_exit_with_limits(
    child: &mut Child,
    tree_guard: &ChildProcessTreeGuard,
    open_pipes: &AtomicUsize,
    wake: &CancelToken,
    cancel: Option<&CancelToken>,
    stdout_exceeded: &AtomicBool,
    timeout: Duration,
) -> Result<ExitStatus, YtbError> {
    let deadline = Instant::now() + timeout;
    loop {
        let observed_epoch = wake.epoch();
        if cancel.is_some_and(CancelToken::is_cancelled) {
            tree_guard.terminate(child);
            return Err(YtbError::StreamResolution(
                "yt-dlp 解決がキャンセルされました".to_string(),
            ));
        }
        if stdout_exceeded.load(Ordering::Acquire) {
            tree_guard.terminate(child);
            return Err(YtbError::StreamResolution(
                "yt-dlp stdout が上限サイズを超えました".to_string(),
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            tree_guard.terminate(child);
            return Err(YtbError::StreamResolution(
                "yt-dlp 解決がタイムアウトしました".to_string(),
            ));
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                // パイプ EOF 到達後はカーネル側の終了反映まで極短待機し、通常時はパイプ EOF・
                // 上限超過・CancelToken::cancel() で即起床する。外部 AtomicBool 互換のため上限 20ms で再点検する。
                let base_slice = if open_pipes.load(Ordering::Acquire) == 0 {
                    Duration::from_millis(2)
                } else {
                    Duration::from_millis(20)
                };
                let wait_slice = base_slice.min(deadline.saturating_duration_since(now));
                wake.wait_for_change_or_timeout(observed_epoch, wait_slice);
            }
            Err(error) => {
                tree_guard.terminate(child);
                return Err(YtbError::StreamResolution(format!(
                    "yt-dlp の終了状態を取得できません: {error}"
                )));
            }
        }
    }
}

pub(super) fn extract_ytdl_diagnostics(stderr: &[u8]) -> Vec<YtdlDiagnostic> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter_map(|line| {
            let level = if line.contains("ERROR:") {
                "error"
            } else if line.contains("WARNING:") {
                "warn"
            } else {
                return None;
            };
            let mut text = redact_ytdl_sensitive_text(line);
            text.push('\n');
            Some(YtdlDiagnostic {
                level: level.to_string(),
                text,
            })
        })
        .collect()
}
