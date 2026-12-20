use std::collections::{BTreeMap, HashSet};
use std::io::{ErrorKind, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

use serde_json::Value;

use crate::error::YtbError;
use crate::model::{StreamManifest, StreamSource, SubtitleStream};
use crate::subtitle::{
    is_valid_header, is_valid_subtitle_http_url, is_webvtt_stream, subtitle_lang_priority,
    MAX_SUBTITLE_TRACKS,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const DEFAULT_YTDL_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_YTDL_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_YTDL_STDERR_BYTES: usize = 1024 * 1024;
const DEFAULT_PIPE_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const PIPE_READ_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy)]
struct YtdlExecLimits {
    timeout: Duration,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    pipe_join_timeout: Duration,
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

/// yt-dlp 呼び出し設定。`raw_options` は mpv `--ytdl-raw-options` の値を保持する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtdlOptions {
    pub enabled: bool,
    pub executable: String,
    pub format_expression: String,
    pub raw_options: Vec<String>,
    pub lavf_options: BTreeMap<String, String>,
}

impl Default for YtdlOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            executable: "yt-dlp".to_string(),
            format_expression: String::new(),
            raw_options: Vec::new(),
            lavf_options: BTreeMap::new(),
        }
    }
}

/// yt-dlp stderr から抽出した診断ログ行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtdlDiagnostic {
    pub level: String,
    pub text: String,
}

/// yt-dlp 解決器の境界。テストではプロセスを使わない偽解決器を注入する。
pub trait StreamResolver: Send + Sync {
    fn resolve(&self, url: &str, format_expression: &str) -> Result<StreamManifest, YtbError>;

    fn take_diagnostics(&self) -> Vec<YtdlDiagnostic> {
        Vec::new()
    }
}

/// クロスプラットフォームの軽量キャンセル通知トークン（`AtomicBool` + `Condvar`）。
#[derive(Clone, Debug)]
pub struct CancelToken {
    inner: Arc<CancelTokenInner>,
}

#[derive(Debug)]
struct CancelTokenInner {
    cancelled: Arc<AtomicBool>,
    external_flag: bool,
    wait_lock: Mutex<u64>,
    wait_cv: Condvar,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelTokenInner {
                cancelled: Arc::new(AtomicBool::new(false)),
                external_flag: false,
                wait_lock: Mutex::new(0),
                wait_cv: Condvar::new(),
            }),
        }
    }

    /// 既存の `Arc<AtomicBool>` キャンセルフラグをラップする。
    pub fn from_atomic(flag: Arc<AtomicBool>) -> Self {
        Self {
            inner: Arc::new(CancelTokenInner {
                cancelled: flag,
                external_flag: true,
                wait_lock: Mutex::new(0),
                wait_cv: Condvar::new(),
            }),
        }
    }

    /// キャンセル状態を設定し、待機中スレッドを即座に起床させる。
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        self.notify_state_change();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    pub fn as_atomic(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner.cancelled)
    }

    /// キャンセルされるまで `Condvar` で待機する。
    pub fn wait_cancelled(&self) {
        let mut epoch = crate::sync::lock_or_recover(&self.inner.wait_lock);
        while !self.is_cancelled() {
            if self.inner.external_flag {
                let (next_epoch, _) = crate::sync::wait_timeout_or_recover(
                    &self.inner.wait_cv,
                    epoch,
                    Duration::from_millis(20),
                );
                epoch = next_epoch;
            } else {
                epoch = crate::sync::wait_or_recover(&self.inner.wait_cv, epoch);
            }
        }
    }

    /// キャンセルまたはタイムアウトまで待機し、キャンセル済みなら `true` を返す。
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        if self.is_cancelled() {
            return true;
        }
        let deadline = Instant::now() + timeout;
        let mut epoch = crate::sync::lock_or_recover(&self.inner.wait_lock);
        while !self.is_cancelled() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait_for = if self.inner.external_flag {
                remaining.min(Duration::from_millis(20))
            } else {
                remaining
            };
            let (next_epoch, _) =
                crate::sync::wait_timeout_or_recover(&self.inner.wait_cv, epoch, wait_for);
            epoch = next_epoch;
        }
        self.is_cancelled()
    }

    fn epoch(&self) -> u64 {
        *crate::sync::lock_or_recover(&self.inner.wait_lock)
    }

    fn notify_state_change(&self) {
        let mut epoch = crate::sync::lock_or_recover(&self.inner.wait_lock);
        *epoch = epoch.wrapping_add(1);
        self.inner.wait_cv.notify_all();
    }

    fn wait_for_change_or_timeout(&self, observed_epoch: u64, timeout: Duration) {
        let epoch = crate::sync::lock_or_recover(&self.inner.wait_lock);
        if *epoch != observed_epoch || self.is_cancelled() {
            return;
        }
        let _ = crate::sync::wait_timeout_or_recover(&self.inner.wait_cv, epoch, timeout);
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

/// 実際の yt-dlp プロセスを呼ぶ解決器。
pub struct YtdlResolver {
    options: YtdlOptions,
    cancel: Option<CancelToken>,
    limits: YtdlExecLimits,
    diagnostics: Mutex<Vec<YtdlDiagnostic>>,
}

impl YtdlResolver {
    pub fn new(options: YtdlOptions) -> Self {
        Self {
            options,
            cancel: None,
            limits: YtdlExecLimits::default(),
            diagnostics: Mutex::new(Vec::new()),
        }
    }

    pub fn with_cancel(options: YtdlOptions, cancel: Arc<AtomicBool>) -> Self {
        Self::with_cancel_token(options, CancelToken::from_atomic(cancel))
    }

    pub fn with_cancel_token(options: YtdlOptions, cancel: CancelToken) -> Self {
        Self {
            options,
            cancel: Some(cancel),
            limits: YtdlExecLimits::default(),
            diagnostics: Mutex::new(Vec::new()),
        }
    }

    #[cfg(test)]
    fn with_limits_for_test(options: YtdlOptions, limits: YtdlExecLimits) -> Self {
        Self {
            options,
            cancel: None,
            limits,
            diagnostics: Mutex::new(Vec::new()),
        }
    }

    pub fn resolution_args(&self, url: &str, format_expression: &str) -> Vec<String> {
        let mut args = vec![
            "--dump-single-json".to_string(),
            "--no-playlist".to_string(),
            "--no-warnings".to_string(),
        ];
        if !format_expression.trim().is_empty() {
            args.push("-f".to_string());
            args.push(format_expression.trim().to_string());
        }
        for raw in &self.options.raw_options {
            args.extend(expand_ytdl_raw_options(raw));
        }
        args.push("--".to_string());
        args.push(url.to_string());
        args
    }
}

impl StreamResolver for YtdlResolver {
    fn take_diagnostics(&self) -> Vec<YtdlDiagnostic> {
        std::mem::take(&mut crate::sync::lock_or_recover(&self.diagnostics))
    }

    fn resolve(&self, url: &str, format_expression: &str) -> Result<StreamManifest, YtbError> {
        if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(YtbError::StreamResolution(
                "yt-dlp 解決がキャンセルされました".to_string(),
            ));
        }
        let args = self.resolution_args(url, format_expression);
        let mut command = Command::new(&self.options.executable);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_child_command(&mut command);
        let mut tree_guard = ChildProcessTreeGuard::prepare();
        let mut child = command.spawn().map_err(|error| {
            YtbError::StreamResolution(format!(
                "yt-dlp を起動できません（{}）: {error}",
                self.options.executable
            ))
        })?;
        tree_guard.attach(&child);
        let Some(stdout) = child.stdout.take() else {
            tree_guard.terminate(&mut child);
            return Err(YtbError::StreamResolution(
                "yt-dlp stdout pipe を取得できません".to_string(),
            ));
        };
        let Some(stderr) = child.stderr.take() else {
            tree_guard.terminate(&mut child);
            return Err(YtbError::StreamResolution(
                "yt-dlp stderr pipe を取得できません".to_string(),
            ));
        };
        let wake = self.cancel.clone().unwrap_or_default();
        let open_pipes = Arc::new(AtomicUsize::new(2));
        let stdout_exceeded = Arc::new(AtomicBool::new(false));
        let stdout_rx = spawn_pipe_reader(
            stdout,
            self.limits.max_stdout_bytes,
            true,
            Some(Arc::clone(&stdout_exceeded)),
            Arc::clone(&open_pipes),
            wake.clone(),
        );
        let stderr_rx = spawn_pipe_reader(
            stderr,
            self.limits.max_stderr_bytes,
            false,
            None,
            Arc::clone(&open_pipes),
            wake.clone(),
        );
        let status = wait_for_child_exit_with_limits(
            &mut child,
            &tree_guard,
            &open_pipes,
            &wake,
            self.cancel.as_ref(),
            &stdout_exceeded,
            self.limits.timeout,
        )?;
        let pipe_deadline = Instant::now() + self.limits.pipe_join_timeout;
        let stdout =
            collect_pipe_output(&stdout_rx, pipe_deadline, "stdout", &mut child, &tree_guard)?;
        let stderr =
            collect_pipe_output(&stderr_rx, pipe_deadline, "stderr", &mut child, &tree_guard)?;
        let output = std::process::Output {
            status,
            stdout,
            stderr,
        };
        *crate::sync::lock_or_recover(&self.diagnostics) = extract_ytdl_diagnostics(&output.stderr);
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail =
                if stderr.contains("403") || stderr.to_ascii_lowercase().contains("forbidden") {
                    "HTTP 403"
                } else {
                    "yt-dlp 側エラー"
                };
            return Err(YtbError::StreamResolution(format!(
                "ストリーム解決に失敗しました（{detail}、exit status: {}）",
                output.status
            )));
        }
        let manifest = parse_stream_manifest(&output.stdout, url, format_expression, args)?;
        validate_resolved_manifest_urls(&manifest)?;
        Ok(manifest)
    }
}

enum PipeReadResult {
    Ok(Vec<u8>),
    LimitExceeded,
    IoError(std::io::Error),
}

fn spawn_pipe_reader(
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

fn collect_pipe_output(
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

fn configure_child_command(command: &mut Command) {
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
struct ChildProcessTreeGuard {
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
    fn prepare() -> Self {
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
    fn attach(&mut self, child: &Child) {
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
    fn prepare() -> Self {
        Self { pgid: None }
    }

    #[cfg(unix)]
    fn attach(&mut self, child: &Child) {
        self.pgid = Some(child.id());
    }

    #[cfg(not(any(windows, unix)))]
    fn prepare() -> Self {
        Self {}
    }

    #[cfg(not(any(windows, unix)))]
    fn attach(&mut self, _child: &Child) {}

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

    fn terminate(&self, child: &mut Child) {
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
fn wait_for_child_exit(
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

fn wait_for_child_exit_with_limits(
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

fn extract_ytdl_diagnostics(stderr: &[u8]) -> Vec<YtdlDiagnostic> {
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

pub(crate) use crate::error::{redact_manifest_error_text, redact_ytdl_sensitive_text};

/// mpv の `--ytdl-raw-options=key=value,...` を yt-dlp 引数へ展開する。
/// PO Token は `extractor-args=youtube:po_token=<値>` として `--extractor-args <値>` へ写像する。
pub fn expand_ytdl_raw_options(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    for item in split_mpv_list(input) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (key, value) = match item.split_once('=') {
            Some((key, value)) => (key.trim(), unquote_mpv_value(value)),
            None => (item, String::new()),
        };
        if key.is_empty() {
            continue;
        }
        let flag = format!("--{}", key.replace('_', "-"));
        if value.is_empty() {
            args.push(flag);
        } else {
            args.push(flag);
            args.push(value);
        }
    }
    args
}

pub(crate) fn split_mpv_list(input: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut characters = input.chars().peekable();
    while let Some(character) = characters.next() {
        // 引用符内は mpv のキー値リスト解析と同じく終端の引用符まで生の文字列として扱い、
        // Windows パスのバックスラッシュ（UNC の `\\` を含む）やカンマをそのまま保つ（Issue #513）
        if let Some(active) = quote {
            if character == active {
                quote = None;
            } else {
                current.push(character);
            }
            continue;
        }
        if character == '\\' {
            if let Some(escaped) = characters.next_if(|c| matches!(c, ',' | '\\')) {
                current.push(escaped);
            } else {
                current.push(character);
            }
            continue;
        }
        if character == '"' || character == '\'' {
            quote = Some(character);
        } else if character == ',' {
            items.push(std::mem::take(&mut current));
        } else {
            current.push(character);
        }
    }
    items.push(current);
    items
}

fn unquote_mpv_value(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let mut chars = trimmed.chars();
        let first = chars.next().unwrap_or_default();
        let last = trimmed.chars().last().unwrap_or_default();
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            return trimmed[1..trimmed.len() - 1].to_string();
        }
    }
    trimmed.to_string()
}

fn validate_resolved_manifest_urls(manifest: &StreamManifest) -> Result<(), YtbError> {
    validate_stream_manifest_security(manifest)
}

/// 解決済みマニフェストが FFmpeg へ安全に渡せるかを検証する。
/// load-manifest は yt-dlp を介さないため、ここで URL スキームと
/// HTTP ヘッダの制御文字を厳格に拒否する。
pub fn validate_stream_manifest_security(manifest: &StreamManifest) -> Result<(), YtbError> {
    for source in [&manifest.video, &manifest.audio].into_iter().flatten() {
        validate_http_url(&source.url, "ストリーム")?;
        validate_http_headers(&source.headers)?;
    }
    for subtitle in &manifest.subtitles {
        validate_http_url(&subtitle.url, "字幕")?;
        validate_http_headers(&subtitle.headers)?;
    }
    Ok(())
}

fn validate_http_url(url: &str, label: &str) -> Result<(), YtbError> {
    if !is_valid_subtitle_http_url(url) {
        return Err(YtbError::StreamResolution(format!(
            "{label} URL は制御文字を含まない http/https である必要があります"
        )));
    }
    Ok(())
}

fn validate_http_headers(
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<(), YtbError> {
    for (name, value) in headers {
        if name.is_empty()
            || name
                .chars()
                .any(|ch| ch.is_control() || ch == ':' || ch.is_whitespace())
            || value.chars().any(char::is_control)
        {
            return Err(YtbError::StreamResolution(
                "HTTP ヘッダに不正な制御文字または名前があります".to_string(),
            ));
        }
    }
    Ok(())
}

/// yt-dlp `--dump-single-json` の JSON を内部マニフェストへ正規化する。
pub fn parse_stream_manifest(
    json_bytes: &[u8],
    original_url: &str,
    format_expression: &str,
    resolution_args: Vec<String>,
) -> Result<StreamManifest, YtbError> {
    let root: Value = serde_json::from_slice(json_bytes).map_err(|error| {
        YtbError::StreamResolution(format!("yt-dlp JSON を解釈できません: {error}"))
    })?;
    let mut video = None;
    let mut audio = None;
    let root_headers = headers_of(&root);
    if let Some(formats) = root.get("requested_formats").and_then(Value::as_array) {
        for format in formats {
            if video.is_none() && codec_present(format, "vcodec") {
                video = Some(stream_source(format, &root_headers)?);
            }
            if audio.is_none() && codec_present(format, "acodec") {
                audio = Some(stream_source(format, &root_headers)?);
            }
        }
    }
    if video.is_none() && audio.is_none() && root.get("url").and_then(Value::as_str).is_some() {
        let source = stream_source(&root, &BTreeMap::new())?;
        if codec_present(&root, "vcodec") {
            video = Some(source.clone());
        }
        if codec_present(&root, "acodec") {
            audio = Some(source);
        }
    }
    let selected_format_id = root
        .get("format_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            let ids = [
                video.as_ref().map(|source| source.format_id.as_str()),
                audio.as_ref().map(|source| source.format_id.as_str()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            (!ids.is_empty()).then(|| ids.join("+"))
        })
        .unwrap_or_default();
    let expires_at_unix = [video.as_ref(), audio.as_ref()]
        .into_iter()
        .flatten()
        .filter_map(|source| expire_query_value(&source.url))
        .min();
    let subtitles = parse_subtitles(&root);
    let duration_seconds = root.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    let is_live = derive_is_live(
        root.get("is_live").and_then(Value::as_bool),
        root.get("live_status").and_then(Value::as_str),
        duration_seconds,
    );
    let manifest = StreamManifest {
        original_url: original_url.to_string(),
        title: root
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        duration_seconds,
        is_live,
        format_expression: format_expression.to_string(),
        selected_format_id,
        video,
        audio,
        subtitles,
        expires_at_unix,
        resolution_args,
    };
    if !manifest.has_media() {
        return Err(YtbError::StreamResolution(
            "yt-dlp JSON に再生可能な映像または音声 URL がありません".to_string(),
        ));
    }
    Ok(manifest)
}

fn derive_is_live(
    is_live_flag: Option<bool>,
    live_status: Option<&str>,
    duration_seconds: f64,
) -> bool {
    if is_live_flag == Some(true) || live_status == Some("is_live") {
        true
    } else if is_live_flag.is_some() || live_status.is_some() {
        false
    } else {
        duration_seconds <= 0.0
    }
}

fn codec_present(format: &Value, key: &str) -> bool {
    format
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|codec| !codec.is_empty() && codec != "none")
}

fn stream_source(
    format: &Value,
    fallback_headers: &BTreeMap<String, String>,
) -> Result<StreamSource, YtbError> {
    let url = format
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            YtbError::StreamResolution("yt-dlp format に url がありません".to_string())
        })?;
    Ok(StreamSource {
        url: url.to_string(),
        format_id: format
            .get("format_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        protocol: format
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        extension: format
            .get("ext")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        headers: {
            let mut headers = fallback_headers.clone();
            headers.extend(headers_of(format));
            headers
        },
        codec: format
            .get("vcodec")
            .and_then(Value::as_str)
            .filter(|codec| *codec != "none")
            .or_else(|| format.get("acodec").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string(),
        width: format
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        height: format
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        fps: format.get("fps").and_then(Value::as_f64),
    })
}

fn headers_of(value: &Value) -> BTreeMap<String, String> {
    value
        .get("http_headers")
        .and_then(Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .as_str()
                        .map(|value| (name.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_subtitles(root: &Value) -> Vec<SubtitleStream> {
    let fallback_headers = headers_of(root);
    let mut seen = HashSet::<(String, bool)>::new();
    let mut output = Vec::new();
    for (key, automatic) in [("subtitles", false), ("automatic_captions", true)] {
        let Some(languages) = root.get(key).and_then(Value::as_object) else {
            continue;
        };
        // ワークスペースの feature 統合で serde_json/preserve_order が有効化されても
        // ytb-core/prefetch.rs (BTreeMap) と同一の ASCII 辞書順で先勝ち重複排除する。
        let mut sorted_languages: Vec<(&String, &Value)> = languages.iter().collect();
        sorted_languages.sort_by_key(|(a, _)| *a);
        for (language, tracks) in sorted_languages {
            if language.trim().is_empty() || language.chars().any(char::is_control) {
                continue;
            }
            let dedup_key = (language.to_ascii_lowercase(), automatic);
            if seen.contains(&dedup_key) {
                continue;
            }
            let Some(tracks) = tracks.as_array() else {
                continue;
            };
            for track in tracks {
                let Some(url) = track
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                else {
                    continue;
                };
                if automatic && is_auto_translated_caption_url(url) {
                    continue;
                }
                let mut headers = fallback_headers.clone();
                headers.extend(headers_of(track));
                let candidate = SubtitleStream {
                    url: url.to_string(),
                    language: language.clone(),
                    extension: track
                        .get("ext")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    automatic,
                    headers,
                };
                if !is_webvtt_stream(&candidate)
                    || !is_valid_subtitle_http_url(&candidate.url)
                    || !candidate
                        .headers
                        .iter()
                        .all(|(name, value)| is_valid_header(name, value))
                {
                    continue;
                }
                seen.insert(dedup_key);
                output.push(candidate);
                break;
            }
        }
    }
    output.sort_by(|a, b| {
        a.automatic
            .cmp(&b.automatic)
            .then_with(|| {
                subtitle_lang_priority(&a.language).cmp(&subtitle_lang_priority(&b.language))
            })
            .then_with(|| {
                a.language
                    .to_ascii_lowercase()
                    .cmp(&b.language.to_ascii_lowercase())
            })
    });
    output.truncate(MAX_SUBTITLE_TRACKS);
    output
}

fn is_auto_translated_caption_url(url: &str) -> bool {
    let Some((_, query_and_fragment)) = url.split_once('?') else {
        return false;
    };
    let query = query_and_fragment.split('#').next().unwrap_or_default();
    query.split('&').any(|pair| {
        let key = pair.split('=').next().unwrap_or_default();
        key.eq_ignore_ascii_case("tlang")
    })
}

fn expire_query_value(url: &str) -> Option<u64> {
    let query = url.split_once('?')?.1.split('#').next()?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "expire").then(|| value.parse::<u64>().ok())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p3_ytdl_001_raw_options_expand_extractor_args_and_verbose() {
        assert_eq!(
            expand_ytdl_raw_options("extractor-args=youtube:po_token=TOKEN_VALUE"),
            vec![
                "--extractor-args".to_string(),
                "youtube:po_token=TOKEN_VALUE".to_string()
            ]
        );
        assert_eq!(expand_ytdl_raw_options("verbose="), vec!["--verbose"]);
        assert_eq!(
            expand_ytdl_raw_options("cookies=C:\\\\tmp\\\\cookies.txt,extractor-args=youtube:x=1"),
            vec![
                "--cookies",
                "C:\\tmp\\cookies.txt",
                "--extractor-args",
                "youtube:x=1"
            ]
        );
    }

    #[test]
    fn p3_ytdl_002_requested_formats_become_separated_manifest() {
        let json = serde_json::json!({
            "title": "video title",
            "duration": 12.5,
            "format_id": "137+140",
            "http_headers": {"User-Agent": "UA"},
            "requested_formats": [
                {
                    "url": "https://video.example/expire=10?x=1",
                    "format_id": "137",
                    "protocol": "https",
                    "ext": "mp4",
                    "vcodec": "avc1",
                    "acodec": "none",
                    "width": 1920,
                    "height": 1080,
                    "fps": 30.0,
                    "http_headers": {"User-Agent": "UA", "X-Test": "video"}
                },
                {
                    "url": "https://audio.example/?expire=9",
                    "format_id": "140",
                    "protocol": "https",
                    "ext": "m4a",
                    "vcodec": "none",
                    "acodec": "mp4a.40.2",
                    "http_headers": {"User-Agent": "UA", "X-Test": "audio"}
                }
            ],
            "subtitles": {"en": [{"url": "https://caption.example/en.vtt", "ext": "vtt"}]},
            "automatic_captions": {"ja": [{"url": "https://caption.example/ja.vtt", "ext": "vtt"}]}
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=test",
            "bestvideo+bestaudio",
            vec!["--safe".to_string()],
        )
        .unwrap();
        assert_eq!(manifest.title, "video title");
        assert_eq!(manifest.selected_format_id, "137+140");
        assert_eq!(manifest.video.unwrap().height, Some(1080));
        assert_eq!(manifest.audio.unwrap().format_id, "140");
        assert_eq!(manifest.expires_at_unix, Some(9));
        assert_eq!(manifest.subtitles.len(), 2);
        assert!(manifest.subtitles.iter().any(|track| track.automatic));
    }
    #[test]
    fn p3_sec_001_resolution_args_end_options_before_url() {
        let resolver = YtdlResolver::new(YtdlOptions::default());
        let args = resolver.resolution_args("https://youtu.be/-abc", "best");
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(args[separator + 1], "https://youtu.be/-abc");
    }

    /// ytb-core が組み立てる `js-runtimes="deno:<path>"` 要素が、空白・カンマ・バックスラッシュ・
    /// コロンを含む Windows パス（UNC 含む）でも 1 引数のまま `--js-runtimes` へ往復展開されること（Issue #513）。
    #[test]
    fn issue_513_raw_options_round_trip_js_runtimes_windows_paths() {
        let raw = r#"extractor-args=youtube:po_token=web.gvs+TOKEN,js-runtimes="deno:C:\Program Files\a,b\deno dir\deno.exe""#;
        assert_eq!(
            expand_ytdl_raw_options(raw),
            vec![
                "--extractor-args",
                "youtube:po_token=web.gvs+TOKEN",
                "--js-runtimes",
                r"deno:C:\Program Files\a,b\deno dir\deno.exe",
            ]
        );
        assert_eq!(
            expand_ytdl_raw_options(r#"js-runtimes="deno:\\server\share\x\,y\deno.exe""#),
            vec!["--js-runtimes", r"deno:\\server\share\x\,y\deno.exe"]
        );
        assert_eq!(
            expand_ytdl_raw_options(r#"js-runtimes="deno:/opt/deno dir/a,b:c/deno""#),
            vec!["--js-runtimes", "deno:/opt/deno dir/a,b:c/deno"]
        );

        // resolution_args でも 1 引数のまま URL 区切り `--` より前へ並ぶ
        let resolver = YtdlResolver::new(YtdlOptions {
            raw_options: vec![raw.to_string()],
            ..YtdlOptions::default()
        });
        let args = resolver.resolution_args("https://youtu.be/abc", "best");
        let pos = args.iter().position(|a| a == "--js-runtimes").unwrap();
        assert_eq!(
            args[pos + 1],
            r"deno:C:\Program Files\a,b\deno dir\deno.exe"
        );
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        assert!(pos < separator);
    }

    #[test]
    fn p3_sec_002_non_http_stream_manifest_is_rejected() {
        let json = serde_json::json!({
            "title": "bad", "duration": 1.0, "url": "file:///etc/passwd",
            "vcodec": "none", "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=test",
            "best",
            vec![],
        )
        .unwrap();
        assert!(validate_resolved_manifest_urls(&manifest).is_err());
    }

    #[test]
    fn p9_ytdl_001_error_and_warning_lines_become_diagnostics() {
        let diagnostics = extract_ytdl_diagnostics(
            b"WARNING: unable to download\nERROR: [youtube] abc: Private video\nINFO: ignored\n",
        );
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].level, "warn");
        assert_eq!(diagnostics[0].text, "WARNING: unable to download\n");
        assert_eq!(diagnostics[1].level, "error");
        assert_eq!(diagnostics[1].text, "ERROR: [youtube] abc: Private video\n");
    }

    #[test]
    fn p9_sec_ytdl_001_sensitive_query_and_header_values_are_redacted() {
        let redacted = redact_ytdl_sensitive_text(
            "ERROR: https://x.test/v?po_token=SECRET_TOKEN&id=1 Cookie: SESSION=SECRET authorization: Bearer SECRET",
        );
        assert!(!redacted.contains("SECRET_TOKEN"));
        assert!(!redacted.contains("SESSION=SECRET"));
        assert!(!redacted.contains("Bearer SECRET"));
        assert!(redacted.contains("po_token=<redacted>"));
    }

    #[test]
    fn p9_sec_ytdl_002_quoted_dictionary_bearer_and_userinfo_values_are_redacted() {
        let quoted = redact_ytdl_sensitive_text("ERROR: po_token=\"SECRET\" id=1");
        assert_eq!(quoted, "ERROR: po_token=\"<redacted>\" id=1");

        let dictionary =
            redact_ytdl_sensitive_text("WARNING: {'Cookie': 'SID=SECRET; __Secure-1PSID=SECRET'}");
        assert_eq!(dictionary, "WARNING: {'Cookie': '<redacted>'}");

        let authorization =
            redact_ytdl_sensitive_text("ERROR: {\"Authorization\": \"Bearer ya29.SECRET\"}");
        assert_eq!(authorization, "ERROR: {\"Authorization\": \"<redacted>\"}");

        let userinfo =
            redact_ytdl_sensitive_text("ERROR: https://user:SECRET@proxy.example.com:8080/path");
        assert_eq!(
            userinfo,
            "ERROR: https://user:<redacted>@proxy.example.com:8080/path"
        );
    }

    #[test]
    fn p9_sec_ytdl_003_diagnostic_reason_text_is_not_over_redacted() {
        let unauthorized = redact_ytdl_sensitive_text(
            "ERROR: [youtube] abc123: HTTP Error 401: Unauthorized: Private video",
        );
        assert_eq!(
            unauthorized,
            "ERROR: [youtube] abc123: HTTP Error 401: Unauthorized: Private video"
        );
        let po_token_notice =
            redact_ytdl_sensitive_text("WARNING: [youtube] abc123: GVS PO Token: fallback");
        assert_eq!(
            po_token_notice,
            "WARNING: [youtube] abc123: GVS PO Token: fallback"
        );
    }

    #[test]
    fn p9_ytdl_002_auto_translated_captions_with_tlang_are_filtered_out() {
        let json = serde_json::json!({
            "title": "video",
            "duration": 10.0,
            "url": "https://video.example/v.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "subtitles": {
                "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=en&fmt=vtt", "ext": "vtt"}],
                "ja": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja&tlang=ja&fmt=vtt", "ext": "vtt"}]
            },
            "automatic_captions": {
                "en-orig": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&fmt=vtt", "ext": "vtt"}],
                "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&fmt=vtt", "ext": "vtt"}],
                "ab": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang=ab&fmt=vtt", "ext": "vtt"}],
                "zu": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang=zu&fmt=vtt", "ext": "vtt"}]
            }
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=abc",
            "best",
            vec![],
        )
        .unwrap();
        let langs: Vec<(&str, bool)> = manifest
            .subtitles
            .iter()
            .map(|s| (s.language.as_str(), s.automatic))
            .collect();
        assert_eq!(
            langs,
            vec![
                ("ja", false),
                ("en", false),
                ("en", true),
                ("en-orig", true)
            ]
        );
    }

    #[test]
    fn issue_439_parse_subtitles_matches_prefetch_order_and_filtering() {
        let json = serde_json::json!({
            "title": "video",
            "duration": 10.0,
            "url": "https://video.example/v.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "subtitles": {
                "": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=empty&fmt=vtt", "ext": "vtt"}],
                "es\n": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=es&fmt=vtt", "ext": "vtt"}],
                "de": [{"url": "", "ext": "vtt"}],
                "fr": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=fr&fmt=vtt", "ext": "vtt"}],
                "en-US": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=en-US&fmt=vtt", "ext": "vtt"}],
                "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=en&fmt=vtt", "ext": "vtt"}],
                "ja-JP": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja-JP&fmt=vtt", "ext": "vtt"}],
                "ja": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja&tlang=ja&fmt=vtt", "ext": "vtt"}]
            },
            "automatic_captions": {
                "fr": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=fr&fmt=vtt", "ext": "vtt"}],
                "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&fmt=vtt", "ext": "vtt"}],
                "ja": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=ja&fmt=vtt", "ext": "vtt"}],
                "ko": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang=&fmt=vtt", "ext": "vtt"}],
                "zh": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&TLANG=zh&fmt=vtt", "ext": "vtt"}],
                "ru": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang#frag", "ext": "vtt"}]
            }
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=abc",
            "best",
            vec![],
        )
        .unwrap();
        let langs: Vec<(&str, bool)> = manifest
            .subtitles
            .iter()
            .map(|s| (s.language.as_str(), s.automatic))
            .collect();
        assert_eq!(
            langs,
            vec![
                ("ja", false),
                ("ja-JP", false),
                ("en", false),
                ("en-US", false),
                ("fr", false),
                ("ja", true),
                ("en", true),
                ("fr", true),
            ]
        );
        let tracks = crate::subtitle::subtitle_tracks_from_streams(&manifest.subtitles);
        let track_summary: Vec<(u64, &str, bool)> = tracks
            .iter()
            .map(|t| (t.id, t.language.as_str(), t.automatic))
            .collect();
        assert_eq!(
            track_summary,
            vec![
                (1, "ja", false),
                (2, "ja-JP", false),
                (3, "en", false),
                (4, "en-US", false),
                (5, "fr", false),
                (6, "ja", true),
                (7, "en", true),
                (8, "fr", true),
            ]
        );
    }

    #[test]
    fn issue_439_parse_validate_and_tracks_fallback_and_ascii_key_order() {
        // 生の JSON 文字列で "en" を "EN" より先、さらに非 WebVTT の非 HTTP URL・不正ヘッダ・空ホストを混在させる
        let raw_json = r#"{
            "title": "video",
            "duration": 10.0,
            "url": "https://video.example/v.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "subtitles": {
                "live_chat": [
                    {"url": "file:///unused-live-chat.json3", "ext": "json3", "http_headers": {"Bad Header": "x"}}
                ],
                "ja": [
                    {"url": "file:///ja.srv3", "ext": "srv3"},
                    {"url": "https://caption.example/ja-bad-hdr.vtt", "ext": "vtt", "http_headers": {"Bad Header": "x"}},
                    {"url": "https://caption.example/ja-crlf.vtt", "ext": "vtt", "http_headers": {"X-Test": "bad\r\nval"}},
                    {"url": "https://caption.example/ja-ok.vtt", "ext": "vtt", "http_headers": {"User-Agent": "ytb-test"}}
                ],
                "en": [
                    {"url": "https://caption.example/en-lower.vtt", "ext": "vtt"}
                ],
                "EN": [
                    {"url": "https://caption.example/EN-upper.vtt", "ext": "vtt"}
                ],
                "FR": [
                    {"url": "https:///broken-upper.vtt", "ext": "vtt"}
                ],
                "fr": [
                    {"url": "https://caption.example/fr-fallback.vtt", "ext": "vtt"}
                ],
                "de": [
                    {"url": "https:///broken.vtt", "ext": "vtt"},
                    {"url": "file:///de-local.vtt", "ext": "vtt"}
                ]
            }
        }"#;
        let manifest = parse_stream_manifest(
            raw_json.as_bytes(),
            "https://www.youtube.com/watch?v=abc",
            "best",
            vec![],
        )
        .unwrap();
        // parse_subtitles 段階で不正候補が個別除外済みのため loadfile 全体検証が成功する
        validate_resolved_manifest_urls(&manifest)
            .expect("正常な第 2 候補へのフォールバック後に検証通過すること");

        let manifest_summary: Vec<(&str, &str)> = manifest
            .subtitles
            .iter()
            .map(|s| (s.language.as_str(), s.url.as_str()))
            .collect();
        assert_eq!(
            manifest_summary,
            vec![
                ("ja", "https://caption.example/ja-ok.vtt"),
                // ASCII 辞書順（BTreeMap 相当）により "EN" が "en" より先勝ち採用されること
                ("EN", "https://caption.example/EN-upper.vtt"),
                // "FR" が空ホスト URL で全候補失敗した場合は "fr" へフォールバックすること（"de" 除外で ID ずれなし）
                ("fr", "https://caption.example/fr-fallback.vtt"),
            ]
        );

        let tracks = crate::subtitle::subtitle_tracks_from_streams(&manifest.subtitles);
        let summary: Vec<(u64, &str)> =
            tracks.iter().map(|t| (t.id, t.language.as_str())).collect();
        assert_eq!(summary, vec![(1, "ja"), (2, "EN"), (3, "fr")]);

        // 空ホスト URL の動画本体は validate_resolved_manifest_urls で拒否されること
        let bad_host_video = serde_json::json!({
            "title": "bad",
            "duration": 1.0,
            "url": "https:///broken.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a"
        });
        let bad_manifest = parse_stream_manifest(
            serde_json::to_vec(&bad_host_video).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=bad",
            "best",
            vec![],
        )
        .unwrap();
        assert!(validate_resolved_manifest_urls(&bad_manifest).is_err());

        // 128 件を超える字幕言語が JSON に含まれても MAX_SUBTITLE_TRACKS で切り詰められること
        let mut many_subs = serde_json::Map::new();
        for idx in 0..(MAX_SUBTITLE_TRACKS + 10) {
            many_subs.insert(
                format!("lang-{idx:03}"),
                serde_json::json!([{
                    "url": format!("https://caption.example/{idx}.vtt"),
                    "ext": "vtt"
                }]),
            );
        }
        let many_json = serde_json::json!({
            "title": "many",
            "duration": 10.0,
            "url": "https://video.example/v.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "subtitles": many_subs
        });
        let many_manifest = parse_stream_manifest(
            serde_json::to_vec(&many_json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=many",
            "best",
            vec![],
        )
        .unwrap();
        assert_eq!(many_manifest.subtitles.len(), MAX_SUBTITLE_TRACKS);
        assert_eq!(
            many_manifest.subtitles.first().unwrap().language,
            "lang-000"
        );
        assert_eq!(
            many_manifest.subtitles.last().unwrap().language,
            format!("lang-{:03}", MAX_SUBTITLE_TRACKS - 1)
        );
    }

    #[test]
    fn live_01_stream_manifest_derives_is_live_from_ytdlp_metadata() {
        // 1. DVR 窓尺（duration > 0）があっても is_live == true ならライブ扱い
        let dvr_live = serde_json::json!({
            "title": "DVR Live",
            "duration": 7200.0,
            "is_live": true,
            "url": "https://manifest.example/live.m3u8",
            "vcodec": "avc1",
            "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&dvr_live).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=live1",
            "best",
            vec![],
        )
        .unwrap();
        assert!(manifest.is_live);

        // 2. is_live フィールドがなくても live_status == "is_live" ならライブ扱い
        let status_live = serde_json::json!({
            "title": "Status Live",
            "duration": 3600.0,
            "live_status": "is_live",
            "url": "https://manifest.example/live2.m3u8",
            "vcodec": "avc1",
            "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&status_live).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=live2",
            "best",
            vec![],
        )
        .unwrap();
        assert!(manifest.is_live);

        // 3. 明示的に was_live / is_live=false なら duration=0 でも非ライブ
        let was_live = serde_json::json!({
            "title": "Archive",
            "duration": 0.0,
            "is_live": false,
            "live_status": "was_live",
            "url": "https://video.example/vod.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&was_live).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=vod1",
            "best",
            vec![],
        )
        .unwrap();
        assert!(!manifest.is_live);

        // 4. 両者未指定時は duration_seconds <= 0.0 へフォールバック
        let fallback_live = serde_json::json!({
            "title": "Unknown Duration",
            "url": "https://manifest.example/live3.m3u8",
            "vcodec": "avc1",
            "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&fallback_live).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=live3",
            "best",
            vec![],
        )
        .unwrap();
        assert!(manifest.is_live);
    }

    #[test]
    fn cancel_token_wakes_waiters_immediately_and_supports_external_atomic() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());
        assert!(!token.wait_timeout(Duration::from_millis(15)));

        let trigger = token.clone();
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            trigger.cancel();
        });
        assert!(token.wait_timeout(Duration::from_secs(2)));
        assert!(token.is_cancelled());
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "CancelToken::cancel() で Condvar 待機が即起床すること"
        );
        handle.join().unwrap();

        // 既にキャンセル済みなら wait_cancelled は即座に戻る
        token.wait_cancelled();

        // 外部 Arc<AtomicBool> ラップ時も cancel 反映を検知して起床できる
        let external = Arc::new(AtomicBool::new(false));
        let wrapped = CancelToken::from_atomic(Arc::clone(&external));
        let ext_trigger = Arc::clone(&external);
        let ext_handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            ext_trigger.store(true, Ordering::Release);
        });
        assert!(wrapped.wait_timeout(Duration::from_secs(2)));
        assert!(wrapped.is_cancelled());
        assert!(Arc::ptr_eq(&wrapped.as_atomic(), &external));
        ext_handle.join().unwrap();
    }

    #[test]
    fn ytdl_resolver_pre_cancelled_token_returns_before_spawning() {
        let token = CancelToken::new();
        token.cancel();
        let resolver = YtdlResolver::with_cancel_token(
            YtdlOptions {
                enabled: true,
                executable: "nonexistent-yt-dlp-binary-for-cancel-test".to_string(),
                ..YtdlOptions::default()
            },
            token,
        );
        let err = resolver
            .resolve("https://www.youtube.com/watch?v=test", "best")
            .unwrap_err();
        assert!(
            err.to_string().contains("キャンセル"),
            "事前キャンセル時はプロセス起動せずキャンセルエラーになること: {err}"
        );
    }

    #[test]
    fn wait_for_child_exit_completes_with_wait_and_cancels_promptly() {
        // 1. キャンセルなし経路（child.wait() 直接待機）
        #[cfg(windows)]
        let mut quick_child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("quick child spawn");
        #[cfg(not(windows))]
        let mut quick_child = Command::new("true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("quick child spawn");
        let open_pipes = AtomicUsize::new(0);
        let status = wait_for_child_exit(&mut quick_child, &open_pipes, None).expect("child wait");
        assert!(status.success());

        // 2. CancelToken 経路での即座のキャンセル・プロセス終了
        #[cfg(windows)]
        let mut slow_child = Command::new("ping")
            .args(["-n", "10", "127.0.0.1"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("slow child spawn");
        #[cfg(not(windows))]
        let mut slow_child = Command::new("sleep")
            .arg("10")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("slow child spawn");
        let token = CancelToken::new();
        let cancel_trigger = token.clone();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel_trigger.cancel();
        });
        let started = Instant::now();
        let slow_open_pipes = AtomicUsize::new(2);
        let err = wait_for_child_exit(&mut slow_child, &slow_open_pipes, Some(&token)).unwrap_err();
        cancel_thread.join().unwrap();
        assert!(err.to_string().contains("キャンセル"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "CancelToken で長時間プロセスが即座に打ち切られること"
        );
    }

    #[cfg(windows)]
    fn write_test_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        let path = dir.join(format!("{name}.cmd"));
        std::fs::write(&path, format!("@echo off\r\n{body}\r\n")).expect("write cmd script");
        path
    }

    #[cfg(unix)]
    fn write_test_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(format!("{name}.sh"));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write sh script");
        let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    #[test]
    fn pm06_resolve_times_out_and_terminates_hanging_child() {
        assert_eq!(DEFAULT_YTDL_TIMEOUT, Duration::from_secs(30));
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(windows)]
        let script = write_test_script(dir.path(), "hang", "ping -n 30 127.0.0.1 >nul");
        #[cfg(unix)]
        let script = write_test_script(dir.path(), "hang", "sleep 30");

        let resolver = YtdlResolver::with_limits_for_test(
            YtdlOptions {
                enabled: true,
                executable: script.to_string_lossy().into_owned(),
                ..YtdlOptions::default()
            },
            YtdlExecLimits {
                timeout: Duration::from_millis(300),
                ..YtdlExecLimits::default()
            },
        );
        let started = Instant::now();
        let err = resolver
            .resolve("https://www.youtube.com/watch?v=timeout", "best")
            .unwrap_err();
        assert!(
            err.to_string().contains("タイムアウト"),
            "タイムアウト時は専用エラーを返すこと: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "タイムアウト後に長時間プロセスを終了させること: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn pm06_resolve_rejects_oversized_stdout_without_unbounded_alloc() {
        assert_eq!(DEFAULT_MAX_YTDL_STDOUT_BYTES, 16 * 1024 * 1024);
        assert_eq!(DEFAULT_MAX_YTDL_STDERR_BYTES, 1024 * 1024);
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(windows)]
        let script = write_test_script(
            dir.path(),
            "oversize",
            "for /L %%i in (1,1,2000) do echo 0123456789012345678901234567890123456789012345678901234567890123456789",
        );
        #[cfg(unix)]
        let script = write_test_script(
            dir.path(),
            "oversize",
            "i=0; while [ $i -lt 2000 ]; do echo 0123456789012345678901234567890123456789012345678901234567890123456789; i=$((i+1)); done",
        );

        let resolver = YtdlResolver::with_limits_for_test(
            YtdlOptions {
                enabled: true,
                executable: script.to_string_lossy().into_owned(),
                ..YtdlOptions::default()
            },
            YtdlExecLimits {
                timeout: Duration::from_secs(10),
                max_stdout_bytes: 32 * 1024,
                ..YtdlExecLimits::default()
            },
        );
        let err = resolver
            .resolve("https://www.youtube.com/watch?v=oversize", "best")
            .unwrap_err();
        assert!(
            err.to_string().contains("上限サイズ"),
            "stdout 上限超過時は上限エラーで拒否すること: {err}"
        );
    }

    #[cfg(windows)]
    fn is_windows_pid_alive(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, STILL_ACTIVE,
        };
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        // SAFETY: 対象 PID の終了確認のみを最小権限で問い合わせる。
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            // SAFETY: 直前の Win32 API エラーコード取得のみで副作用はない。
            let err = unsafe { GetLastError() };
            if err == ERROR_INVALID_PARAMETER {
                return false;
            }
            panic!("OpenProcess(pid={pid}) が想定外エラーで失敗しました: win32_error={err}");
        }
        let mut exit_code: u32 = 0;
        // SAFETY: `handle` は有効なプロセスハンドル、`&mut exit_code` は有効な書き込み先。
        let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
        // SAFETY: `handle` は直前の `OpenProcess` で取得したローカル所有ハンドルで 1 回だけ閉じる。
        unsafe {
            CloseHandle(handle);
        }
        ok != 0 && exit_code == STILL_ACTIVE as u32
    }

    #[cfg(windows)]
    struct WindowsKillProcessOnDrop(u32);

    #[cfg(windows)]
    impl Drop for WindowsKillProcessOnDrop {
        fn drop(&mut self) {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::{
                OpenProcess, TerminateProcess, PROCESS_TERMINATE,
            };

            if !is_windows_pid_alive(self.0) {
                return;
            }
            // SAFETY: テスト失敗時に残留したテスト用孫プロセスのみを終了させる後片付け。
            let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, self.0) };
            if !handle.is_null() {
                // SAFETY: `handle` は直前の `OpenProcess` で取得した有効なローカル所有ハンドル。
                unsafe {
                    let _ = TerminateProcess(handle, 1);
                    CloseHandle(handle);
                }
            }
        }
    }

    #[cfg(unix)]
    struct UnixKillGroupOnDrop(u32);

    #[cfg(unix)]
    impl Drop for UnixKillGroupOnDrop {
        fn drop(&mut self) {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", self.0)])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    #[cfg(unix)]
    fn is_unix_pid_alive(pid: u32) -> bool {
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !alive {
            return false;
        }
        // Linux/macOS で回収待ちゾンビ（Z）を生存と誤判定しないように状態を確認する。
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        match output {
            Ok(out) if out.status.success() => {
                let stat = String::from_utf8_lossy(&out.stdout);
                let trimmed = stat.trim();
                !trimmed.is_empty() && !trimmed.starts_with('Z')
            }
            _ => true,
        }
    }

    #[test]
    fn pm06_resolve_does_not_hang_when_grandchild_holds_stdout_pipe() {
        #[cfg(windows)]
        if let Some(pid_file) = std::env::var_os("YTB_PM06_GRANDCHILD_PID_FILE") {
            // 親側 Job Object による孫プロセス終了を検証するため、ここでは意図的に wait せず
            // stdout パイプを保持させたまま即座に終了する。
            #[allow(clippy::zombie_processes)]
            let grandchild = Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn grandchild ping");
            let pid_path = std::path::PathBuf::from(pid_file);
            let tmp_path = pid_path.with_extension("pid.tmp");
            std::fs::write(&tmp_path, grandchild.id().to_string()).expect("write tmp pid");
            std::fs::rename(&tmp_path, &pid_path).expect("rename pid");
            return;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(windows)]
        let pid_path = dir.path().join("grandchild.pid");
        #[cfg(windows)]
        let script = {
            let exe = std::env::current_exe().expect("current_exe");
            // PowerShell 起動遅延や CI 負荷でタイムアウト判定がぶれないよう、テスト実行体経由で
            // stdout パイプを継承した孫プロセスを起動し、PID 書き出し完了後に親を終了させる。
            let exe_cmd = exe.to_string_lossy().replace('%', "%%");
            let pid_cmd = pid_path.to_string_lossy().replace('%', "%%");
            write_test_script(
                dir.path(),
                "grandchild",
                &format!(
                    "set \"YTB_PM06_GRANDCHILD_PID_FILE={pid_cmd}\"\r\n\
                     \"{exe_cmd}\" --exact ytdl::tests::pm06_resolve_does_not_hang_when_grandchild_holds_stdout_pipe --nocapture\r\n\
                     exit /b 0"
                ),
            )
        };
        #[cfg(unix)]
        let script = write_test_script(dir.path(), "grandchild", "sleep 30 &\nexit 0");

        let resolver = YtdlResolver::with_limits_for_test(
            YtdlOptions {
                enabled: true,
                executable: script.to_string_lossy().into_owned(),
                ..YtdlOptions::default()
            },
            YtdlExecLimits {
                timeout: Duration::from_secs(10),
                pipe_join_timeout: Duration::from_millis(300),
                ..YtdlExecLimits::default()
            },
        );
        let started = Instant::now();
        let err = resolver
            .resolve("https://www.youtube.com/watch?v=grandchild", "best")
            .unwrap_err();
        assert!(
            err.to_string().contains("タイムアウト"),
            "孫プロセスが stdout を保持しても有界タイムアウトで打ち切ること: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "孫プロセスによるハングを起こさないこと: {:?}",
            started.elapsed()
        );
        #[cfg(windows)]
        {
            let grandchild_pid: u32 = std::fs::read_to_string(&pid_path)
                .expect("孫プロセス PID ファイルが作成されていること")
                .trim()
                .parse()
                .expect("孫プロセス PID を数値解析できること");
            let _cleanup = WindowsKillProcessOnDrop(grandchild_pid);
            let exit_deadline = Instant::now() + Duration::from_secs(5);
            while is_windows_pid_alive(grandchild_pid) {
                assert!(
                    Instant::now() < exit_deadline,
                    "タイムアウト終了後に孫プロセスが生存したままです: pid={grandchild_pid}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn pm06_unix_terminate_kills_process_group_and_keeps_caller_alive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_path = dir.path().join("grandchild.pid");
        let script = write_test_script(
            dir.path(),
            "pg_grandchild",
            "sleep 30 </dev/null >/dev/null 2>&1 &\nprintf '%s\\n' \"$!\" > \"$1.tmp\"\nmv \"$1.tmp\" \"$1\"\nsleep 30",
        );

        let mut command = Command::new(&script);
        command
            .arg(&pid_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_child_command(&mut command);

        let mut tree_guard = ChildProcessTreeGuard::prepare();
        let mut child = command.spawn().expect("spawn pg_grandchild");
        let _cleanup = UnixKillGroupOnDrop(child.id());
        tree_guard.attach(&child);

        let read_deadline = Instant::now() + Duration::from_secs(5);
        let grandchild_pid: u32 = loop {
            if let Ok(content) = std::fs::read_to_string(&pid_path) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    break trimmed.parse().expect("parse grandchild pid");
                }
            }
            if let Some(status) = child.try_wait().expect("try_wait child") {
                panic!("子プロセスが孫 PID 書き出し前に終了しました: {status}");
            }
            assert!(
                Instant::now() < read_deadline,
                "孫プロセスの PID ファイルが 5 秒以内に作成されませんでした"
            );
            std::thread::sleep(Duration::from_millis(20));
        };

        assert!(
            is_unix_pid_alive(grandchild_pid),
            "terminate 前に孫プロセスが生存していること: pid={grandchild_pid}"
        );

        // `kill -KILL -- -<pgid>` により対象プロセスグループのみ終了し、呼び出し元プロセスは生存すること。
        tree_guard.terminate(&mut child);

        let exit_status = child
            .try_wait()
            .expect("try_wait after terminate")
            .expect("terminate 後に子プロセスが回収済みであること");
        assert!(
            !exit_status.success(),
            "SIGKILL で終了した子プロセスが成功扱いにならないこと: {exit_status}"
        );

        let kill_deadline = Instant::now() + Duration::from_secs(5);
        while is_unix_pid_alive(grandchild_pid) {
            assert!(
                Instant::now() < kill_deadline,
                "terminate 後に孫プロセスが生存したままです: pid={grandchild_pid}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // 呼び出し元（本テストプロセス）が生存してここまで到達していることを確認する。
        assert!(
            is_unix_pid_alive(std::process::id()),
            "呼び出し元プロセスが生存していること"
        );
    }
}
