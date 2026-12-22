//! `YB_PERF_PLAYER_STAGES=1` 専用環境変数で隔離した無ロック・ステージ別計測（`BENCH-OPT-03`）。
//!
//! 未設定時は `OnceLock<bool>` の 1 回参照で即リターンし、実行時コストをゼロに保つ。
//! 有効時は `AtomicU64` ヒストグラムのみで集計し、ミューテックスやホットパス確保を行わない。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

const BUCKET_COUNT: usize = 24;

struct AtomicHistogram {
    count: AtomicU64,
    sum_us: AtomicU64,
    max_us: AtomicU64,
    buckets: [AtomicU64; BUCKET_COUNT],
}

impl AtomicHistogram {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
            buckets: [const { AtomicU64::new(0) }; BUCKET_COUNT],
        }
    }

    #[inline]
    fn record_us(&self, us: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(us, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
        let idx = if us == 0 {
            0
        } else {
            ((64 - us.leading_zeros()) as usize).min(BUCKET_COUNT - 1)
        };
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot_json(&self) -> serde_json::Value {
        let count = self.count.load(Ordering::Relaxed);
        let sum_us = self.sum_us.load(Ordering::Relaxed);
        let max_us = self.max_us.load(Ordering::Relaxed);
        let mean_us = if count > 0 {
            ((sum_us as f64 / count as f64) * 100.0).round() / 100.0
        } else {
            0.0
        };
        let p50_upper_us = self.percentile_upper_us(count, 0.50);
        let p95_upper_us = self.percentile_upper_us(count, 0.95);
        serde_json::json!({
            "count": count,
            "mean_us": mean_us,
            "p50_upper_us": p50_upper_us,
            "p95_upper_us": p95_upper_us,
            "max_us": max_us,
        })
    }

    fn percentile_upper_us(&self, total: u64, pct: f64) -> u64 {
        if total == 0 {
            return 0;
        }
        let target = ((total as f64) * pct).ceil().max(1.0) as u64;
        let mut acc = 0u64;
        for (idx, bucket) in self.buckets.iter().enumerate() {
            acc = acc.saturating_add(bucket.load(Ordering::Relaxed));
            if acc >= target {
                return if idx == 0 {
                    0
                } else {
                    1u64.checked_shl(idx as u32).unwrap_or(u64::MAX)
                };
            }
        }
        self.max_us.load(Ordering::Relaxed)
    }
}

static ENABLED: OnceLock<bool> = OnceLock::new();
static FLUSHED: AtomicBool = AtomicBool::new(false);

static DECODE_RECEIVE: AtomicHistogram = AtomicHistogram::new();
static DECODE_ZERO_COPY: AtomicHistogram = AtomicHistogram::new();
static DECODE_CPU_COPY: AtomicHistogram = AtomicHistogram::new();
static HDR_PEAK_SYNC: AtomicHistogram = AtomicHistogram::new();
static HDR_PEAK_ASYNC: AtomicHistogram = AtomicHistogram::new();
static OVERLAY_RASTER: AtomicHistogram = AtomicHistogram::new();
static OVERLAY_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static PRESENT: AtomicHistogram = AtomicHistogram::new();

/// `YB_PERF_PLAYER_STAGES=1` が有効かどうかを返す（初回のみ環境変数を参照）。
#[inline]
pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| std::env::var_os("YB_PERF_PLAYER_STAGES").is_some_and(|v| v == "1"))
}

/// 有効時のみ計測開始 `Instant` を返す。
#[inline]
pub fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

#[inline]
fn elapsed_us(started: Option<Instant>) -> Option<u64> {
    started.map(|t| t.elapsed().as_micros().min(u128::from(u64::MAX)) as u64)
}

#[inline]
pub fn record_decode_receive(started: Option<Instant>) {
    if let Some(us) = elapsed_us(started) {
        DECODE_RECEIVE.record_us(us);
    }
}

#[inline]
pub fn record_decode_convert(started: Option<Instant>, zero_copy: bool) {
    if let Some(us) = elapsed_us(started) {
        if zero_copy {
            DECODE_ZERO_COPY.record_us(us);
        } else {
            DECODE_CPU_COPY.record_us(us);
        }
    }
}

#[inline]
pub fn record_hdr_peak_sync(started: Option<Instant>) {
    if let Some(us) = elapsed_us(started) {
        HDR_PEAK_SYNC.record_us(us);
    }
}

#[inline]
pub fn record_hdr_peak_async(started: Option<Instant>) {
    if let Some(us) = elapsed_us(started) {
        HDR_PEAK_ASYNC.record_us(us);
    }
}

#[inline]
pub fn record_overlay_cache_hit() {
    if enabled() {
        OVERLAY_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_overlay_raster(started: Option<Instant>) {
    if let Some(us) = elapsed_us(started) {
        OVERLAY_RASTER.record_us(us);
    }
}

#[inline]
pub fn record_present(started: Option<Instant>) {
    if let Some(us) = elapsed_us(started) {
        PRESENT.record_us(us);
    }
}

/// 終了時にステージ別サマリ JSON を 1 回だけ出力する（未有効時は何もしない）。
pub fn flush_summary_if_enabled() {
    if !enabled() || FLUSHED.swap(true, Ordering::AcqRel) {
        return;
    }
    let zc_count = DECODE_ZERO_COPY.count.load(Ordering::Relaxed);
    let cpu_count = DECODE_CPU_COPY.count.load(Ordering::Relaxed);
    let total_convert = zc_count.saturating_add(cpu_count);
    let zero_copy_ratio = if total_convert > 0 {
        ((zc_count as f64 / total_convert as f64) * 10000.0).round() / 10000.0
    } else {
        0.0
    };
    let payload = serde_json::json!({
        "event": "player_stages_summary",
        "pid": std::process::id(),
        "decode_receive": DECODE_RECEIVE.snapshot_json(),
        "decode_zero_copy": DECODE_ZERO_COPY.snapshot_json(),
        "decode_cpu_copy": DECODE_CPU_COPY.snapshot_json(),
        "zero_copy_ratio": zero_copy_ratio,
        "hdr_peak_sync": HDR_PEAK_SYNC.snapshot_json(),
        "hdr_peak_async": HDR_PEAK_ASYNC.snapshot_json(),
        "overlay_control_bar_raster": OVERLAY_RASTER.snapshot_json(),
        "overlay_control_bar_cache_hits": OVERLAY_CACHE_HITS.load(Ordering::Relaxed),
        "present": PRESENT.snapshot_json(),
    });
    if let Ok(line) = serde_json::to_string(&payload) {
        tracing::info!(target: "yb_perf_player_stages", "YB_PERF_PLAYER_STAGES {line}");
        append_player_stages_file(&line);
        eprintln!("YB_PERF_PLAYER_STAGES {line}");
    }
}

fn append_player_stages_file(line: &str) {
    use std::io::Write;
    let Some(path) = std::env::var_os("YB_PERF_PLAYER_STAGES_FILE").filter(|v| !v.is_empty())
    else {
        return;
    };
    let path = std::path::PathBuf::from(path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
        let _ = f.flush();
    }
}
