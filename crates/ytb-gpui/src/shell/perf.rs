//! `YB_PERF_UI_FRAMES=1` の UI フレーム完結時間計測および M6 ベンチマーク初期化。
//!
//! 兄弟モジュールへの直接参照を避け、`ShellView` の実装メソッド経由で連携する。

use std::sync::{Arc, Mutex, OnceLock};

use super::{M6BenchPhase, M6BenchState, ShellView};

/// `YB_PERF_UI_FRAMES=1` 専用環境変数で隔離した UI フレーム完結時間・再描画回数計測（`BENCH-OPT-02`）。
///
/// `YB_PERF_LOG=1`（M5 計測共用）とは完全に分離し、バックグラウンド定期タイマーを一切持たない。
/// 主指標は `window.defer` による同一フレーム完結時間（render・レイアウト・prepaint・paint・D3D11 提出包含）、
/// 内訳として `ShellView::render` 単体所要時間を併記する。
const UI_FRAME_PERF_SAMPLE_CAP: usize = 4096;
const UI_FRAME_PERF_INLINE_FLUSH_INTERVAL: u64 = 240;

fn ui_frames_perf_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("YB_PERF_UI_FRAMES").is_some_and(|v| v == "1"))
}

struct UiFrameSeries {
    count: u64,
    over_5ms: u64,
    over_16_6ms: u64,
    max_us: u64,
    samples_us: Vec<u64>,
    cursor: usize,
}

impl UiFrameSeries {
    fn new() -> Self {
        Self {
            count: 0,
            over_5ms: 0,
            over_16_6ms: 0,
            max_us: 0,
            samples_us: Vec::with_capacity(256),
            cursor: 0,
        }
    }

    fn record(&mut self, us: u64) {
        self.count = self.count.saturating_add(1);
        if us > 5_000 {
            self.over_5ms = self.over_5ms.saturating_add(1);
        }
        if us > 16_600 {
            self.over_16_6ms = self.over_16_6ms.saturating_add(1);
        }
        if us > self.max_us {
            self.max_us = us;
        }
        if self.samples_us.len() < UI_FRAME_PERF_SAMPLE_CAP {
            self.samples_us.push(us);
        } else {
            self.samples_us[self.cursor] = us;
            self.cursor = (self.cursor + 1) % UI_FRAME_PERF_SAMPLE_CAP;
        }
    }

    fn summary_json(&self) -> serde_json::Value {
        if self.count == 0 {
            return serde_json::json!({
                "count": 0,
                "median_ms": 0.0,
                "p95_ms": 0.0,
                "max_ms": 0.0,
                "over_5ms_pct": 0.0,
                "over_16_6ms_pct": 0.0,
            });
        }
        let mut sorted = self.samples_us.clone();
        sorted.sort_unstable();
        let pct_ms = |p: f64| -> f64 {
            let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
            let us = sorted[idx.min(sorted.len() - 1)];
            ((us as f64 / 1000.0) * 1000.0).round() / 1000.0
        };
        let ratio_pct = |n: u64| -> f64 {
            (((n as f64) / (self.count as f64) * 100.0) * 100.0).round() / 100.0
        };
        serde_json::json!({
            "count": self.count,
            "median_ms": pct_ms(0.50),
            "p95_ms": pct_ms(0.95),
            "max_ms": ((self.max_us as f64 / 1000.0) * 1000.0).round() / 1000.0,
            "over_5ms_pct": ratio_pct(self.over_5ms),
            "over_16_6ms_pct": ratio_pct(self.over_16_6ms),
        })
    }
}

pub(super) struct UiFramePerfTracker {
    frame_complete: UiFrameSeries,
    render_self: UiFrameSeries,
    last_flushed_render_count: u64,
    last_flushed_frame_count: u64,
    #[cfg(test)]
    flushed_summaries: u64,
}

impl UiFramePerfTracker {
    fn new() -> Self {
        Self {
            frame_complete: UiFrameSeries::new(),
            render_self: UiFrameSeries::new(),
            last_flushed_render_count: 0,
            last_flushed_frame_count: 0,
            #[cfg(test)]
            flushed_summaries: 0,
        }
    }

    pub(super) fn record_render(&mut self, render_us: u64) {
        self.render_self.record(render_us);
    }

    pub(super) fn record_frame_complete(&mut self, total_us: u64) {
        self.frame_complete.record(total_us);
        if self
            .frame_complete
            .count
            .saturating_sub(self.last_flushed_frame_count)
            >= UI_FRAME_PERF_INLINE_FLUSH_INTERVAL
        {
            self.flush("interval");
        }
    }

    fn build_summary_line(&self, reason: &'static str) -> Option<String> {
        let payload = serde_json::json!({
            "event": "ui_frames_summary",
            "reason": reason,
            "pid": std::process::id(),
            "redraw_count": self.render_self.count,
            "frame_complete_ms": self.frame_complete.summary_json(),
            "render_self_ms": self.render_self.summary_json(),
        });
        serde_json::to_string(&payload).ok()
    }

    fn flush(&mut self, reason: &'static str) {
        if self.render_self.count == 0
            || (reason == "shutdown"
                && self.render_self.count == self.last_flushed_render_count
                && self.frame_complete.count == self.last_flushed_frame_count)
        {
            return;
        }
        self.last_flushed_render_count = self.render_self.count;
        self.last_flushed_frame_count = self.frame_complete.count;
        if let Some(line) = self.build_summary_line(reason) {
            #[cfg(test)]
            {
                self.flushed_summaries = self.flushed_summaries.saturating_add(1);
            }
            tracing::info!(target: "yb_perf_ui_frames", "YB_PERF_UI_FRAMES {line}");
            append_ui_frames_perf_file(&line);
            eprintln!("YB_PERF_UI_FRAMES {line}");
        }
    }
}

fn append_ui_frames_perf_file(line: &str) {
    use std::io::Write;
    let Some(path) = std::env::var_os("YB_PERF_UI_FRAMES_FILE").filter(|v| !v.is_empty()) else {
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

#[derive(Clone)]
pub(crate) struct UiFramePerfHandle {
    tracker: Arc<Mutex<UiFramePerfTracker>>,
}

impl UiFramePerfHandle {
    pub(crate) fn flush(&self, reason: &'static str) {
        let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        tracker.flush(reason);
    }
}

pub(crate) struct UiFramePerfGuard {
    pub(super) tracker: Arc<Mutex<UiFramePerfTracker>>,
}

impl UiFramePerfGuard {
    pub(crate) fn from_env() -> Option<Self> {
        if !ui_frames_perf_enabled() {
            return None;
        }
        Some(Self {
            tracker: Arc::new(Mutex::new(UiFramePerfTracker::new())),
        })
    }

    pub(crate) fn handle(&self) -> UiFramePerfHandle {
        UiFramePerfHandle {
            tracker: Arc::clone(&self.tracker),
        }
    }
}

impl Drop for UiFramePerfGuard {
    fn drop(&mut self) {
        let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        tracker.flush("shutdown");
    }
}

fn init_m6_bench_state(isolated_perf: bool) -> Option<M6BenchState> {
    if !isolated_perf {
        return None;
    }
    let item_count = std::env::var("YB_PERF_M6_ITEMS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .map(|n| n.min(ytb_core::db::FEED_LIST_LIMIT))?;
    let total_runs = std::env::var("YB_PERF_M6_RUNS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(5);
    Some(M6BenchState {
        item_count,
        total_runs,
        completed_runs: 0,
        pending_next_frame: false,
        phase: M6BenchPhase::HomeFrame,
    })
}

impl ShellView {
    /// `isolated_perf` かつ `YB_PERF_M6_ITEMS` 指定時の M6 ベンチマーク状態を初期化する。
    pub(super) fn init_m6_bench_state(isolated_perf: bool) -> Option<M6BenchState> {
        init_m6_bench_state(isolated_perf)
    }

    /// `YB_PERF_UI_FRAMES=1` 有効時、ベンチマーク区切り等で UI フレーム集計を明示フラッシュする。
    pub(super) fn flush_ui_frame_perf(&self, reason: &'static str) {
        if let Some(perf) = &self.ui_frame_perf {
            let mut tracker = perf.tracker.lock().unwrap_or_else(|e| e.into_inner());
            tracker.flush(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_frame_perf_interval_flush_aligns_render_and_complete_counts() {
        let mut tracker = UiFramePerfTracker::new();
        for _ in 0..UI_FRAME_PERF_INLINE_FLUSH_INTERVAL {
            tracker.record_render(1_200);
            assert_eq!(tracker.last_flushed_render_count, 0);
            tracker.record_frame_complete(6_400);
        }
        assert_eq!(
            tracker.last_flushed_render_count,
            UI_FRAME_PERF_INLINE_FLUSH_INTERVAL
        );
        assert_eq!(
            tracker.last_flushed_frame_count,
            UI_FRAME_PERF_INLINE_FLUSH_INTERVAL
        );
        let summary_line = tracker
            .build_summary_line("interval")
            .expect("JSON サマリを構築できること");
        let parsed: serde_json::Value =
            serde_json::from_str(&summary_line).expect("有効な JSON であること");
        assert_eq!(
            parsed["render_self_ms"]["count"].as_u64(),
            Some(UI_FRAME_PERF_INLINE_FLUSH_INTERVAL)
        );
        assert_eq!(
            parsed["frame_complete_ms"]["count"].as_u64(),
            Some(UI_FRAME_PERF_INLINE_FLUSH_INTERVAL)
        );
    }

    #[test]
    fn ui_frame_perf_handle_flushes_from_worker_thread_and_dedups_shutdown() {
        let guard = UiFramePerfGuard {
            tracker: Arc::new(Mutex::new(UiFramePerfTracker::new())),
        };
        let observer = Arc::clone(&guard.tracker);
        let handle = guard.handle();
        {
            let mut tracker = guard.tracker.lock().unwrap_or_else(|e| e.into_inner());
            tracker.record_render(1_500);
            tracker.record_frame_complete(7_200);
        }
        std::thread::spawn(move || {
            handle.flush("multi_play_done");
        })
        .join()
        .expect("ワーカースレッドでの flush が成功すること");
        {
            let tracker = observer.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(tracker.last_flushed_render_count, 1);
            assert_eq!(tracker.last_flushed_frame_count, 1);
            assert_eq!(tracker.flushed_summaries, 1);
        }
        drop(guard);
        // 既にフラッシュ済みの状態では Drop 時の "shutdown" が重複送出されないこと
        {
            let mut tracker = observer.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(tracker.flushed_summaries, 1);
            // 新規フレーム到着後の "shutdown" では再送出されること
            tracker.record_render(1_800);
            tracker.record_frame_complete(8_100);
            tracker.flush("shutdown");
            assert_eq!(tracker.flushed_summaries, 2);
            assert_eq!(tracker.last_flushed_render_count, 2);
            assert_eq!(tracker.last_flushed_frame_count, 2);
        }
    }
}
