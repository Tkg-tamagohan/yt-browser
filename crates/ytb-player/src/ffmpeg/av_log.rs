//! FFmpeg `av_log` の安全な Rust `tracing` 転送基盤。
//!
//! - `va_list` 整形は C shim（`av_log_shim.c`）へ閉じ込め、ABI 差を回避する。
//! - コールバック内では再入ガード・`catch_unwind`・ロックフリー固定窓レート制限・
//!   有界チャネル（`sync_channel(64)`）の `try_send` のみを行い、`tracing` の同期書込や
//!   ブロッキング処理を決して呼ばない。
//! - 秘匿情報マスクと制御文字正規化・`tracing` 出力は専用ワーカースレッドで行う。

use std::cell::Cell;
use std::ffi::c_char;
use std::ffi::c_int;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{mpsc, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ffmpeg_next as ffmpeg;

use crate::error::redact_manifest_error_text;

const AV_LOG_CHANNEL_CAPACITY: usize = 64;
const AV_LOG_RATE_LIMIT_PER_WINDOW: u32 = 20;
const AV_LOG_RATE_WINDOW: Duration = Duration::from_secs(1);
const AV_LOG_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const AV_LOG_ENV_VAR: &str = "YTB_FFMPEG_LOG_LEVEL";
const AV_LOG_TRACING_TARGET: &str = "ytb_player::ffmpeg::av_log";

extern "C" {
    fn ytb_av_log_install_callback();
    fn ytb_av_log_restore_default_callback();
    #[cfg(test)]
    fn ytb_av_log_test_format_va(level: c_int, fmt: *const c_char, ...);
}

static AV_LOG_ENABLED: AtomicBool = AtomicBool::new(false);
static AV_LOG_THRESHOLD: AtomicI32 = AtomicI32::new(ffmpeg::ffi::AV_LOG_WARNING);
static ACTIVE_SENDER: RwLock<Option<mpsc::SyncSender<AvLogEvent>>> = RwLock::new(None);
static ACTIVE_RATE_LIMITER: WindowRateLimiter = WindowRateLimiter::new(
    AV_LOG_RATE_LIMIT_PER_WINDOW,
    AV_LOG_RATE_WINDOW.as_millis() as u64,
);
static DROPPED_CHANNEL_FULL: AtomicU64 = AtomicU64::new(0);
static MONOTONIC_ORIGIN: OnceLock<Instant> = OnceLock::new();

thread_local! {
    static IN_AV_LOG_CALLBACK: Cell<bool> = const { Cell::new(false) };
}

/// `YTB_FFMPEG_LOG_LEVEL` の解決結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FfmpegLogLevel {
    av_level: i32,
    tracing_directive: &'static str,
}

impl FfmpegLogLevel {
    /// 既定の警告レベル（`AV_LOG_WARNING`）。
    pub const WARNING: Self = Self {
        av_level: ffmpeg::ffi::AV_LOG_WARNING,
        tracing_directive: "warn",
    };

    /// `av_log` の生閾値（`AV_LOG_*`）。
    pub const fn av_level(self) -> i32 {
        self.av_level
    }

    /// `tracing_subscriber::EnvFilter` へ付与するレベル指定文字列。
    pub const fn tracing_directive(self) -> &'static str {
        self.tracing_directive
    }
}

/// 環境変数 `YTB_FFMPEG_LOG_LEVEL` から転送閾値を解決する。
/// 未指定・不正値は `warning`（`AV_LOG_WARNING`）へフォールバックする。
/// `trace` は `tracing` の `release_max_level_debug` 制約に合わせて `debug` を上限とする。
pub fn ffmpeg_log_level_from_env() -> FfmpegLogLevel {
    match std::env::var(AV_LOG_ENV_VAR) {
        Ok(raw) => parse_ffmpeg_log_level(&raw),
        Err(_) => FfmpegLogLevel::WARNING,
    }
}

fn parse_ffmpeg_log_level(raw: &str) -> FfmpegLogLevel {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "quiet" | "off" => FfmpegLogLevel {
            av_level: ffmpeg::ffi::AV_LOG_QUIET,
            tracing_directive: "off",
        },
        "panic" => FfmpegLogLevel {
            av_level: ffmpeg::ffi::AV_LOG_PANIC,
            tracing_directive: "error",
        },
        "fatal" => FfmpegLogLevel {
            av_level: ffmpeg::ffi::AV_LOG_FATAL,
            tracing_directive: "error",
        },
        "error" => FfmpegLogLevel {
            av_level: ffmpeg::ffi::AV_LOG_ERROR,
            tracing_directive: "error",
        },
        "warning" | "warn" => FfmpegLogLevel::WARNING,
        "info" => FfmpegLogLevel {
            av_level: ffmpeg::ffi::AV_LOG_INFO,
            tracing_directive: "info",
        },
        "verbose" => FfmpegLogLevel {
            av_level: ffmpeg::ffi::AV_LOG_VERBOSE,
            tracing_directive: "debug",
        },
        "debug" | "trace" => FfmpegLogLevel {
            av_level: ffmpeg::ffi::AV_LOG_DEBUG,
            tracing_directive: "debug",
        },
        _ => FfmpegLogLevel::WARNING,
    }
}

fn should_emit_level(level: i32, threshold: i32) -> bool {
    if level < 0 || threshold < 0 {
        return false;
    }
    (level & 0xff) <= threshold
}

struct ReentryGuard;

impl ReentryGuard {
    fn enter() -> Option<Self> {
        IN_AV_LOG_CALLBACK
            .try_with(|flag| if flag.replace(true) { None } else { Some(Self) })
            .ok()
            .flatten()
    }
}

impl Drop for ReentryGuard {
    fn drop(&mut self) {
        let _ = IN_AV_LOG_CALLBACK.try_with(|flag| flag.set(false));
    }
}

/// 1 秒固定窓を単一 `AtomicU64`（上位 32bit: window_id、下位 32bit: 件数）で管理する
/// ロックフリーのレートリミッタ。
struct WindowRateLimiter {
    limit: u32,
    window_ms: u64,
    state: AtomicU64,
    suppressed: AtomicU64,
}

impl WindowRateLimiter {
    const fn new(limit: u32, window_ms: u64) -> Self {
        Self {
            limit,
            window_ms,
            state: AtomicU64::new(0),
            suppressed: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.state.store(0, Ordering::Release);
        self.suppressed.store(0, Ordering::Release);
    }

    fn allow_at(&self, elapsed_ms: u64) -> bool {
        let window_id = (elapsed_ms / self.window_ms.max(1)) as u32;
        for _ in 0..16 {
            let current = self.state.load(Ordering::Relaxed);
            let cur_window = (current >> 32) as u32;
            let cur_count = current as u32;
            let is_newer_window =
                window_id != cur_window && window_id.wrapping_sub(cur_window) < (1_u32 << 31);
            let next = if is_newer_window {
                if self.limit == 0 {
                    self.suppressed.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
                (u64::from(window_id) << 32) | 1
            } else if cur_count < self.limit {
                (u64::from(cur_window) << 32) | u64::from(cur_count + 1)
            } else {
                self.suppressed.fetch_add(1, Ordering::Relaxed);
                return false;
            };
            if self
                .state
                .compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return true;
            }
        }
        self.suppressed.fetch_add(1, Ordering::Relaxed);
        false
    }

    fn allow_now(&self) -> bool {
        let origin = MONOTONIC_ORIGIN.get_or_init(Instant::now);
        self.allow_at(origin.elapsed().as_millis() as u64)
    }

    fn take_suppressed(&self) -> u64 {
        self.suppressed.swap(0, Ordering::AcqRel)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AvLogEvent {
    level: i32,
    bytes: Vec<u8>,
    truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MappedLevel {
    Error,
    Warn,
    Info,
    Debug,
}

fn map_av_level_to_tracing(level: i32) -> MappedLevel {
    let masked = level & 0xff;
    if masked <= ffmpeg::ffi::AV_LOG_ERROR {
        MappedLevel::Error
    } else if masked <= ffmpeg::ffi::AV_LOG_WARNING {
        MappedLevel::Warn
    } else if masked <= ffmpeg::ffi::AV_LOG_INFO {
        MappedLevel::Info
    } else {
        MappedLevel::Debug
    }
}

fn sanitize_av_log_message(bytes: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(bytes);
    redact_manifest_error_text(&lossy)
}

fn emit_tracing_event(level: i32, truncated: bool, message: &str) {
    let masked_level = level & 0xff;
    match map_av_level_to_tracing(level) {
        MappedLevel::Error => tracing::error!(
            target: AV_LOG_TRACING_TARGET,
            av_level = masked_level,
            truncated,
            "{message}"
        ),
        MappedLevel::Warn => tracing::warn!(
            target: AV_LOG_TRACING_TARGET,
            av_level = masked_level,
            truncated,
            "{message}"
        ),
        MappedLevel::Info => tracing::info!(
            target: AV_LOG_TRACING_TARGET,
            av_level = masked_level,
            truncated,
            "{message}"
        ),
        MappedLevel::Debug => tracing::debug!(
            target: AV_LOG_TRACING_TARGET,
            av_level = masked_level,
            truncated,
            "{message}"
        ),
    }
}

fn emit_suppressed_summary_if_any(suppressed: u64, dropped_full: u64) {
    if suppressed == 0 && dropped_full == 0 {
        return;
    }
    tracing::warn!(
        target: AV_LOG_TRACING_TARGET,
        suppressed,
        dropped_full,
        "ffmpeg av_log のレート制限・チャネル満杯により出力を抑制しました"
    );
}

struct DoneSignal(Option<mpsc::Sender<()>>);

impl Drop for DoneSignal {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

fn run_worker_loop<FEvent, FSummary>(
    rx: mpsc::Receiver<AvLogEvent>,
    done_tx: mpsc::Sender<()>,
    mut on_event: FEvent,
    mut on_summary: FSummary,
) where
    FEvent: FnMut(i32, bool, String),
    FSummary: FnMut(u64, u64),
{
    let _done_signal = DoneSignal(Some(done_tx));
    let mut last_summary = Instant::now();
    loop {
        match rx.recv_timeout(AV_LOG_RATE_WINDOW) {
            Ok(event) => {
                let sanitized = sanitize_av_log_message(&event.bytes);
                if !sanitized.is_empty() {
                    on_event(event.level, event.truncated, sanitized);
                }
                if last_summary.elapsed() >= AV_LOG_RATE_WINDOW {
                    let suppressed = ACTIVE_RATE_LIMITER.take_suppressed();
                    let dropped = DROPPED_CHANNEL_FULL.swap(0, Ordering::AcqRel);
                    on_summary(suppressed, dropped);
                    last_summary = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let suppressed = ACTIVE_RATE_LIMITER.take_suppressed();
                let dropped = DROPPED_CHANNEL_FULL.swap(0, Ordering::AcqRel);
                on_summary(suppressed, dropped);
                last_summary = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let suppressed = ACTIVE_RATE_LIMITER.take_suppressed();
                let dropped = DROPPED_CHANNEL_FULL.swap(0, Ordering::AcqRel);
                on_summary(suppressed, dropped);
                break;
            }
        }
    }
}

/// FFmpeg `av_log` 転送ワーカの生存期間を管理する RAII ガード。
/// 破棄時に新規コールバックを遮断し、既定コールバックへ戻したうえで送信端破棄・有限時間 join でドレインする。
/// ワーカ起動失敗時は平文 stderr 漏えいを防ぐため `av_log` 出力を抑止し、破棄（または `shutdown`）時に元のコールバックとログレベルへ復元する。
pub struct AvLogGuard {
    active: bool,
    prev_level: i32,
    join_timeout: Duration,
    done_rx: Option<mpsc::Receiver<()>>,
    worker: Option<JoinHandle<()>>,
}

impl AvLogGuard {
    /// 転送を明示的に停止して残余ログをドレインする（`Drop` からも同じ処理が呼ばれる）。
    pub fn shutdown(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        AV_LOG_ENABLED.store(false, Ordering::SeqCst);
        // SAFETY: `ytb_av_log_restore_default_callback` は引数を取らず
        // FFmpeg 標準の `av_log_default_callback` を再登録するだけの C shim 関数。
        unsafe {
            ytb_av_log_restore_default_callback();
        }
        // SAFETY: `self.prev_level` は登録直前に `av_log_get_level()` から取得した値。
        unsafe {
            ffmpeg::ffi::av_log_set_level(self.prev_level);
        }
        {
            let mut sender = ACTIVE_SENDER
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = sender.take();
        }
        if let Some(done_rx) = self.done_rx.take() {
            let finished = matches!(
                done_rx.recv_timeout(self.join_timeout),
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected)
            );
            if finished {
                if let Some(handle) = self.worker.take() {
                    let _ = handle.join();
                }
            } else {
                // 有限時間で終了しない場合はデタッチしてプロセス終了経路のハングを防ぐ。
                let _ = self.worker.take();
            }
        }
    }
}

impl Drop for AvLogGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn install_with_handlers<FEvent, FSummary>(
    level: FfmpegLogLevel,
    join_timeout: Duration,
    on_event: FEvent,
    on_summary: FSummary,
) -> AvLogGuard
where
    FEvent: FnMut(i32, bool, String) + Send + 'static,
    FSummary: FnMut(u64, u64) + Send + 'static,
{
    if level.av_level == ffmpeg::ffi::AV_LOG_QUIET {
        return suppress_av_log_fail_closed(join_timeout, None);
    }
    let _ = MONOTONIC_ORIGIN.get_or_init(Instant::now);
    let (tx, rx) = mpsc::sync_channel(AV_LOG_CHANNEL_CAPACITY);
    let (done_tx, done_rx) = mpsc::channel();
    let spawn_result = thread::Builder::new()
        .name("ytb-av-log".to_string())
        .spawn(move || run_worker_loop(rx, done_tx, on_event, on_summary));
    finalize_install(level, join_timeout, tx, done_rx, spawn_result)
}

fn suppress_av_log_fail_closed(
    join_timeout: Duration,
    spawn_err: Option<&std::io::Error>,
) -> AvLogGuard {
    // ワーカ起動に失敗した場合や AV_LOG_QUIET 指定時も FFmpeg 既定コールバックを使わず、
    // 署名付き URL 等の平文 stderr 漏えいを防ぐためフェイルクローズで抑止する。
    AV_LOG_ENABLED.store(false, Ordering::SeqCst);
    AV_LOG_THRESHOLD.store(ffmpeg::ffi::AV_LOG_QUIET, Ordering::Release);
    {
        let mut sender = ACTIVE_SENDER
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = sender.take();
    }
    // SAFETY: `AV_LOG_ENABLED` を false にしてから C shim トランポリンを先に登録し、
    // 既定コールバック（stderr 出力）を AV_LOG_QUIET や負値を含む全レベルで即座に遮断する。
    unsafe {
        ytb_av_log_install_callback();
    }
    // SAFETY: `av_log_get_level` / `av_log_set_level` はスカラー整数を読み書きする FFmpeg API。
    let prev_level = unsafe {
        let prev = ffmpeg::ffi::av_log_get_level();
        ffmpeg::ffi::av_log_set_level(ffmpeg::ffi::AV_LOG_QUIET);
        prev
    };
    if let Some(err) = spawn_err {
        // `ytb_player::ffmpeg::av_log` は `YTB_FFMPEG_LOG_LEVEL=error/quiet` で抑止されるため、
        // 基盤側の起動失敗通知は親ターゲット `ytb_player::ffmpeg` へ出す。
        tracing::warn!(
            target: "ytb_player::ffmpeg",
            error = %err,
            "ffmpeg av_log 転送ワーカの起動に失敗したため、平文漏えい防止のため av_log 出力を抑止します"
        );
    }
    AvLogGuard {
        active: true,
        prev_level,
        join_timeout,
        done_rx: None,
        worker: None,
    }
}

fn finalize_install(
    level: FfmpegLogLevel,
    join_timeout: Duration,
    tx: mpsc::SyncSender<AvLogEvent>,
    done_rx: mpsc::Receiver<()>,
    spawn_result: std::io::Result<JoinHandle<()>>,
) -> AvLogGuard {
    let worker = match spawn_result {
        Ok(handle) => handle,
        Err(err) => {
            drop(tx);
            drop(done_rx);
            return suppress_av_log_fail_closed(join_timeout, Some(&err));
        }
    };

    ACTIVE_RATE_LIMITER.reset();
    DROPPED_CHANNEL_FULL.store(0, Ordering::Release);
    AV_LOG_THRESHOLD.store(level.av_level, Ordering::Release);
    {
        let mut sender = ACTIVE_SENDER
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *sender = Some(tx);
    }

    // SAFETY: `av_log_get_level` / `av_log_set_level` はスカラー整数を読み書きする FFmpeg API。
    let prev_level = unsafe {
        let prev = ffmpeg::ffi::av_log_get_level();
        ffmpeg::ffi::av_log_set_level(level.av_level);
        prev
    };
    AV_LOG_ENABLED.store(true, Ordering::Release);
    // SAFETY: `ACTIVE_SENDER` と閾値・有効フラグの準備完了後に C shim トランポリンを登録する。
    unsafe {
        ytb_av_log_install_callback();
    }

    AvLogGuard {
        active: true,
        prev_level,
        join_timeout,
        done_rx: Some(done_rx),
        worker: Some(worker),
    }
}

/// FFmpeg `av_log` を `tracing` の `ytb_player::ffmpeg::av_log` ターゲットへ接続する。
/// 返された `AvLogGuard` はプロセス終了前（`std::process::exit` の前）まで保持すること。
pub fn install_av_log_bridge(level: FfmpegLogLevel) -> AvLogGuard {
    install_with_handlers(
        level,
        AV_LOG_JOIN_TIMEOUT,
        |av_level, truncated, message| emit_tracing_event(av_level, truncated, &message),
        emit_suppressed_summary_if_any,
    )
}

/// C shim から呼ばれる高速レベルフィルタ。
#[no_mangle]
pub extern "C" fn ytb_av_log_filter_level(level: c_int) -> c_int {
    if !AV_LOG_ENABLED.load(Ordering::Acquire) {
        return 0;
    }
    if IN_AV_LOG_CALLBACK.try_with(Cell::get).unwrap_or(true) {
        return 0;
    }
    if should_emit_level(level, AV_LOG_THRESHOLD.load(Ordering::Relaxed)) {
        1
    } else {
        0
    }
}

/// C shim が整形済み 1 行を Rust 側へ引き渡すエントリポイント。
///
/// # Safety
///
/// `buf` が非 null かつ `len > 0` の場合、`buf` は少なくとも `len` バイト分の
/// 読み取り可能な連続メモリ領域をこの呼び出しの間だけ指していること。
#[no_mangle]
pub unsafe extern "C" fn ytb_av_log_receive_line(
    level: c_int,
    buf: *const c_char,
    len: usize,
    truncated: c_int,
) {
    if !AV_LOG_ENABLED.load(Ordering::Acquire) {
        return;
    }
    let Some(_reentry) = ReentryGuard::enter() else {
        return;
    };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if buf.is_null() || len == 0 {
            return;
        }
        if !should_emit_level(level, AV_LOG_THRESHOLD.load(Ordering::Relaxed)) {
            return;
        }
        let Ok(guard) = ACTIVE_SENDER.try_read() else {
            if AV_LOG_ENABLED.load(Ordering::Acquire) {
                DROPPED_CHANNEL_FULL.fetch_add(1, Ordering::Relaxed);
            }
            return;
        };
        let Some(tx) = guard.as_ref() else {
            return;
        };
        if !AV_LOG_ENABLED.load(Ordering::Acquire) {
            return;
        }
        if !ACTIVE_RATE_LIMITER.allow_now() {
            return;
        }
        // SAFETY: 呼び出し元（`av_log_shim.c`）はスタック上の `buf[2048]` に対して
        // `len <= 2047` を保証して渡す。`c_char` と `u8` は同一サイズ・アラインメント。
        let bytes = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) }.to_vec();
        match tx.try_send(AvLogEvent {
            level,
            bytes,
            truncated: truncated != 0,
        }) {
            Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                DROPPED_CHANNEL_FULL.fetch_add(1, Ordering::Relaxed);
            }
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::sync::{Arc, Mutex};

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parse_level_defaults_and_caps_trace_at_debug() {
        assert_eq!(parse_ffmpeg_log_level(""), FfmpegLogLevel::WARNING);
        assert_eq!(parse_ffmpeg_log_level("invalid"), FfmpegLogLevel::WARNING);
        assert_eq!(parse_ffmpeg_log_level("WARN").tracing_directive(), "warn");
        assert_eq!(
            parse_ffmpeg_log_level("warning").av_level(),
            ffmpeg::ffi::AV_LOG_WARNING
        );
        assert_eq!(
            parse_ffmpeg_log_level("info").av_level(),
            ffmpeg::ffi::AV_LOG_INFO
        );
        assert_eq!(
            parse_ffmpeg_log_level("verbose").tracing_directive(),
            "debug"
        );
        assert_eq!(
            parse_ffmpeg_log_level("verbose").av_level(),
            ffmpeg::ffi::AV_LOG_VERBOSE
        );
        assert_eq!(
            parse_ffmpeg_log_level("debug").av_level(),
            ffmpeg::ffi::AV_LOG_DEBUG
        );
        assert_eq!(
            parse_ffmpeg_log_level("trace").av_level(),
            ffmpeg::ffi::AV_LOG_DEBUG
        );
        assert_eq!(parse_ffmpeg_log_level("trace").tracing_directive(), "debug");
        assert_eq!(
            parse_ffmpeg_log_level("quiet").av_level(),
            ffmpeg::ffi::AV_LOG_QUIET
        );
        assert_eq!(parse_ffmpeg_log_level("off").tracing_directive(), "off");
    }

    #[test]
    fn level_filter_excludes_quiet_and_masks_upper_bits() {
        assert!(!should_emit_level(
            ffmpeg::ffi::AV_LOG_QUIET,
            ffmpeg::ffi::AV_LOG_DEBUG
        ));
        assert!(!should_emit_level(-1, ffmpeg::ffi::AV_LOG_DEBUG));
        assert!(should_emit_level(
            ffmpeg::ffi::AV_LOG_WARNING,
            ffmpeg::ffi::AV_LOG_WARNING
        ));
        assert!(should_emit_level(
            ffmpeg::ffi::AV_LOG_WARNING | 0x100,
            ffmpeg::ffi::AV_LOG_WARNING
        ));
        assert!(!should_emit_level(
            ffmpeg::ffi::AV_LOG_INFO,
            ffmpeg::ffi::AV_LOG_WARNING
        ));
        assert!(!should_emit_level(
            ffmpeg::ffi::AV_LOG_ERROR,
            ffmpeg::ffi::AV_LOG_QUIET
        ));
    }

    #[test]
    fn window_rate_limiter_caps_per_window_and_tracks_suppressed() {
        let limiter = WindowRateLimiter::new(3, 1000);
        assert!(limiter.allow_at(0));
        assert!(limiter.allow_at(100));
        assert!(limiter.allow_at(999));
        assert!(!limiter.allow_at(999));
        assert!(!limiter.allow_at(999));
        assert_eq!(limiter.take_suppressed(), 2);
        assert!(limiter.allow_at(1000));
        assert_eq!(limiter.take_suppressed(), 0);
    }

    #[test]
    fn window_rate_limiter_ignores_stale_window_id_rollback() {
        let limiter = WindowRateLimiter::new(2, 1000);
        assert!(limiter.allow_at(1000));
        assert!(limiter.allow_at(1100));
        // プリエンプト等で遅れた旧窓 (window_id=0) が到着しても新窓 (window_id=1) を巻き戻さないこと。
        assert!(!limiter.allow_at(999));
        assert!(!limiter.allow_at(1200));
        assert_eq!(limiter.take_suppressed(), 2);
        // さらに次の窓へ進めば通常通り許可されること。
        assert!(limiter.allow_at(2000));
    }

    #[test]
    fn shim_formats_va_list_clamps_truncation_and_redacts_secrets() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let events = Arc::new(Mutex::new(Vec::<(i32, bool, String)>::new()));
        let summaries = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
        let events_sink = Arc::clone(&events);
        let summaries_sink = Arc::clone(&summaries);

        let mut guard = install_with_handlers(
            FfmpegLogLevel::WARNING,
            Duration::from_secs(2),
            move |level, truncated, msg| {
                events_sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((level, truncated, msg));
            },
            move |suppressed, dropped| {
                if suppressed > 0 || dropped > 0 {
                    summaries_sink
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((suppressed, dropped));
                }
            },
        );

        let fake_key = ["AIza", &"A".repeat(35)].concat();
        let fmt_normal =
            CString::new("code=%d url=https://example.com/v?sig=SECRET X-Goog-Api-Key: %s\r\n")
                .unwrap();
        let key_c = CString::new(fake_key.clone()).unwrap();
        let fmt_long = CString::new("%s").unwrap();
        let long_payload = CString::new("x".repeat(3000)).unwrap();
        let fmt_info = CString::new("ignored info %d").unwrap();

        // SAFETY: `fmt_*`・`key_c`・`long_payload` は NUL 終端済み `CString` で呼び出し中生存し、
        // 書式指定子と実引数の型が一致する。
        unsafe {
            ytb_av_log_test_format_va(
                ffmpeg::ffi::AV_LOG_WARNING,
                fmt_normal.as_ptr(),
                403 as c_int,
                key_c.as_ptr(),
            );
            ytb_av_log_test_format_va(ffmpeg::ffi::AV_LOG_INFO, fmt_info.as_ptr(), 1 as c_int);
            ytb_av_log_test_format_va(ffmpeg::ffi::AV_LOG_QUIET, fmt_info.as_ptr(), 2 as c_int);
            ytb_av_log_test_format_va(
                ffmpeg::ffi::AV_LOG_ERROR,
                fmt_long.as_ptr(),
                long_payload.as_ptr(),
            );
        }

        // 停止時ドレインで全イベントの到着を確定させる。
        guard.shutdown();

        let captured = events.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            captured.len(),
            2,
            "INFO と QUIET は除外され 2 件のみ届くこと"
        );
        assert_eq!(captured[0].0, ffmpeg::ffi::AV_LOG_WARNING);
        assert!(!captured[0].1);
        assert!(captured[0].2.contains("code=403"));
        assert!(captured[0].2.contains("https://example.com/v?<redacted>"));
        assert!(captured[0].2.contains("X-Goog-Api-Key: <redacted>"));
        assert!(!captured[0].2.contains("SECRET"));
        assert!(!captured[0].2.contains(&fake_key));
        assert!(!captured[0].2.contains('\r'));
        assert!(!captured[0].2.contains('\n'));

        assert_eq!(captured[1].0, ffmpeg::ffi::AV_LOG_ERROR);
        assert!(
            captured[1].1,
            "2048 バイト超は truncated=true でクランプされること"
        );
        assert_eq!(captured[1].2.len(), 2047);
    }

    #[test]
    fn rate_limit_flushes_suppressed_summary_on_shutdown() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let summaries = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
        let events_sink = Arc::clone(&events);
        let summaries_sink = Arc::clone(&summaries);

        let mut guard = install_with_handlers(
            FfmpegLogLevel::WARNING,
            Duration::from_secs(2),
            move |_level, _truncated, msg| {
                events_sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(msg);
            },
            move |suppressed, dropped| {
                if suppressed > 0 || dropped > 0 {
                    summaries_sink
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((suppressed, dropped));
                }
            },
        );

        let total_sent = AV_LOG_RATE_LIMIT_PER_WINDOW * 2 + 10;
        let fmt = CString::new("burst %d").unwrap();
        for i in 0..total_sent {
            // SAFETY: `fmt` は NUL 終端済みで `%d` に `c_int` を渡している。
            unsafe {
                ytb_av_log_test_format_va(ffmpeg::ffi::AV_LOG_WARNING, fmt.as_ptr(), i as c_int);
            }
        }
        guard.shutdown();

        let emitted_count = events.lock().unwrap_or_else(|e| e.into_inner()).len();
        let total_suppressed: u64 = summaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(s, d)| s + d)
            .sum();
        assert_eq!(
            emitted_count as u64 + total_suppressed,
            u64::from(total_sent)
        );
        assert!(
            emitted_count <= AV_LOG_RATE_LIMIT_PER_WINDOW as usize * 2,
            "1 秒窓上限（境界 1 回またぎ含む最大 2 倍）で抑制されること: emitted={emitted_count}"
        );
        assert!(total_suppressed >= 10);
    }

    #[test]
    fn reentry_guard_blocks_nested_callback() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let events_sink = Arc::clone(&events);
        let mut guard = install_with_handlers(
            FfmpegLogLevel::WARNING,
            Duration::from_secs(2),
            move |_level, _truncated, msg| {
                events_sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(msg);
            },
            |_suppressed, _dropped| {},
        );

        let entered = ReentryGuard::enter().expect("初回 enter は成功する");
        assert_eq!(ytb_av_log_filter_level(ffmpeg::ffi::AV_LOG_ERROR), 0);
        let nested_msg = b"nested secret";
        // SAFETY: `nested_msg` は呼び出し中有効なスライス。
        unsafe {
            ytb_av_log_receive_line(
                ffmpeg::ffi::AV_LOG_ERROR,
                nested_msg.as_ptr().cast::<c_char>(),
                nested_msg.len(),
                0,
            );
        }
        drop(entered);
        assert_eq!(ytb_av_log_filter_level(ffmpeg::ffi::AV_LOG_ERROR), 1);

        guard.shutdown();
        assert!(events.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }

    #[test]
    fn ffi_av_log_routes_through_installed_callback_and_stops_after_shutdown() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let events = Arc::new(Mutex::new(Vec::<(i32, String)>::new()));
        let events_sink = Arc::clone(&events);
        let mut guard = install_with_handlers(
            FfmpegLogLevel::WARNING,
            Duration::from_secs(2),
            move |level, _truncated, msg| {
                events_sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((level, msg));
            },
            |_suppressed, _dropped| {},
        );

        let fmt = CString::new(
            "hls https://manifest.googlevideo.com/api/manifest/hls_playlist/signature/%s/index.m3u8",
        )
        .unwrap();
        let secret = CString::new("FFI_AV_LOG_SECRET").unwrap();
        let fmt_after = CString::new("after shutdown %d\n").unwrap();
        // SAFETY: `fmt` と `secret` は NUL 終端済み `CString` で、書式指定子と実引数の型が一致する。
        unsafe {
            ffmpeg::ffi::av_log(
                std::ptr::null_mut(),
                ffmpeg::ffi::AV_LOG_WARNING,
                fmt.as_ptr(),
                secret.as_ptr(),
            );
        }
        guard.shutdown();
        // SAFETY: `fmt_after` は NUL 終端済み `CString` で、`%d` に `c_int` を渡している。
        unsafe {
            ffmpeg::ffi::av_log(
                std::ptr::null_mut(),
                ffmpeg::ffi::AV_LOG_ERROR,
                fmt_after.as_ptr(),
                1 as c_int,
            );
        }

        let captured = events.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, ffmpeg::ffi::AV_LOG_WARNING);
        assert!(!captured[0].1.contains("FFI_AV_LOG_SECRET"));
        assert!(captured[0]
            .1
            .contains("https://manifest.googlevideo.com/api/manifest/hls_playlist/<redacted>"));
    }

    const SPAWN_FAIL_CHILD_ENV: &str = "YTB_AV_LOG_SPAWN_FAIL_CHILD";

    fn fake_sig_token(prefix: &str) -> String {
        [prefix, &"Z".repeat(16)].concat()
    }

    fn run_spawn_failure_child(test_name: &str) -> String {
        let exe = std::env::current_exe().expect("テスト実行ファイルのパス取得に成功すること");
        let output = std::process::Command::new(exe)
            .args(["--exact", test_name, "--nocapture"])
            .env(SPAWN_FAIL_CHILD_ENV, "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("子テストプロセスの起動に成功すること");
        assert!(
            output.status.success(),
            "子テスト失敗: status={:?}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn current_av_log_level() -> c_int {
        // SAFETY: `av_log_get_level` はスカラー整数を読み取るだけの FFmpeg API。
        unsafe { ffmpeg::ffi::av_log_get_level() }
    }

    fn set_av_log_level(level: c_int) {
        // SAFETY: `av_log_set_level` はスカラー整数を設定するだけの FFmpeg API。
        unsafe { ffmpeg::ffi::av_log_set_level(level) }
    }

    fn emit_raw_av_log(level: c_int, fmt: &str, arg: &str) {
        let fmt_c = CString::new(fmt).unwrap();
        let arg_c = CString::new(arg).unwrap();
        // SAFETY: `fmt_c` と `arg_c` は NUL 終端済みで、`%s` に `*const c_char` を渡している。
        unsafe {
            ffmpeg::ffi::av_log(std::ptr::null_mut(), level, fmt_c.as_ptr(), arg_c.as_ptr());
        }
    }

    fn emit_raw_av_log_line(level: c_int, msg: &str) {
        let fmt_c = CString::new("%s\n").unwrap();
        let msg_c = CString::new(msg).unwrap();
        // SAFETY: `fmt_c` と `msg_c` は NUL 終端済みで、`%s` に `*const c_char` を渡している。
        unsafe {
            ffmpeg::ffi::av_log(std::ptr::null_mut(), level, fmt_c.as_ptr(), msg_c.as_ptr());
        }
    }

    // AVLOG-SF-01: 稼働中状態からのワーカ起動失敗でも全フラグ・チャネルを遮断して stderr 漏えいを防ぎ、
    // shutdown() で元のコールバックとログレベルへ冪等に復元する。
    #[test]
    fn spawn_failure_suppresses_stderr_and_restores_on_shutdown() {
        let sig_very_quiet = fake_sig_token("SUPPRESSED_SHUTDOWN_VERY_QUIET_");
        let sig_quiet = fake_sig_token("SUPPRESSED_SHUTDOWN_QUIET_");
        let sig_raised = fake_sig_token("SUPPRESSED_SHUTDOWN_RAISED_");
        let restored_marker = "RESTORED_AFTER_SHUTDOWN_MARKER";

        if std::env::var_os(SPAWN_FAIL_CHILD_ENV).is_some() {
            let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let (stale_tx, stale_rx) = mpsc::sync_channel(4);
            {
                let mut sender = ACTIVE_SENDER
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *sender = Some(stale_tx);
            }
            // 事前状態を稼働中（ENABLED=true, THRESHOLD=DEBUG）にして、
            // 遮断代入を削除した場合に確実に失敗するようにする。
            AV_LOG_ENABLED.store(true, Ordering::Release);
            AV_LOG_THRESHOLD.store(ffmpeg::ffi::AV_LOG_DEBUG, Ordering::Release);
            set_av_log_level(ffmpeg::ffi::AV_LOG_WARNING);
            let (tx, rx) = mpsc::sync_channel(AV_LOG_CHANNEL_CAPACITY);
            let (done_tx, done_rx) = mpsc::channel();
            let mut guard = finalize_install(
                parse_ffmpeg_log_level("debug"),
                Duration::from_secs(2),
                tx,
                done_rx,
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "simulated spawn failure",
                )),
            );

            assert!(guard.active);
            assert_eq!(guard.prev_level, ffmpeg::ffi::AV_LOG_WARNING);
            assert!(guard.done_rx.is_none());
            assert!(guard.worker.is_none());
            assert!(!AV_LOG_ENABLED.load(Ordering::Acquire));
            assert_eq!(
                AV_LOG_THRESHOLD.load(Ordering::Acquire),
                ffmpeg::ffi::AV_LOG_QUIET
            );
            assert!(ACTIVE_SENDER
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_none());
            assert!(matches!(
                stale_rx.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            ));
            assert!(matches!(
                rx.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            ));
            assert!(done_tx.send(()).is_err());
            assert_eq!(current_av_log_level(), ffmpeg::ffi::AV_LOG_QUIET);
            assert_eq!(ytb_av_log_filter_level(ffmpeg::ffi::AV_LOG_QUIET), 0);
            assert_eq!(ytb_av_log_filter_level(ffmpeg::ffi::AV_LOG_PANIC), 0);
            assert_eq!(ytb_av_log_filter_level(ffmpeg::ffi::AV_LOG_ERROR), 0);

            emit_raw_av_log(
                ffmpeg::ffi::AV_LOG_QUIET,
                "https://example.com/hls?sig=%s\n",
                &sig_very_quiet,
            );
            emit_raw_av_log(
                ffmpeg::ffi::AV_LOG_PANIC,
                "https://example.com/hls?sig=%s\n",
                &sig_quiet,
            );
            // 抑止中に外部からレベルが引き上げられてもトランポリン側で遮断されること。
            set_av_log_level(ffmpeg::ffi::AV_LOG_ERROR);
            emit_raw_av_log(
                ffmpeg::ffi::AV_LOG_ERROR,
                "https://example.com/hls?sig=%s\n",
                &sig_raised,
            );

            guard.shutdown();
            assert!(!guard.active);
            assert_eq!(current_av_log_level(), ffmpeg::ffi::AV_LOG_WARNING);
            emit_raw_av_log_line(ffmpeg::ffi::AV_LOG_ERROR, restored_marker);

            // 2 回目の shutdown() は冪等で、後続で変更されたログレベルを上書きしないこと。
            set_av_log_level(ffmpeg::ffi::AV_LOG_INFO);
            guard.shutdown();
            assert_eq!(current_av_log_level(), ffmpeg::ffi::AV_LOG_INFO);
            return;
        }

        let stderr = run_spawn_failure_child(
            "ffmpeg::av_log::tests::spawn_failure_suppresses_stderr_and_restores_on_shutdown",
        );
        assert!(
            !stderr.contains(&sig_very_quiet),
            "抑止中に AV_LOG_QUIET の署名が stderr に漏れた: {stderr}"
        );
        assert!(
            !stderr.contains(&sig_quiet),
            "抑止中に AV_LOG_PANIC の署名が stderr に漏れた: {stderr}"
        );
        assert!(
            !stderr.contains(&sig_raised),
            "レベル引き上げ後に AV_LOG_ERROR の署名が stderr に漏れた: {stderr}"
        );
        assert!(
            stderr.contains(restored_marker),
            "shutdown() 後に既定コールバックとログレベルが復元されていない: {stderr}"
        );
    }

    // AVLOG-SF-02: 明示的 shutdown() なしの Drop でも元のコールバックとログレベルへ復元する。
    #[test]
    fn spawn_failure_restores_callback_and_level_on_drop() {
        let sig_quiet = fake_sig_token("SUPPRESSED_DROP_QUIET_");
        let sig_raised = fake_sig_token("SUPPRESSED_DROP_RAISED_");
        let restored_marker = "RESTORED_AFTER_DROP_MARKER";

        if std::env::var_os(SPAWN_FAIL_CHILD_ENV).is_some() {
            let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            set_av_log_level(ffmpeg::ffi::AV_LOG_WARNING);
            {
                let (tx, _rx) = mpsc::sync_channel(AV_LOG_CHANNEL_CAPACITY);
                let (_done_tx, done_rx) = mpsc::channel();
                let _guard = finalize_install(
                    parse_ffmpeg_log_level("debug"),
                    Duration::from_secs(2),
                    tx,
                    done_rx,
                    Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "simulated spawn failure",
                    )),
                );
                assert_eq!(current_av_log_level(), ffmpeg::ffi::AV_LOG_QUIET);
                emit_raw_av_log(
                    ffmpeg::ffi::AV_LOG_PANIC,
                    "https://example.com/hls?sig=%s\n",
                    &sig_quiet,
                );
                set_av_log_level(ffmpeg::ffi::AV_LOG_ERROR);
                emit_raw_av_log(
                    ffmpeg::ffi::AV_LOG_ERROR,
                    "https://example.com/hls?sig=%s\n",
                    &sig_raised,
                );
            }
            assert_eq!(current_av_log_level(), ffmpeg::ffi::AV_LOG_WARNING);
            emit_raw_av_log_line(ffmpeg::ffi::AV_LOG_ERROR, restored_marker);
            return;
        }

        let stderr = run_spawn_failure_child(
            "ffmpeg::av_log::tests::spawn_failure_restores_callback_and_level_on_drop",
        );
        assert!(
            !stderr.contains(&sig_quiet),
            "Drop 前の抑止中に AV_LOG_PANIC の署名が stderr に漏れた: {stderr}"
        );
        assert!(
            !stderr.contains(&sig_raised),
            "Drop 前のレベル引き上げ後に AV_LOG_ERROR の署名が stderr に漏れた: {stderr}"
        );
        assert!(
            stderr.contains(restored_marker),
            "Drop 後に既定コールバックとログレベルが復元されていない: {stderr}"
        );
    }

    // AVLOG-SF-03: YTB_FFMPEG_LOG_LEVEL=quiet（av_log=off）相当の EnvFilter でも
    // ワーカ起動失敗の警告イベントが親ターゲット ytb_player::ffmpeg から出力される。
    #[test]
    fn spawn_failure_warns_even_when_av_log_filter_is_off() {
        #[derive(Clone)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer_buf = SharedBuf(Arc::clone(&output));
        let filter = tracing_subscriber::EnvFilter::new(
            "warn,ytb_player::ffmpeg=info,ytb_player::ffmpeg::av_log=off",
        );
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(move || writer_buf.clone())
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            let (tx, _rx) = mpsc::sync_channel(AV_LOG_CHANNEL_CAPACITY);
            let (_done_tx, done_rx) = mpsc::channel();
            let _guard = finalize_install(
                parse_ffmpeg_log_level("quiet"),
                Duration::from_secs(2),
                tx,
                done_rx,
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "simulated spawn failure",
                )),
            );
        });

        let logged =
            String::from_utf8_lossy(&output.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
        assert!(
            logged.contains("WARN"),
            "av_log=off でも起動失敗 WARN が記録されること: {logged}"
        );
        assert!(
            logged.contains("ytb_player::ffmpeg:"),
            "起動失敗警告は親ターゲット ytb_player::ffmpeg から出力されること: {logged}"
        );
        assert!(
            logged.contains("simulated spawn failure"),
            "OS の spawn 失敗理由が記録されること: {logged}"
        );
    }

    // AVLOG-SF-04: YTB_FFMPEG_LOG_LEVEL=off/quiet ではワーカを起動せず、
    // 破棄（復元）まで stderr 漏えいを抑止する。
    #[test]
    fn quiet_level_skips_worker_and_suppresses_stderr_until_drop() {
        let sig_quiet = fake_sig_token("QUIET_OFF_SIG_");
        let sig_raised = fake_sig_token("QUIET_RAISED_SIG_");
        let restored_marker = "QUIET_RESTORED_AFTER_DROP_MARKER";

        if std::env::var_os(SPAWN_FAIL_CHILD_ENV).is_some() {
            let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            set_av_log_level(ffmpeg::ffi::AV_LOG_WARNING);
            {
                let guard = install_with_handlers(
                    parse_ffmpeg_log_level("off"),
                    Duration::from_secs(2),
                    |_level, _truncated, _msg| {},
                    |_suppressed, _dropped| {},
                );
                assert!(guard.active);
                assert!(
                    guard.worker.is_none(),
                    "AV_LOG_QUIET 指定時はワーカースレッドを起動しないこと"
                );
                assert_eq!(current_av_log_level(), ffmpeg::ffi::AV_LOG_QUIET);
                emit_raw_av_log(
                    ffmpeg::ffi::AV_LOG_ERROR,
                    "https://example.com/hls?sig=%s\n",
                    &sig_quiet,
                );
                set_av_log_level(ffmpeg::ffi::AV_LOG_ERROR);
                emit_raw_av_log(
                    ffmpeg::ffi::AV_LOG_ERROR,
                    "https://example.com/hls?sig=%s\n",
                    &sig_raised,
                );
            }
            assert_eq!(current_av_log_level(), ffmpeg::ffi::AV_LOG_WARNING);
            emit_raw_av_log_line(ffmpeg::ffi::AV_LOG_ERROR, restored_marker);
            return;
        }

        let stderr = run_spawn_failure_child(
            "ffmpeg::av_log::tests::quiet_level_skips_worker_and_suppresses_stderr_until_drop",
        );
        assert!(
            !stderr.contains(&sig_quiet),
            "off 指定中に AV_LOG_ERROR の署名が stderr に漏れた: {stderr}"
        );
        assert!(
            !stderr.contains(&sig_raised),
            "off 指定中のレベル引き上げ後に署名が stderr に漏れた: {stderr}"
        );
        assert!(
            stderr.contains(restored_marker),
            "Drop 後に既定コールバックとログレベルが復元されていない: {stderr}"
        );
    }
}
