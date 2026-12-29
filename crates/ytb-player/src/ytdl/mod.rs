//! yt-dlp によるストリーム解決・プロセスツリー制御・マニフェスト検証。
//!
//! 兄弟モジュール間は非循環 DAG（process と manifest は独立リーフ、
//! mod.rs から利用・再エクスポートする）とする。

mod manifest;
mod process;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::error::YtbError;
use crate::model::StreamManifest;

pub(crate) use crate::error::redact_manifest_error_text;
// 既存の `crate::ytdl::*` の `pub(crate)` 再エクスポート面を維持する。
#[allow(unused_imports)]
pub(crate) use crate::error::redact_ytdl_sensitive_text;
#[allow(unused_imports)]
pub(crate) use manifest::split_mpv_list;
use manifest::validate_resolved_manifest_urls;
pub use manifest::{
    expand_ytdl_raw_options, parse_stream_manifest, validate_stream_manifest_security,
};
use process::{
    collect_pipe_output, configure_child_command, extract_ytdl_diagnostics, spawn_pipe_reader,
    wait_for_child_exit_with_limits, ChildProcessTreeGuard, YtdlExecLimits,
};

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
    #[cfg(test)]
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
                #[cfg(test)]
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
                #[cfg(test)]
                external_flag: true,
                wait_lock: Mutex::new(0),
                wait_cv: Condvar::new(),
            }),
        }
    }

    /// キャンセル状態を設定し、待機中スレッドを即座に起床させる。
    #[cfg(test)]
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        self.notify_state_change();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn as_atomic(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner.cancelled)
    }

    /// キャンセルされるまで `Condvar` で待機する。
    #[cfg(test)]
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
    #[cfg(test)]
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

    pub(super) fn epoch(&self) -> u64 {
        *crate::sync::lock_or_recover(&self.inner.wait_lock)
    }

    pub(super) fn notify_state_change(&self) {
        let mut epoch = crate::sync::lock_or_recover(&self.inner.wait_lock);
        *epoch = epoch.wrapping_add(1);
        self.inner.wait_cv.notify_all();
    }

    pub(super) fn wait_for_change_or_timeout(&self, observed_epoch: u64, timeout: Duration) {
        let epoch = crate::sync::lock_or_recover(&self.inner.wait_lock);
        if *epoch != observed_epoch || self.is_cancelled() {
            return;
        }
        let _ = crate::sync::wait_timeout_or_recover(&self.inner.wait_cv, epoch, timeout);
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
