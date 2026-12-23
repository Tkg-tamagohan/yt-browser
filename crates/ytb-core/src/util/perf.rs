//! `YB_PERF_LOG=1` 指定時のみ動作する軽量計測ログ出力（Phase 0 / Issue #236）。
//!
//! `YB_PERF_LOG` 未指定時は `OnceLock<bool>` の参照 1 回で早期 return し、
//! アロケーション・ロック・I/O を一切行わない。
//! `YB_PERF_LOG=1` 指定時は `tracing::info!(target: "yb_perf", "YB_PERF ...")` に加え、
//! `YB_PERF_LOG_FILE` が設定されていれば JSONL 形式で追記フラッシュする。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde_json::{json, Value};

static ENABLED: OnceLock<bool> = OnceLock::new();
static PROCESS_START: OnceLock<Instant> = OnceLock::new();
static LOG_FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();

/// `YB_PERF_LOG=1` が有効かどうかを返す。初回判定をキャッシュする。
#[inline]
pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| std::env::var_os("YB_PERF_LOG").is_some_and(|v| v == "1"))
}

/// プロセス起動直後の基準 `Instant` を記録する（M3 計測用）。
#[inline]
pub fn mark_process_start() {
    if enabled() {
        let _ = PROCESS_START.set(Instant::now());
    }
}

/// プロセス起動基準からの経過ミリ秒を返す。未記録時は `0.0`。
#[inline]
pub fn elapsed_ms() -> f64 {
    PROCESS_START
        .get()
        .map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0)
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn build_record(event: &str, ts_ms: f64, data: Value) -> Value {
    json!({
        "event": event,
        "ts_ms": round3(ts_ms),
        "pid": std::process::id(),
        "data": data,
    })
}

fn append_log_file(line: &str) {
    let lock = LOG_FILE.get_or_init(|| {
        let file = std::env::var_os("YB_PERF_LOG_FILE")
            .filter(|v| !v.is_empty())
            .and_then(|path| {
                let p = std::path::PathBuf::from(path);
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                OpenOptions::new().create(true).append(true).open(p).ok()
            });
        Mutex::new(file)
    });
    if let Ok(mut guard) = lock.lock() {
        if let Some(ref mut f) = *guard {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}

fn record_event(event: &str, ts_ms: f64, data: Value) {
    let payload = build_record(event, ts_ms, data);
    if let Ok(line) = serde_json::to_string(&payload) {
        tracing::info!(target: "yb_perf", "YB_PERF {line}");
        append_log_file(&line);
    }
}

/// M3: 起動フェーズ（`setup_start` / `db_ready` / `setup_done` / `dom_content_loaded`）を記録する。
pub fn log_startup_phase(phase: &str, phase_elapsed_ms: f64, client_ms: Option<f64>) {
    if !enabled() {
        return;
    }
    record_event(
        "startup",
        phase_elapsed_ms,
        json!({
            "phase": phase,
            "elapsed_ms": round3(phase_elapsed_ms),
            "client_ms": client_ms.map(round3),
        }),
    );
}

/// M2: HTTP 応答の受信サイズ（`Content-Length` と実受信バイト数）を記録する。
pub(crate) fn log_http_rx(
    source: &str,
    status: u16,
    content_length: Option<u64>,
    body_bytes: usize,
) {
    if !enabled() {
        return;
    }
    record_event(
        "http_rx",
        elapsed_ms(),
        json!({
            "source": source,
            "status": status,
            "content_length": content_length,
            "body_bytes": body_bytes,
        }),
    );
}

/// M4: `mpv::spawn::launch` 内のソケット待機・IPC 監視登録の経過ミリ秒を記録する。
pub(crate) fn log_mpv_launch(socket_ready_ms: f64, observe_done_ms: f64) {
    if !enabled() {
        return;
    }
    record_event(
        "mpv_launch",
        elapsed_ms(),
        json!({
            "socket_ready_ms": round3(socket_ready_ms),
            "observe_done_ms": round3(observe_done_ms),
        }),
    );
}

/// M4: 再生要求から `file-loaded` 到達までの経過ミリ秒（TTFF）を記録する。
pub(crate) fn log_mpv_file_loaded(instance_id: u32, ttff_ms: f64) {
    if !enabled() {
        return;
    }
    record_event(
        "mpv_file_loaded",
        elapsed_ms(),
        json!({
            "instance_id": instance_id,
            "ttff_ms": round3(ttff_ms),
        }),
    );
}

/// Phase 4B-3/4B-4: 連続再生キュー次項目切替から `file-loaded` 到達までの TTFF を記録する。
pub(crate) fn log_queue_switch_loaded(instance_id: u32, ttff_ms: f64, mode: &str) {
    if !enabled() {
        return;
    }
    record_event(
        "queue_switch_loaded",
        elapsed_ms(),
        json!({
            "instance_id": instance_id,
            "ttff_ms": round3(ttff_ms),
            "mode": mode,
        }),
    );
}

/// Phase 4B-3: 単窓・4 窓再生のフレームドロップ率算出用スナップショットを記録する。
pub fn log_frame_drop_snapshot(
    instance_id: u32,
    phase: &str,
    frame_drop_count: Option<u64>,
    fps: f64,
    time_pos: f64,
    video_resolution: Option<&str>,
    codec: Option<&str>,
) {
    if !enabled() {
        return;
    }
    record_event(
        "frame_drop_snapshot",
        elapsed_ms(),
        json!({
            "instance_id": instance_id,
            "phase": phase,
            "frame_drop_count": frame_drop_count,
            "fps": round3(fps),
            "time_pos": round3(time_pos),
            "video_resolution": video_resolution,
            "codec": codec,
        }),
    );
}

/// M5: バックグラウンドポーラー・エミッタのループ起床を記録する。
pub(crate) fn log_wakeup(worker: &str) {
    if !enabled() {
        return;
    }
    record_event(
        "wakeup",
        elapsed_ms(),
        json!({
            "worker": worker,
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_record_formats_expected_schema() {
        let rec = build_record(
            "startup",
            12.3456,
            json!({
                "phase": "db_ready",
                "elapsed_ms": round3(12.3456),
            }),
        );
        assert_eq!(rec["event"], "startup");
        assert_eq!(rec["ts_ms"], 12.346);
        assert!(rec["pid"].as_u64().is_some());
        assert_eq!(rec["data"]["phase"], "db_ready");
        assert_eq!(rec["data"]["elapsed_ms"], 12.346);
    }

    #[test]
    fn elapsed_ms_is_non_negative_and_finite() {
        let v = elapsed_ms();
        assert!(v.is_finite());
        assert!(v >= 0.0);
    }

    #[test]
    fn v41_perf_001_phase4b_record_schemas_match_contract() {
        let q = build_record(
            "queue_switch_loaded",
            100.1234,
            json!({
                "instance_id": 2u32,
                "ttff_ms": round3(456.7891),
                "mode": "loadfile",
            }),
        );
        assert_eq!(q["event"], "queue_switch_loaded");
        assert_eq!(q["data"]["instance_id"], 2);
        assert_eq!(q["data"]["ttff_ms"], 456.789);
        assert_eq!(q["data"]["mode"], "loadfile");

        let f = build_record(
            "frame_drop_snapshot",
            200.5,
            json!({
                "instance_id": 1u32,
                "phase": "end",
                "frame_drop_count": Some(3u64),
                "fps": round3(59.9401),
                "time_pos": round3(31.2504),
            }),
        );
        assert_eq!(f["event"], "frame_drop_snapshot");
        assert_eq!(f["data"]["phase"], "end");
        assert_eq!(f["data"]["frame_drop_count"], 3);
        assert_eq!(f["data"]["fps"], 59.94);
        assert_eq!(f["data"]["time_pos"], 31.25);
    }
}
