#!/usr/bin/env python3
"""yt-browser GPUI ベースライン計測ハーネス（M1〜M7）。

M1〜M7 の定量指標を GPUI リリースバイナリ（`target/release/yt-browser.exe`）で
再現計測し、JSON と Markdown サマリを出力する。

依存は Python 3.10+ 標準ライブラリのみ。

使い方:
    python scripts/bench_baseline.py --metrics all --m4-video-id jNQXAC9IVRw --output baseline.json
    python scripts/bench_baseline.py --target gpui --skip-build --metrics m1,m3,m5,m6,m7
    python scripts/bench_baseline.py --metrics m2 --m2-mock
"""

from __future__ import annotations

import argparse
import ctypes
import json
import os
import platform
import re
import select
import shutil
import signal
import socket
import socketserver
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

SCRIPTS_DIR = Path(__file__).resolve().parent
ROOT = SCRIPTS_DIR.parent

# 20 件の公開 YouTube チャンネル（M2 実網計測の既定一覧）
DEFAULT_M2_CHANNELS: list[str] = [
    "UC_x5XG1OV2P6uZZ5FSM9Ttw",  # Google for Developers
    "UCsBjURrPoezykLs9EqgamOA",  # Fireship
    "UC2eYFnH61tmytImy1mTYvhA",  # Luke Smith
    "UCYO_jab_esuFRV4b17AJtAw",  # 3Blue1Brown
    "UCBa659QWEk1AI4Tg--mrJ2A",  # Tom Scott
    "UCHnyfMqiRRG1u-2MsSQLbXA",  # Veritasium
    "UC6nSFpj9HTCZ5t-N3Rm3-HA",  # Vsauce
    "UCsXVk37bltHxD1rDPwtNM8Q",  # Kurzgesagt
    "UC9-y-6csu5WGm29I7JiwpnA",  # Computerphile
    "UCoxcjq-8xIDTYp3uz647V5A",  # Numberphile
    "UCXuqSBlHAE6Xw-yeJA0Tunw",  # Linus Tech Tips
    "UCBJycsmduvYEL83R_U4JriQ",  # MKBHD
    "UCVHFbqXqoYvEWM1Ddxl0QDg",  # Android Developers
    "UC8butISFwT-Wl7EV0hUK0BQ",  # freeCodeCamp
    "UCW5YeuERMmlnqo4oq8vwUpg",  # Net Ninja
    "UC29ju8bIPH5as8OGnQzwJyA",  # Traversy Media
    "UC4xKdmAXFh4ACyhpiQ_3qBw",  # TechLead
    "UCfzlCWGWYyIQ0aLC5w48gBQ",  # sentdex
    "UCvjgXvBlbQiydffZU7m1_aw",  # The Coding Train
    "UCWN3xxRkmTPmbKwht9FuE5A",  # Siraj Raval
]

ALL_METRICS = ("m1", "m2", "m3", "m4", "m5", "m6", "m7")
PHASE4B_EXTRA_METRICS = ("m5_paused", "queue_switch", "play_1w", "play_4w")
PHASE4B_METRICS = ("m4", "m5", "m5_paused", "queue_switch", "play_1w", "play_4w")
VALID_METRICS = ALL_METRICS + PHASE4B_EXTRA_METRICS
VALID_BACKENDS = ("mpv", "ytb-player", "both")


# ---------------------------------------------------------------------------
# 共通ユーティリティ・パーサ（単体テスト対象）
# ---------------------------------------------------------------------------


def median_or_none(values: list[float]) -> float | None:
    if not values:
        return None
    return round(float(statistics.median(values)), 3)


def parse_perf_jsonl(text: str) -> list[dict[str, Any]]:
    """`YB_PERF_LOG_FILE` の JSONL または tracing ログ中の `YB_PERF {...}` を抽出する。"""
    records: list[dict[str, Any]] = []
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        candidate = line
        if not candidate.startswith("{"):
            marker = "YB_PERF "
            idx = candidate.find(marker)
            if idx < 0:
                continue
            candidate = candidate[idx + len(marker) :].strip()
        try:
            obj = json.loads(candidate)
        except json.JSONDecodeError:
            continue
        if isinstance(obj, dict) and "event" in obj:
            records.append(obj)
    return records


def summarize_m2_logs(records: list[dict[str, Any]]) -> dict[str, Any]:
    """`http_rx` レコード群から合計バイト数とソース別内訳を集計する。"""
    total_body = 0
    total_content_length = 0
    by_source: dict[str, dict[str, int]] = {}
    count = 0
    for rec in records:
        if rec.get("event") != "http_rx":
            continue
        data = rec.get("data") or {}
        src = str(data.get("source") or "unknown")
        body = int(data.get("body_bytes") or 0)
        cl = data.get("content_length")
        cl_val = int(cl) if isinstance(cl, (int, float)) else body
        total_body += body
        total_content_length += cl_val
        count += 1
        entry = by_source.setdefault(src, {"count": 0, "body_bytes": 0, "content_length": 0})
        entry["count"] += 1
        entry["body_bytes"] += body
        entry["content_length"] += cl_val
    return {
        "requests": count,
        "total_body_bytes": total_body,
        "total_content_length_bytes": total_content_length,
        "by_source": by_source,
    }


def summarize_m3_run(records: list[dict[str, Any]]) -> dict[str, float | None]:
    """1 回の起動ログから各起動フェーズの初回経過 ms を抽出する。"""
    phases: dict[str, float | None] = {
        "setup_start_ms": None,
        "db_ready_ms": None,
        "setup_done_ms": None,
        "dom_content_loaded_ms": None,
        "dom_content_loaded_client_ms": None,
        "first_frame_ms": None,
    }
    key_map = {
        "setup_start": "setup_start_ms",
        "db_ready": "db_ready_ms",
        "setup_done": "setup_done_ms",
        "dom_content_loaded": "dom_content_loaded_ms",
        "first_frame": "first_frame_ms",
    }
    for rec in records:
        if rec.get("event") != "startup":
            continue
        data = rec.get("data") or {}
        phase = data.get("phase")
        target_key = key_map.get(phase)
        if target_key and phases[target_key] is None:
            val = data.get("elapsed_ms")
            if isinstance(val, (int, float)):
                phases[target_key] = round(float(val), 3)
            if phase == "dom_content_loaded":
                cval = data.get("client_ms")
                if isinstance(cval, (int, float)):
                    phases["dom_content_loaded_client_ms"] = round(float(cval), 3)
    return phases


def summarize_m4_run(records: list[dict[str, Any]]) -> dict[str, float | None]:
    """1 回の再生ログから `socket_ready_ms` / `observe_done_ms` / `ttff_ms` を抽出する。"""
    out: dict[str, float | None] = {
        "socket_ready_ms": None,
        "observe_done_ms": None,
        "ipc_observe_delta_ms": None,
        "ttff_ms": None,
    }
    for rec in records:
        ev = rec.get("event")
        data = rec.get("data") or {}
        if ev == "mpv_launch" and out["socket_ready_ms"] is None:
            sr = data.get("socket_ready_ms")
            od = data.get("observe_done_ms")
            if isinstance(sr, (int, float)):
                out["socket_ready_ms"] = round(float(sr), 3)
            if isinstance(od, (int, float)):
                out["observe_done_ms"] = round(float(od), 3)
            if out["socket_ready_ms"] is not None and out["observe_done_ms"] is not None:
                out["ipc_observe_delta_ms"] = round(
                    out["observe_done_ms"] - out["socket_ready_ms"], 3
                )
        elif ev == "mpv_file_loaded" and out["ttff_ms"] is None:
            ttff = data.get("ttff_ms")
            if isinstance(ttff, (int, float)):
                out["ttff_ms"] = round(float(ttff), 3)
    return out


def summarize_m5_window(
    records: list[dict[str, Any]],
    warmup_ms: float = 120_000.0,
    window_ms: float = 300_000.0,
) -> dict[str, Any]:
    """指定時間窓 `[warmup_ms, warmup_ms + window_ms]` の起床回数を集計する。"""
    end_ms = warmup_ms + window_ms
    counts: dict[str, int] = {}
    total = 0
    for rec in records:
        if rec.get("event") != "wakeup":
            continue
        ts = rec.get("ts_ms")
        if not isinstance(ts, (int, float)):
            continue
        if warmup_ms <= float(ts) <= end_ms:
            worker = str((rec.get("data") or {}).get("worker") or "unknown")
            counts[worker] = counts.get(worker, 0) + 1
            total += 1
    minutes = window_ms / 60_000.0 if window_ms > 0 else 1.0
    return {
        "warmup_sec": round(warmup_ms / 1000.0, 2),
        "window_sec": round(window_ms / 1000.0, 2),
        "total_wakeups": total,
        "wakeups_per_min": round(total / minutes, 3),
        "by_worker": counts,
    }


def summarize_m6_records(records: list[dict[str, Any]]) -> list[float]:
    """`m6_feed_render` レコード群から各回の描画時間（ms）を抽出する。"""
    durations: list[float] = []
    for rec in records:
        if rec.get("event") != "startup":
            continue
        data = rec.get("data") or {}
        if data.get("phase") == "m6_feed_render":
            cval = data.get("client_ms")
            if isinstance(cval, (int, float)):
                durations.append(round(float(cval), 3))
    return durations


def summarize_queue_switch_run(records: list[dict[str, Any]]) -> dict[str, Any]:
    """連続再生キュー次項目切替（`queue_switch_loaded`）レコードから TTFF を抽出する。"""
    ttff_ms: float | None = None
    mode: str | None = None
    instance_id: int | None = None
    had_error = False
    for rec in records:
        ev = rec.get("event")
        data = rec.get("data") or {}
        if ev == "queue_switch_loaded":
            val = data.get("ttff_ms")
            if isinstance(val, (int, float)):
                ttff_ms = round(float(val), 3)
            if isinstance(data.get("mode"), str):
                mode = data["mode"]
            if isinstance(data.get("instance_id"), int):
                instance_id = data["instance_id"]
        elif ev == "startup" and data.get("phase") == "queue_switch_error":
            had_error = True
    return {
        "ttff_ms": ttff_ms,
        "mode": mode,
        "instance_id": instance_id,
        "had_error": had_error,
    }


def compute_frame_drop_rate_pct(
    start_drops: int | None,
    end_drops: int | None,
    fps: float | None,
    start_pos: float | None,
    end_pos: float | None,
) -> float | None:
    """開始・終了の `frame_drop_snapshot` 差分からフレームドロップ率（%）を算出する。"""
    if (
        start_drops is None
        or end_drops is None
        or fps is None
        or start_pos is None
        or end_pos is None
    ):
        return None
    if not (fps > 0.0):
        return None
    delta_pos = float(end_pos) - float(start_pos)
    if delta_pos <= 0.0:
        return None
    delta_drops = max(0, int(end_drops) - int(start_drops))
    expected_frames = max(1.0, float(fps) * delta_pos)
    return round((delta_drops / expected_frames) * 100.0, 4)


def summarize_frame_drop_snapshots(records: list[dict[str, Any]]) -> dict[str, Any]:
    """`frame_drop_snapshot`（start / end）群から窓別・全体のフレームドロップ率を集計する。"""
    starts: dict[int, dict[str, Any]] = {}
    ends: dict[int, dict[str, Any]] = {}
    for rec in records:
        if rec.get("event") != "frame_drop_snapshot":
            continue
        data = rec.get("data") or {}
        inst_id = data.get("instance_id")
        if not isinstance(inst_id, int):
            continue
        phase = data.get("phase")
        if phase == "start":
            starts[inst_id] = data
        elif phase == "end":
            ends[inst_id] = data

    windows: list[dict[str, Any]] = []
    total_delta_drops = 0
    total_expected_frames = 0.0
    valid_drop_rates: list[float] = []
    for inst_id in sorted(set(starts) | set(ends)):
        s = starts.get(inst_id) or {}
        e = ends.get(inst_id) or {}
        s_drops = s.get("frame_drop_count")
        e_drops = e.get("frame_drop_count")
        s_pos = s.get("time_pos")
        e_pos = e.get("time_pos")
        fps_candidates = [v for v in (e.get("fps"), s.get("fps")) if isinstance(v, (int, float)) and v > 0]
        fps = float(fps_candidates[0]) if fps_candidates else None
        rate = compute_frame_drop_rate_pct(s_drops, e_drops, fps, s_pos, e_pos)
        delta_drops = (
            max(0, int(e_drops) - int(s_drops))
            if isinstance(s_drops, int) and isinstance(e_drops, int)
            else None
        )
        delta_pos = (
            round(float(e_pos) - float(s_pos), 3)
            if isinstance(s_pos, (int, float)) and isinstance(e_pos, (int, float))
            else None
        )
        if rate is not None and delta_drops is not None and fps is not None and delta_pos is not None and delta_pos > 0.0:
            total_delta_drops += delta_drops
            total_expected_frames += max(1.0, fps * delta_pos)
            valid_drop_rates.append(rate)
        windows.append(
            {
                "instance_id": inst_id,
                "start_drops": s_drops,
                "end_drops": e_drops,
                "delta_drops": delta_drops,
                "fps": round(fps, 3) if fps is not None else None,
                "delta_time_pos_sec": delta_pos,
                "drop_rate_pct": rate,
            }
        )

    overall_rate = (
        round((total_delta_drops / max(1.0, total_expected_frames)) * 100.0, 4)
        if valid_drop_rates and total_expected_frames > 0.0
        else None
    )
    return {
        "window_count": len(windows),
        "valid_window_count": len(valid_drop_rates),
        "windows": windows,
        "total_delta_drops": total_delta_drops if valid_drop_rates else None,
        "total_expected_frames": round(total_expected_frames, 2) if valid_drop_rates else None,
        "overall_drop_rate_pct": overall_rate,
        "max_window_drop_rate_pct": max(valid_drop_rates) if valid_drop_rates else None,
    }


QUALITY_PRESET_FORMATS: dict[str, str] = {
    "720p": "bv*[height<=720]+ba/b[height<=720]",
    "1080": "bv*[height<=1080]+ba/b[height<=1080]",
    "1080p": "bv*[height<=1080]+ba/b[height<=1080]",
    "1080p60": "bv*[height<=1080][fps>30]+ba/bv*[height<=1080]+ba/b[height<=1080]",
    "av1": "bv*[vcodec^=av01][height<=1080]+ba/bv*[vcodec^=vp9][height<=1080]+ba/b[height<=1080]",
    "1440p": "bv*[height<=1440]+ba/b[height<=1440]",
    "2160p": "bv*[height<=2160]+ba/b[height<=2160]",
    "4k": "bv*[height<=2160]+ba/b[height<=2160]",
    "best": "bv*+ba/b",
}


def seed_player_settings_db(
    db_path: Path,
    backend: str,
    hwdec: str | None = None,
    quality_preset: str | None = None,
) -> None:
    """移行済み分離 DB の `settings` テーブルへバックエンド・デコード・画質設定を書き込む。"""
    if backend not in ("mpv", "ytb-player"):
        raise ValueError(f"不正な player.backend 指定: {backend}")
    conn = sqlite3.connect(str(db_path))
    try:
        cur = conn.cursor()
        cur.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('setup.deps_shown', '1')"
        )
        cur.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('player.backend', ?)",
            (backend,),
        )
        if hwdec and hwdec.strip():
            cur.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('mpv.hwdec', ?)",
                (hwdec.strip(),),
            )
        if quality_preset and quality_preset.strip():
            qp = quality_preset.strip()
            cur.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('quality.preset', ?)",
                (qp,),
            )
            qfmt = QUALITY_PRESET_FORMATS.get(qp.lower(), qp)
            cur.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('quality.format', ?)",
                (qfmt,),
            )
        conn.commit()
        try:
            cur.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        except sqlite3.OperationalError:
            pass
    finally:
        conn.close()


def resolve_ytb_player_binary(
    override: str | None = None,
    app_binary: Path | None = None,
    repo_root: Path = ROOT,
    env: dict[str, str] | None = None,
) -> Path | None:
    """`ytb-player` 実行ファイルを明示指定 → 環境変数 → release → 同階層 → PATH 順で解決する。"""
    exe = "ytb-player.exe" if os.name == "nt" else "ytb-player"
    if override:
        p = Path(override)
        return p if p.exists() else None
    env_map = os.environ if env is None else env
    env_val = (env_map.get("YTB_PLAYER_PATH") or "").strip()
    if env_val:
        p = Path(env_val)
        if p.exists():
            return p
    rel = repo_root / "target" / "release" / exe
    if rel.exists():
        return rel
    if app_binary is not None:
        sibling = app_binary.parent / exe
        if sibling.exists():
            return sibling
    found = shutil.which("ytb-player")
    return Path(found) if found else None


def resolve_ffmpeg_bin_dir(
    override: str | None = None,
    repo_root: Path = ROOT,
) -> Path | None:
    """`ytb-player` 用の FFmpeg 共有 DLL 配置ディレクトリ（`bin/`）を解決する。"""
    if override:
        p = Path(override)
        return p if p.is_dir() else None
    host = "windows" if os.name == "nt" else "linux"
    candidate = repo_root / ".ffmpeg-cache" / host / "ffmpeg" / "bin"
    return candidate if candidate.is_dir() else None


def check_backend_available(
    backend: str,
    ytb_player_path: Path | None = None,
) -> tuple[bool, str | None]:
    """指定バックエンドのワーカーバイナリ存在を検査する。"""
    if backend == "mpv":
        if shutil.which("mpv") is None:
            return False, "mpv が PATH に見つからない"
        return True, None
    if backend == "ytb-player":
        if ytb_player_path is None or not ytb_player_path.exists():
            return (
                False,
                "ytb-player 実行ファイルが見つからない（--ytb-player-path または cargo build --release -p ytb-player が必要）",
            )
        return True, None
    return False, f"未知のバックエンド指定: {backend}"


def build_backend_extra_env(
    backend: str,
    ytb_player_path: Path | None = None,
    ffmpeg_bin: Path | None = None,
    base_env: dict[str, str] | None = None,
) -> dict[str, str]:
    """指定バックエンドの起動に必要な子プロセス追加環境変数を組み立てる。"""
    if backend != "ytb-player":
        return {}
    env_map = os.environ if base_env is None else base_env
    extra: dict[str, str] = {}
    if ytb_player_path is not None:
        extra["YTB_PLAYER_PATH"] = str(ytb_player_path)
    if ffmpeg_bin is not None:
        sep = ";" if os.name == "nt" else ":"
        existing_path = env_map.get("PATH", "")
        bin_str = str(ffmpeg_bin)
        if bin_str not in existing_path.split(sep):
            extra["PATH"] = f"{bin_str}{sep}{existing_path}" if existing_path else bin_str
        if os.name != "nt":
            lib_dir = ffmpeg_bin.parent / "lib"
            if lib_dir.is_dir():
                existing_ld = env_map.get("LD_LIBRARY_PATH", "")
                lib_str = str(lib_dir)
                if lib_str not in existing_ld.split(sep):
                    extra["LD_LIBRARY_PATH"] = f"{lib_str}{sep}{existing_ld}" if existing_ld else lib_str
    return extra


def summarize_process_tree_samples(
    samples: list[dict[str, Any]],
    logical_cpus: int | None = None,
) -> dict[str, Any]:
    """プロセスツリー時系列サンプル群から CPU 使用率・Working Set・Private Bytes を集計する。"""
    cpus = max(1, int(logical_cpus if logical_cpus is not None else (os.cpu_count() or 1)))
    if not samples:
        return {
            "sample_count": 0,
            "interval_count": 0,
            "logical_cpus": cpus,
            "total_cpu_time_delta_sec": None,
            "median_system_cpu_pct": None,
            "mean_system_cpu_pct": None,
            "max_system_cpu_pct": None,
            "median_core_cpu_pct": None,
            "mean_core_cpu_pct": None,
            "max_core_cpu_pct": None,
            "median_working_set_mib": None,
            "max_working_set_mib": None,
            "median_root_working_set_mib": None,
            "median_child_working_set_mib": None,
            "median_private_mib": None,
            "max_private_mib": None,
            "median_root_private_mib": None,
            "median_child_private_mib": None,
            "max_process_count": 0,
        }

    ws_total_list: list[float] = []
    ws_root_list: list[float] = []
    ws_child_list: list[float] = []
    priv_total_list: list[float] = []
    priv_root_list: list[float] = []
    priv_child_list: list[float] = []
    max_procs = 0

    for s in samples:
        procs = s.get("processes") or {}
        max_procs = max(max_procs, len(procs))
        r_ws = 0
        c_ws = 0
        r_priv = 0
        c_priv = 0
        for pinfo in procs.values():
            ws = int(pinfo.get("working_set_bytes") or 0)
            priv = int(pinfo.get("private_bytes") or 0)
            if pinfo.get("is_root"):
                r_ws += ws
                r_priv += priv
            else:
                c_ws += ws
                c_priv += priv
        mib = 1024 * 1024
        ws_root_list.append(r_ws / mib)
        ws_child_list.append(c_ws / mib)
        ws_total_list.append((r_ws + c_ws) / mib)
        priv_root_list.append(r_priv / mib)
        priv_child_list.append(c_priv / mib)
        priv_total_list.append((r_priv + c_priv) / mib)

    sys_cpu_list: list[float] = []
    core_cpu_list: list[float] = []
    total_cpu_delta = 0.0
    for s1, s2 in zip(samples, samples[1:]):
        dt = float(s2.get("monotonic", 0.0)) - float(s1.get("monotonic", 0.0))
        if dt <= 0.0:
            continue
        p1 = s1.get("processes") or {}
        p2 = s2.get("processes") or {}
        interval_cpu = 0.0
        matched_any = False
        for pid, info2 in p2.items():
            info1 = p1.get(pid)
            if info1 is None:
                continue
            c1 = info1.get("cpu_sec")
            c2 = info2.get("cpu_sec")
            if not isinstance(c1, (int, float)) or not isinstance(c2, (int, float)):
                continue
            dc = float(c2) - float(c1)
            if dc < 0.0:
                continue
            interval_cpu += dc
            matched_any = True
        if matched_any:
            total_cpu_delta += interval_cpu
            core_pct = (interval_cpu / dt) * 100.0
            sys_pct = (interval_cpu / (dt * cpus)) * 100.0
            core_cpu_list.append(core_pct)
            sys_cpu_list.append(sys_pct)

    def _mean_or_none(vals: list[float]) -> float | None:
        return round(float(statistics.mean(vals)), 3) if vals else None

    def _max_or_none(vals: list[float]) -> float | None:
        return round(float(max(vals)), 3) if vals else None

    return {
        "sample_count": len(samples),
        "interval_count": len(sys_cpu_list),
        "logical_cpus": cpus,
        "total_cpu_time_delta_sec": round(total_cpu_delta, 4) if sys_cpu_list else None,
        "median_system_cpu_pct": median_or_none(sys_cpu_list),
        "mean_system_cpu_pct": _mean_or_none(sys_cpu_list),
        "max_system_cpu_pct": _max_or_none(sys_cpu_list),
        "median_core_cpu_pct": median_or_none(core_cpu_list),
        "mean_core_cpu_pct": _mean_or_none(core_cpu_list),
        "max_core_cpu_pct": _max_or_none(core_cpu_list),
        "median_working_set_mib": median_or_none(ws_total_list),
        "max_working_set_mib": _max_or_none(ws_total_list),
        "median_root_working_set_mib": median_or_none(ws_root_list),
        "median_child_working_set_mib": median_or_none(ws_child_list),
        "median_private_mib": median_or_none(priv_total_list),
        "max_private_mib": _max_or_none(priv_total_list),
        "median_root_private_mib": median_or_none(priv_root_list),
        "median_child_private_mib": median_or_none(priv_child_list),
        "max_process_count": max_procs,
    }


def evaluate_phase4b_criteria(
    mpv_metrics: dict[str, Any],
    ytb_metrics: dict[str, Any],
) -> dict[str, Any]:
    """`mpv` と `ytb-player` の計測結果から Phase 4B-3 昇格判断基準の合否を判定する。"""
    checks: list[dict[str, Any]] = []
    triggers: list[str] = []

    def add_check(
        cid: str,
        label: str,
        criterion: str,
        mpv_val: Any,
        ytb_val: Any,
        status: str,
        ratio_pct: float | None = None,
        note: str = "",
    ) -> None:
        checks.append(
            {
                "id": cid,
                "label": label,
                "criterion": criterion,
                "mpv": mpv_val,
                "ytb_player": ytb_val,
                "delta_pct": ratio_pct,
                "status": status,
                "note": note,
            }
        )

    def _rel_pct(base: float | None, cand: float | None) -> float | None:
        if base is None or cand is None or base <= 0.0:
            return None
        return round(((cand - base) / base) * 100.0, 2)

    # 1. M5 待機起床（0.0 回/分）
    m5_mpv = (mpv_metrics.get("m5") or {})
    m5_ytb = (ytb_metrics.get("m5") or {})
    if m5_ytb.get("status") == "ok":
        y_val = m5_ytb.get("wakeups_per_min")
        m_val = m5_mpv.get("wakeups_per_min") if m5_mpv.get("status") == "ok" else None
        st = "PASS" if y_val == 0.0 else "FAIL"
        add_check("m5_idle", "M5 待機時起床率 (回/分)", "== 0.0 回/分", m_val, y_val, st)

    # 2. M5 一時停止中起床（watchdog 以外の起床 0.0 回/分、総起床は mpv 以下）
    m5p_mpv = (mpv_metrics.get("m5_paused") or {})
    m5p_ytb = (ytb_metrics.get("m5_paused") or {})
    if m5p_ytb.get("status") == "ok":
        y_by = m5p_ytb.get("by_worker") or {}
        m_by = (m5p_mpv.get("by_worker") or {}) if m5p_mpv.get("status") == "ok" else {}
        y_win = float(m5p_ytb.get("window_sec") or 180.0)
        m_win = float(m5p_mpv.get("window_sec") or 180.0) if m5p_mpv.get("status") == "ok" else 180.0
        y_non_wd = sum(int(v) for k, v in y_by.items() if k != "spawn_emitter_watchdog")
        m_non_wd = sum(int(v) for k, v in m_by.items() if k != "spawn_emitter_watchdog")
        y_non_wd_rate = round(y_non_wd / (y_win / 60.0), 3) if y_win > 0 else 0.0
        m_non_wd_rate = round(m_non_wd / (m_win / 60.0), 3) if m5p_mpv.get("status") == "ok" and m_win > 0 else None
        y_total = m5p_ytb.get("wakeups_per_min")
        m_total = m5p_mpv.get("wakeups_per_min") if m5p_mpv.get("status") == "ok" else None
        # watchdog 以外の起床が 0.0 かつ総起床が mpv 以下（mpv 未計測時は総起床 0.0）なら PASS
        if m_total is not None and isinstance(y_total, (int, float)):
            st = "PASS" if (y_non_wd_rate == 0.0 and float(y_total) <= float(m_total)) else "FAIL"
            note = f"総起床(BE watchdog 含): mpv={m_total}/min, ytb={y_total}/min"
        else:
            st = "PASS" if (y_non_wd_rate == 0.0 and y_total == 0.0) else "FAIL"
            note = f"総起床: {y_total}/min"
        add_check(
            "m5_paused",
            "M5 一時停止時起床率・非監視 (回/分)",
            "非 watchdog == 0.0 かつ総起床 <= mpv",
            m_non_wd_rate,
            y_non_wd_rate,
            st,
            note=note,
        )

    # 3. 単発 M4 TTFF（+10% または +100ms 以内）
    m4_mpv = (mpv_metrics.get("m4") or {})
    m4_ytb = (ytb_metrics.get("m4") or {})
    if m4_mpv.get("status") == "ok" and m4_ytb.get("status") == "ok":
        m_val = m4_mpv.get("median_ttff_ms")
        y_val = m4_ytb.get("median_ttff_ms")
        if isinstance(m_val, (int, float)) and isinstance(y_val, (int, float)):
            limit = max(float(m_val) * 1.10, float(m_val) + 100.0)
            st = "PASS" if float(y_val) <= limit else "FAIL"
            add_check(
                "m4_ttff",
                "M4 単発再生 TTFF 中央値 (ms)",
                "mpv +10% または +100ms 以内",
                m_val,
                y_val,
                st,
                ratio_pct=_rel_pct(float(m_val), float(y_val)),
                note=f"上限 {round(limit, 1)} ms",
            )
        else:
            add_check(
                "m4_ttff",
                "M4 単発再生 TTFF 中央値 (ms)",
                "mpv +10% または +100ms 以内",
                m_val,
                y_val,
                "FAIL",
                note="計測値欠損",
            )

    # 4. 連続再生キュー切替 TTFF（Phase 4B-4 #352 比較基準）
    qs_mpv = (mpv_metrics.get("queue_switch") or {})
    qs_ytb = (ytb_metrics.get("queue_switch") or {})
    if qs_mpv.get("status") == "ok" or qs_ytb.get("status") == "ok":
        m_val = qs_mpv.get("median_ttff_ms") if qs_mpv.get("status") == "ok" else None
        y_val = qs_ytb.get("median_ttff_ms") if qs_ytb.get("status") == "ok" else None
        add_check(
            "queue_switch_ttff",
            "連続再生キュー切替 TTFF (ms, loadfile)",
            "参考基準値（#352 比較用）",
            m_val,
            y_val,
            "INFO",
            ratio_pct=_rel_pct(
                float(m_val) if isinstance(m_val, (int, float)) else None,
                float(y_val) if isinstance(y_val, (int, float)) else None,
            ),
        )

    # 5. 単窓・4 窓 CPU / Working Set / Private Bytes（+15% 以内）
    for key, title in (("play_1w", "単窓再生"), ("play_4w", "4 窓再生")):
        mp = mpv_metrics.get(key) or {}
        yp = ytb_metrics.get(key) or {}
        if mp.get("status") == "ok" and yp.get("status") == "ok":
            for field, label in (
                ("median_system_cpu_pct", f"{title} システム CPU (%)"),
                ("median_working_set_mib", f"{title} Working Set (MiB)"),
                ("median_private_mib", f"{title} Private Bytes (MiB)"),
            ):
                m_val = mp.get(field)
                y_val = yp.get(field)
                if isinstance(m_val, (int, float)) and isinstance(y_val, (int, float)):
                    limit = float(m_val) * 1.15
                    st = "PASS" if float(y_val) <= limit else "FAIL"
                    add_check(
                        f"{key}_{field}",
                        label,
                        "mpv +15% 以内",
                        m_val,
                        y_val,
                        st,
                        ratio_pct=_rel_pct(float(m_val), float(y_val)),
                        note=f"上限 {round(limit, 2)}",
                    )
                else:
                    add_check(
                        f"{key}_{field}",
                        label,
                        "mpv +15% 以内",
                        m_val,
                        y_val,
                        "FAIL",
                        note="計測値欠損",
                    )

    # 6. 4 窓フレームドロップ率（<= 1.0%、超過時はゼロコピー D3D11 共有再検討トリガ）
    p4_mpv = mpv_metrics.get("play_4w") or {}
    p4_ytb = ytb_metrics.get("play_4w") or {}
    if p4_ytb.get("status") == "ok":
        m_val = p4_mpv.get("overall_drop_rate_pct") if p4_mpv.get("status") == "ok" else None
        y_val = p4_ytb.get("overall_drop_rate_pct")
        if isinstance(y_val, (int, float)):
            if float(y_val) <= 1.0:
                add_check(
                    "play_4w_drop_rate",
                    "4 窓再生 フレームドロップ率 (%)",
                    "<= 1.0%",
                    m_val,
                    y_val,
                    "PASS",
                )
            else:
                triggers.append("zero_copy_d3d11_frame_drop")
                add_check(
                    "play_4w_drop_rate",
                    "4 窓再生 フレームドロップ率 (%)",
                    "<= 1.0%",
                    m_val,
                    y_val,
                    "TRIGGER",
                    note="ゼロコピー D3D11 共有再検討トリガ発火",
                )
        else:
            add_check(
                "play_4w_drop_rate",
                "4 窓再生 フレームドロップ率 (%)",
                "<= 1.0%",
                m_val,
                None,
                "FAIL",
                note="フレームドロップ率を取得できなかった（計測値欠損）",
            )

    # 7. いずれかの指標が status == "error"、または昇格必須指標が skipped / 片側欠落なら
    # 黙って除外せずフェイルクローズで FAIL を記録
    for key, label, required_pair in (
        ("m5", "M5 待機時起床率", True),
        ("m5_paused", "M5 一時停止時起床率", True),
        ("m4", "M4 単発再生 TTFF", True),
        ("queue_switch", "連続再生キュー切替 TTFF", False),
        ("play_1w", "単窓再生", True),
        ("play_4w", "4 窓再生", True),
    ):
        if key not in mpv_metrics and key not in ytb_metrics:
            continue
        mp = mpv_metrics.get(key) or {}
        yp = ytb_metrics.get(key) or {}
        mp_st = mp.get("status")
        yp_st = yp.get("status")
        issues: list[str] = []
        if mp_st == "error":
            issues.append(f"mpv={mp.get('error') or 'error'}")
        if yp_st == "error":
            issues.append(f"ytb-player={yp.get('error') or 'error'}")
        if required_pair:
            if mp_st != "ok" and mp_st != "error":
                issues.append(f"mpv={mp_st or 'missing'}")
            if yp_st != "ok" and yp_st != "error":
                issues.append(f"ytb-player={yp_st or 'missing'}")
        if issues:
            add_check(
                f"{key}_error",
                f"{label}（未完走・計測エラー）",
                "両バックエンド正常完走",
                mp_st or "missing",
                yp_st or "missing",
                "FAIL",
                note="; ".join(issues),
            )

    evaluated = [c for c in checks if c["status"] in ("PASS", "FAIL", "TRIGGER")]
    failed = [c for c in checks if c["status"] == "FAIL"]
    return {
        "overall_passed": bool(evaluated) and not failed and not triggers,
        "failed_count": len(failed),
        "trigger_count": len(triggers),
        "triggers": triggers,
        "checks": checks,
    }


def parse_linux_smaps_rollup_pss_bytes(text: str) -> int:
    """`/proc/<pid>/smaps_rollup` の `Pss:` 行をバイト数へ変換する。"""
    m = re.search(r"^Pss:\s+(\d+)\s+kB\s*$", text, re.MULTILINE)
    if not m:
        return 0
    return int(m.group(1)) * 1024


def parse_windows_memory_json(text: str) -> dict[str, Any]:
    """Windows PowerShell メモリ集計 JSON 出力を正規化する。"""
    data = json.loads(text)
    if not isinstance(data, dict):
        raise ValueError("Windows メモリ出力がオブジェクトでない")
    raw_pids = data.get("pids") or []
    if isinstance(raw_pids, int):
        pids = [raw_pids]
    elif isinstance(raw_pids, list):
        pids = [int(p) for p in raw_pids if p is not None]
    else:
        pids = []
    ws_bytes = int(data.get("working_set_bytes") or 0)
    priv_bytes = int(data.get("private_bytes") or 0)
    return {
        "process_count": int(data.get("process_count") or 0),
        "pids": pids,
        "working_set_bytes": ws_bytes,
        "private_bytes": priv_bytes,
        "working_set_mib": round(ws_bytes / (1024 * 1024), 2),
        "private_mib": round(priv_bytes / (1024 * 1024), 2),
    }


def seed_channels_db(db_path: Path, channel_ids: list[str]) -> None:
    """M2 用に既存の移行済み `yt-browser.db` へ購読チャンネル群を投入する。"""
    conn = sqlite3.connect(str(db_path))
    try:
        cur = conn.cursor()
        cur.execute("DELETE FROM videos")
        cur.execute("DELETE FROM channels")
        cur.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('setup.deps_shown', '1')"
        )
        base_time = datetime(2026, 1, 1, 0, 0, 0, tzinfo=timezone.utc).isoformat()
        for idx, ch_id in enumerate(channel_ids):
            cur.execute(
                """
                INSERT INTO channels (
                    channel_id, title, thumbnail_url, subscribed_at,
                    last_polled_at, rss_etag, rss_last_modified
                ) VALUES (?, ?, NULL, ?, NULL, NULL, NULL)
                """,
                (ch_id, f"M2 Channel {idx + 1:02d}", base_time),
            )
        conn.commit()
    finally:
        conn.close()


def seed_feed_db(db_path: Path, count: int = 500, channel_count: int = 20) -> None:
    """既存の移行済み `yt-browser.db` へ固定の 500 件フィード行を投入する。

    `setup.deps_shown = 1` を設定してウィザードを抑止し、`ingested = 1`・
    `kind_state = 1`・`meta_checked = 1` で背景メタ解決を抑止する。
    """
    conn = sqlite3.connect(str(db_path))
    try:
        cur = conn.cursor()
        cur.execute("DELETE FROM videos")
        cur.execute("DELETE FROM channels")
        cur.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('setup.deps_shown', '1')"
        )
        base_time = datetime(2026, 1, 1, 0, 0, 0, tzinfo=timezone.utc)
        for ch_idx in range(channel_count):
            ch_id = f"UCBENCH{ch_idx:017d}"
            cur.execute(
                """
                INSERT INTO channels (channel_id, title, thumbnail_url, subscribed_at, last_polled_at)
                VALUES (?, ?, NULL, ?, ?)
                """,
                (
                    ch_id,
                    f"Benchmark Channel {ch_idx + 1:02d}",
                    base_time.isoformat(),
                    base_time.isoformat(),
                ),
            )
        for idx in range(count):
            ch_idx = idx % channel_count
            ch_id = f"UCBENCH{ch_idx:017d}"
            vid = f"BV{idx:09d}"
            pub = (base_time + timedelta(minutes=idx)).isoformat()
            cur.execute(
                """
                INSERT INTO videos (
                    video_id, channel_id, channel_title, title, thumbnail_url,
                    published_at, duration_sec, kind, is_read, first_seen_at,
                    ingested, kind_state, meta_checked
                ) VALUES (?, ?, ?, ?, ?, ?, ?, 'video', 0, ?, 1, 1, 1)
                """,
                (
                    vid,
                    ch_id,
                    f"Benchmark Channel {ch_idx + 1:02d}",
                    f"Benchmark Video #{idx + 1:03d} — Sample Title for 500-Row Render Measurement",
                    f"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='160' height='90'%3E%3Crect width='160' height='90' fill='%23334'/%3E%3C/svg%3E",
                    pub,
                    600 + (idx % 1200),
                    pub,
                ),
            )
        conn.commit()
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# M2 用ローカル Wire バイト計測プロキシ（HTTP / HTTPS CONNECT 両対応）
# ---------------------------------------------------------------------------


class _WireStats:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.rx_bytes = 0
        self.tx_bytes = 0
        self.connections = 0

    def add(self, rx: int = 0, tx: int = 0, conn: int = 0) -> None:
        with self._lock:
            self.rx_bytes += rx
            self.tx_bytes += tx
            self.connections += conn

    def reset(self) -> dict[str, int]:
        with self._lock:
            snap = {
                "rx_bytes": self.rx_bytes,
                "tx_bytes": self.tx_bytes,
                "connections": self.connections,
            }
            self.rx_bytes = 0
            self.tx_bytes = 0
            self.connections = 0
            return snap


class _ProxyServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, server_address: tuple[str, int], stats: _WireStats) -> None:
        self.stats = stats
        super().__init__(server_address, _ProxyHandler)


class _ProxyHandler(socketserver.BaseRequestHandler):
    def handle(self) -> None:
        server: _ProxyServer = self.server  # type: ignore[assignment]
        client: socket.socket = self.request
        client.settimeout(30.0)
        buf = bytearray()
        while b"\r\n\r\n" not in buf:
            try:
                chunk = client.recv(8192)
            except OSError:
                return
            if not chunk:
                return
            buf += chunk
            if len(buf) > 65536:
                return
        head, _, rest = bytes(buf).partition(b"\r\n\r\n")
        first_line = head.split(b"\r\n", 1)[0].decode("latin-1", errors="replace")
        parts = first_line.split()
        if len(parts) < 3:
            return
        method, target, _proto = parts[0], parts[1], parts[2]
        server.stats.add(conn=1)

        if method.upper() == "CONNECT":
            host, _, port_str = target.partition(":")
            port = int(port_str) if port_str.isdigit() else 443
            try:
                upstream = socket.create_connection((host, port), timeout=15.0)
            except OSError:
                try:
                    client.sendall(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
                except OSError:
                    pass
                return
            try:
                client.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                if rest:
                    server.stats.add(tx=len(rest))
                    upstream.sendall(rest)
                self._relay(client, upstream, server.stats)
            except OSError:
                return
            finally:
                upstream.close()
        else:
            parsed = urllib.request.urlparse(target)
            host = parsed.hostname
            port = parsed.port or 80
            if not host:
                return
            path = parsed.path or "/"
            if parsed.query:
                path += "?" + parsed.query
            lines = head.split(b"\r\n")
            lines[0] = f"{method} {path} HTTP/1.1".encode("ascii")
            rebuilt = b"\r\n".join(lines) + b"\r\n\r\n" + rest
            try:
                upstream = socket.create_connection((host, port), timeout=15.0)
            except OSError:
                try:
                    client.sendall(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
                except OSError:
                    pass
                return
            try:
                server.stats.add(tx=len(rebuilt))
                upstream.sendall(rebuilt)
                self._relay(client, upstream, server.stats)
            except OSError:
                return
            finally:
                upstream.close()

    @staticmethod
    def _relay(client: socket.socket, upstream: socket.socket, stats: _WireStats) -> None:
        # ブロッキングタイムアウトを維持したまま select で読み取りを多重化し、
        # 大容量応答時の sendall で BlockingIOError による途中切断を防ぐ。
        client.settimeout(15.0)
        upstream.settimeout(15.0)
        sockets = [client, upstream]
        while True:
            try:
                readable, _, exceptional = select.select(sockets, [], sockets, 15.0)
            except OSError:
                break
            if exceptional or not readable:
                break
            for s in readable:
                try:
                    data = s.recv(65536)
                except OSError:
                    return
                if not data:
                    return
                try:
                    if s is client:
                        stats.add(tx=len(data))
                        upstream.sendall(data)
                    else:
                        # upstream から受信完了したバイト数をクライアント送出前に加算し、
                        # クライアントの read 完了を happens-before 境界として rx_bytes 欠落を防ぐ。
                        stats.add(rx=len(data))
                        client.sendall(data)
                except OSError:
                    return


class WireCountingProxy:
    """バックグラウンドスレッドで動くローカル Wire バイト計測プロキシ。"""

    def __init__(self) -> None:
        self.stats = _WireStats()
        self._server = _ProxyServer(("127.0.0.1", 0), self.stats)
        self.port: int = self._server.server_address[1]
        self.url: str = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def __enter__(self) -> "WireCountingProxy":
        self._thread.start()
        return self

    def __exit__(self, *_exc: Any) -> None:
        self._server.shutdown()
        self._server.server_close()


# ---------------------------------------------------------------------------
# OS 固有ヘルパ（ウィンドウ最小化・プロセスツリーメモリ取得）
# ---------------------------------------------------------------------------


def release_binary_path(override: str | None = None, target: str = "gpui") -> Path:
    del target
    if override:
        return Path(override).resolve()
    name = "yt-browser.exe" if os.name == "nt" else "yt-browser"
    return ROOT / "target" / "release" / name


def minimize_process_windows(pid: int) -> bool:
    """対象 PID のトップレベルウィンドウを最小化する。"""
    if os.name == "nt":
        try:
            user32 = ctypes.windll.user32  # type: ignore[attr-defined]
            sw_minimize = 6
            found = False

            @ctypes.WINFUNCTYPE(ctypes.c_bool, ctypes.c_void_p, ctypes.c_void_p)
            def enum_cb(hwnd: int, _lparam: int) -> bool:
                nonlocal found
                win_pid = ctypes.c_ulong(0)
                user32.GetWindowThreadProcessId(hwnd, ctypes.byref(win_pid))
                if win_pid.value == pid and user32.IsWindowVisible(hwnd):
                    user32.ShowWindow(hwnd, sw_minimize)
                    found = True
                return True

            user32.EnumWindows(enum_cb, 0)
            return found
        except Exception:
            return False
    else:
        if shutil.which("xdotool"):
            res = subprocess.run(
                ["xdotool", "search", "--pid", str(pid), "windowminimize"],
                capture_output=True,
                text=True,
            )
            return res.returncode == 0
        return False


def sample_tree_memory_windows(root_pid: int) -> dict[str, Any]:
    """Windows で親 PID と全子孫（mpv 等含む）の WorkingSet64 / PrivateMemorySize64 を合算する。"""
    ps_script = f"""
$rootPid = {root_pid}
$all = Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId
$childrenMap = @{{}}
foreach ($p in $all) {{
    $ppid = [int]$p.ParentProcessId
    if (-not $childrenMap.ContainsKey($ppid)) {{ $childrenMap[$ppid] = @() }}
    $childrenMap[$ppid] += [int]$p.ProcessId
}}
$queue = New-Object System.Collections.Generic.Queue[int]
$visited = New-Object System.Collections.Generic.HashSet[int]
$queue.Enqueue($rootPid)
[void]$visited.Add($rootPid)
while ($queue.Count -gt 0) {{
    $cur = $queue.Dequeue()
    if ($childrenMap.ContainsKey($cur)) {{
        foreach ($c in $childrenMap[$cur]) {{
            if ($visited.Add($c)) {{ $queue.Enqueue($c) }}
        }}
    }}
}}
$pids = @($visited)
$procs = @(Get-Process -Id $pids -ErrorAction SilentlyContinue | Where-Object {{ $_ -ne $null }})
$ws = if ($procs.Count -gt 0) {{ ($procs | Measure-Object -Property WorkingSet64 -Sum).Sum }} else {{ 0 }}
$priv = if ($procs.Count -gt 0) {{ ($procs | Measure-Object -Property PrivateMemorySize64 -Sum).Sum }} else {{ 0 }}
[PSCustomObject]@{{
    process_count = $procs.Count
    pids = @($procs | ForEach-Object {{ $_.Id }})
    working_set_bytes = [int64]($ws)
    private_bytes = [int64]($priv)
}} | ConvertTo-Json -Compress
"""
    res = subprocess.run(
        ["powershell", "-NoProfile", "-Command", ps_script],
        capture_output=True,
        text=True,
        check=True,
    )
    return parse_windows_memory_json(res.stdout.strip())


def sample_tree_memory_linux(root_pid: int) -> dict[str, Any]:
    """Linux で親 PID と全子孫（mpv 等含む）の `/proc/<pid>/smaps_rollup` PSS を合算する。"""
    children_map: dict[int, list[int]] = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        try:
            stat = (entry / "stat").read_text(encoding="utf-8", errors="ignore")
            rparen = stat.rfind(")")
            if rparen < 0:
                continue
            fields = stat[rparen + 2 :].split()
            ppid = int(fields[1])
            children_map.setdefault(ppid, []).append(pid)
        except OSError:
            continue

    visited: set[int] = set()
    queue = [root_pid]
    while queue:
        cur = queue.pop(0)
        if cur in visited:
            continue
        visited.add(cur)
        for child in children_map.get(cur, []):
            if child not in visited:
                queue.append(child)

    total_pss = 0
    alive_pids: list[int] = []
    for pid in sorted(visited):
        rollup = Path(f"/proc/{pid}/smaps_rollup")
        try:
            text = rollup.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            continue
        alive_pids.append(pid)
        total_pss += parse_linux_smaps_rollup_pss_bytes(text)

    return {
        "process_count": len(alive_pids),
        "pids": alive_pids,
        "pss_bytes": total_pss,
        "pss_mib": round(total_pss / (1024 * 1024), 2),
    }


def sample_tree_memory(root_pid: int) -> dict[str, Any]:
    if os.name == "nt":
        return sample_tree_memory_windows(root_pid)
    return sample_tree_memory_linux(root_pid)


def _sample_process_tree_windows_ctypes(root_pid: int) -> dict[str, Any]:
    """Windows の Win32 API（ctypes）で親 PID と全子孫の CPU 時間・Working Set・Private Bytes を取得する。"""
    from ctypes import wintypes

    TH32CS_SNAPPROCESS = 0x00000002
    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    PROCESS_VM_READ = 0x0010
    INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value

    class PROCESSENTRY32W(ctypes.Structure):
        _fields_ = [
            ("dwSize", wintypes.DWORD),
            ("cntUsage", wintypes.DWORD),
            ("th32ProcessID", wintypes.DWORD),
            ("th32DefaultHeapID", ctypes.c_size_t),
            ("th32ModuleID", wintypes.DWORD),
            ("cntThreads", wintypes.DWORD),
            ("th32ParentProcessID", wintypes.DWORD),
            ("pcPriClassBase", ctypes.c_long),
            ("dwFlags", wintypes.DWORD),
            ("szExeFile", ctypes.c_wchar * 260),
        ]

    class FILETIME(ctypes.Structure):
        _fields_ = [
            ("dwLowDateTime", wintypes.DWORD),
            ("dwHighDateTime", wintypes.DWORD),
        ]

    class PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
        _fields_ = [
            ("cb", wintypes.DWORD),
            ("PageFaultCount", wintypes.DWORD),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
            ("PrivateUsage", ctypes.c_size_t),
        ]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
    kernel32.CreateToolhelp32Snapshot.restype = ctypes.c_void_p
    kernel32.Process32FirstW.argtypes = [ctypes.c_void_p, ctypes.POINTER(PROCESSENTRY32W)]
    kernel32.Process32FirstW.restype = wintypes.BOOL
    kernel32.Process32NextW.argtypes = [ctypes.c_void_p, ctypes.POINTER(PROCESSENTRY32W)]
    kernel32.Process32NextW.restype = wintypes.BOOL
    kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel32.OpenProcess.restype = ctypes.c_void_p
    kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
    kernel32.CloseHandle.restype = wintypes.BOOL
    kernel32.GetProcessTimes.argtypes = [
        ctypes.c_void_p,
        ctypes.POINTER(FILETIME),
        ctypes.POINTER(FILETIME),
        ctypes.POINTER(FILETIME),
        ctypes.POINTER(FILETIME),
    ]
    kernel32.GetProcessTimes.restype = wintypes.BOOL
    kernel32.K32GetProcessMemoryInfo.argtypes = [
        ctypes.c_void_p,
        ctypes.POINTER(PROCESS_MEMORY_COUNTERS_EX),
        wintypes.DWORD,
    ]
    kernel32.K32GetProcessMemoryInfo.restype = wintypes.BOOL

    children_map: dict[int, list[int]] = {}
    names: dict[int, str] = {}
    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap and snap != INVALID_HANDLE_VALUE:
        try:
            entry = PROCESSENTRY32W()
            entry.dwSize = ctypes.sizeof(PROCESSENTRY32W)
            ok = kernel32.Process32FirstW(snap, ctypes.byref(entry))
            while ok:
                pid = int(entry.th32ProcessID)
                ppid = int(entry.th32ParentProcessID)
                names[pid] = entry.szExeFile
                children_map.setdefault(ppid, []).append(pid)
                ok = kernel32.Process32NextW(snap, ctypes.byref(entry))
        finally:
            kernel32.CloseHandle(snap)

    visited: set[int] = set()
    queue = [root_pid]
    while queue:
        cur = queue.pop(0)
        if cur in visited:
            continue
        visited.add(cur)
        for child in children_map.get(cur, []):
            if child not in visited:
                queue.append(child)

    ts = time.monotonic()
    processes: dict[int, dict[str, Any]] = {}
    for pid in sorted(visited):
        handle = kernel32.OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, False, pid
        )
        if not handle:
            handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
        if not handle:
            continue
        try:
            ct, et, kt, ut = FILETIME(), FILETIME(), FILETIME(), FILETIME()
            cpu_sec: float | None = None
            if kernel32.GetProcessTimes(
                handle, ctypes.byref(ct), ctypes.byref(et), ctypes.byref(kt), ctypes.byref(ut)
            ):
                k_ticks = (kt.dwHighDateTime << 32) | kt.dwLowDateTime
                u_ticks = (ut.dwHighDateTime << 32) | ut.dwLowDateTime
                cpu_sec = (k_ticks + u_ticks) / 10_000_000.0
            pmc = PROCESS_MEMORY_COUNTERS_EX()
            pmc.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS_EX)
            ws_bytes = 0
            priv_bytes = 0
            if kernel32.K32GetProcessMemoryInfo(handle, ctypes.byref(pmc), pmc.cb):
                ws_bytes = int(pmc.WorkingSetSize)
                priv_bytes = int(pmc.PrivateUsage)
            processes[pid] = {
                "name": names.get(pid, ""),
                "is_root": pid == root_pid,
                "cpu_sec": cpu_sec,
                "working_set_bytes": ws_bytes,
                "private_bytes": priv_bytes,
            }
        finally:
            kernel32.CloseHandle(handle)

    return {"monotonic": ts, "root_pid": root_pid, "processes": processes}


def _sample_process_tree_linux(root_pid: int) -> dict[str, Any]:
    """Linux の `/proc` から親 PID と全子孫の CPU 時間・メモリを取得する。"""
    clk_tck = float(os.sysconf("SC_CLK_TCK")) if hasattr(os, "sysconf") else 100.0
    children_map: dict[int, list[int]] = {}
    stat_map: dict[int, tuple[str, float]] = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        try:
            stat = (entry / "stat").read_text(encoding="utf-8", errors="ignore")
            lparen = stat.find("(")
            rparen = stat.rfind(")")
            if lparen < 0 or rparen < 0:
                continue
            name = stat[lparen + 1 : rparen]
            fields = stat[rparen + 2 :].split()
            ppid = int(fields[1])
            utime = int(fields[11])
            stime = int(fields[12])
            children_map.setdefault(ppid, []).append(pid)
            stat_map[pid] = (name, (utime + stime) / clk_tck)
        except (OSError, ValueError, IndexError):
            continue

    visited: set[int] = set()
    queue = [root_pid]
    while queue:
        cur = queue.pop(0)
        if cur in visited:
            continue
        visited.add(cur)
        for child in children_map.get(cur, []):
            if child not in visited:
                queue.append(child)

    ts = time.monotonic()
    processes: dict[int, dict[str, Any]] = {}
    for pid in sorted(visited):
        if pid not in stat_map:
            continue
        name, cpu_sec = stat_map[pid]
        rss_bytes = 0
        priv_bytes = 0
        try:
            status = Path(f"/proc/{pid}/status").read_text(encoding="utf-8", errors="ignore")
            m_rss = re.search(r"^VmRSS:\s+(\d+)\s+kB", status, re.MULTILINE)
            m_anon = re.search(r"^RssAnon:\s+(\d+)\s+kB", status, re.MULTILINE)
            if m_rss:
                rss_bytes = int(m_rss.group(1)) * 1024
            if m_anon:
                priv_bytes = int(m_anon.group(1)) * 1024
            else:
                priv_bytes = rss_bytes
        except OSError:
            pass
        processes[pid] = {
            "name": name,
            "is_root": pid == root_pid,
            "cpu_sec": cpu_sec,
            "working_set_bytes": rss_bytes,
            "private_bytes": priv_bytes,
        }
    return {"monotonic": ts, "root_pid": root_pid, "processes": processes}


def sample_process_tree_snapshot(root_pid: int) -> dict[str, Any]:
    """親 PID と全子孫の CPU 時間・メモリ 1 サンプルを取得する。"""
    if os.name == "nt":
        return _sample_process_tree_windows_ctypes(root_pid)
    return _sample_process_tree_linux(root_pid)


# ---------------------------------------------------------------------------
# 隔離リリースアプリ起動・待機ヘルパ
# ---------------------------------------------------------------------------


def _kill_perf_tree(proc: subprocess.Popen[Any]) -> None:
    """起動したベンチマーク対象プロセスと全子プロセス（mpv / WebView 等）を確実に終了する。

    POSIX 環境では `_launch_perf_app` が `start_new_session=True` で起動した
    プロセスグループ全体へ SIGTERM → SIGKILL を送り、`mpv` 孤児プロセスの残留を防ぐ。
    """
    if proc.poll() is not None:
        if os.name != "nt":
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError, OSError):
                pass
        return
    if os.name == "nt":
        subprocess.run(
            ["taskkill", "/PID", str(proc.pid), "/T", "/F"],
            capture_output=True,
        )
        try:
            proc.wait(timeout=5)
        except (subprocess.TimeoutExpired, OSError):
            pass
    else:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
            proc.wait(timeout=10)
        except (subprocess.TimeoutExpired, ProcessLookupError, PermissionError, OSError):
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError, OSError):
                try:
                    proc.kill()
                except OSError:
                    pass
            try:
                proc.wait(timeout=5)
            except (subprocess.TimeoutExpired, OSError):
                pass
        # 親が SIGTERM で即死した後にプロセスグループへ残った子プロセス（SIGTERM 遅延・無視）も確実に回収する
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError, OSError):
            pass


def _launch_perf_app(
    binary: Path,
    data_dir: Path,
    perf_log_file: Path,
    extra_env: dict[str, str] | None = None,
) -> subprocess.Popen[str]:
    env = os.environ.copy()
    env["YB_PERF_LOG"] = "1"
    env["YB_PERF_LOG_FILE"] = str(perf_log_file)
    env["YB_PERF_DATA_DIR"] = str(data_dir)
    env.setdefault("YB_DEV_NO_NM", "1")
    if extra_env:
        env.update(extra_env)
    kwargs: dict[str, Any] = {
        "env": env,
        "stdout": subprocess.DEVNULL,
        "stderr": subprocess.DEVNULL,
        "text": True,
    }
    if os.name != "nt":
        kwargs["start_new_session"] = True
    return subprocess.Popen([str(binary)], **kwargs)


def _wait_for_perf_event(
    perf_log_file: Path,
    predicate: Any,
    timeout_sec: float = 30.0,
    proc: subprocess.Popen[str] | None = None,
) -> tuple[bool, list[dict[str, Any]]]:
    """条件を満たす perf レコードの出現を待つ。`(到達したか, 取得済みレコード)` を返す。"""
    deadline = time.monotonic() + timeout_sec
    last_records: list[dict[str, Any]] = []
    while time.monotonic() < deadline:
        if perf_log_file.exists():
            text = perf_log_file.read_text(encoding="utf-8", errors="ignore")
            last_records = parse_perf_jsonl(text)
            if any(predicate(r) for r in last_records):
                return True, last_records
        if proc is not None and proc.poll() is not None:
            if perf_log_file.exists():
                text = perf_log_file.read_text(encoding="utf-8", errors="ignore")
                last_records = parse_perf_jsonl(text)
                if any(predicate(r) for r in last_records):
                    return True, last_records
            return False, last_records
        time.sleep(0.1)
    return False, last_records


def _bootstrap_db(binary: Path, data_dir: Path, log_file: Path, timeout_sec: float = 30.0) -> Path | None:
    """アプリ自身のマイグレーションを実行して空 DB を生成する。"""
    proc = _launch_perf_app(binary, data_dir, log_file)
    try:
        reached, _ = _wait_for_perf_event(
            log_file,
            lambda r: r.get("event") == "startup"
            and (r.get("data") or {}).get("phase") == "db_ready",
            timeout_sec=timeout_sec,
            proc=proc,
        )
        if not reached:
            return None
    finally:
        _kill_perf_tree(proc)
        time.sleep(1.0)
    db_path = data_dir / "yt-browser.db"
    return db_path if db_path.exists() else None


# ---------------------------------------------------------------------------
# 各メトリクス計測実装（M1〜M7）
# ---------------------------------------------------------------------------


def measure_m1(binary: Path, skip_build: bool = False, target: str = "gpui") -> dict[str, Any]:
    """M1: release ビルド後の strip 済みバイナリ容量と `cargo bloat --release -n 30`。"""
    del target
    if not skip_build:
        subprocess.run(
            ["cargo", "build", "--release", "--locked", "-p", "ytb-gpui", "--bin", "yt-browser"],
            cwd=str(ROOT),
            check=True,
        )
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    size_bytes = binary.stat().st_size
    bloat_output: str | None = None
    bloat_note: str | None = None
    if shutil.which("cargo-bloat") is not None:
        bloat_cmd = ["cargo", "bloat", "--release", "-p", "ytb-gpui", "--bin", "yt-browser", "-n", "30"]
        res = subprocess.run(
            bloat_cmd,
            cwd=str(ROOT),
            capture_output=True,
            text=True,
        )
        if res.returncode == 0:
            bloat_output = res.stdout.strip()
        else:
            bloat_note = f"cargo bloat 実行失敗 (code={res.returncode}): {res.stderr.strip()[:200]}"
    else:
        bloat_note = "cargo-bloat 未導入（`cargo install cargo-bloat` で有効化可能）"

    return {
        "status": "ok",
        "binary_path": str(binary),
        "size_bytes": size_bytes,
        "size_mib": round(size_bytes / (1024 * 1024), 3),
        "cargo_bloat_top30": bloat_output,
        "cargo_bloat_note": bloat_note,
    }


def _measure_m2_mock(runs: int, channels: list[str], search_query: str) -> dict[str, Any]:
    """オフライン検証用のローカルモック HTTP サーバ＋WireCountingProxy 計測。"""
    sample_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<feed xmlns="http://www.w3.org/2005/Atom">'
        + "".join(
            f"<entry><id>yt:video:VID{i:08d}</id><title>Sample Video Title {i}</title>"
            f"<published>2026-01-01T00:{i:02d}:00+00:00</published></entry>"
            for i in range(15)
        )
        + "</feed>"
    ).encode("utf-8")
    sample_search = json.dumps(
        {
            "items": [
                {"videoId": f"SRC{i:08d}", "title": f"Search Result {i}" * 4}
                for i in range(20)
            ]
        }
    ).encode("utf-8")

    class _MockHandler(socketserver.BaseRequestHandler):
        def handle(self) -> None:
            req = self.request.recv(4096).decode("latin-1", errors="ignore")
            body = sample_search if "/search" in req else sample_xml
            ctype = "application/json" if "/search" in req else "application/atom+xml"
            resp = (
                f"HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\n"
                f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n"
            ).encode("ascii") + body
            self.request.sendall(resp)

    class _MockTcp(socketserver.ThreadingMixIn, socketserver.TCPServer):
        allow_reuse_address = True
        daemon_threads = True

    mock_server = _MockTcp(("127.0.0.1", 0), _MockHandler)
    mock_port = mock_server.server_address[1]
    mock_base = f"http://127.0.0.1:{mock_port}"
    mock_thread = threading.Thread(target=mock_server.serve_forever, daemon=True)
    mock_thread.start()

    run_results: list[dict[str, Any]] = []
    try:
        with WireCountingProxy() as proxy:
            opener = urllib.request.build_opener(
                urllib.request.ProxyHandler({"http": proxy.url, "https": proxy.url})
            )
            for run_idx in range(runs):
                proxy.stats.reset()
                rss_ok = 0
                rss_err = 0
                body_total = 0
                for ch in channels:
                    url = f"{mock_base}/feeds/videos.xml?channel_id={ch}"
                    req = urllib.request.Request(
                        url,
                        headers={"User-Agent": "yt-browser-bench/0.13", "Accept-Encoding": "identity"},
                    )
                    try:
                        with opener.open(req, timeout=15) as r:
                            body_total += len(r.read())
                            rss_ok += 1
                    except (urllib.error.URLError, OSError):
                        rss_err += 1
                search_url = f"{mock_base}/search?q={urllib.request.quote(search_query)}"
                search_ok = False
                req = urllib.request.Request(
                    search_url,
                    headers={"User-Agent": "yt-browser-bench/0.13", "Accept-Encoding": "identity"},
                )
                try:
                    with opener.open(req, timeout=15) as r:
                        body_total += len(r.read())
                        search_ok = True
                except (urllib.error.URLError, OSError):
                    search_ok = False
                wire = proxy.stats.reset()
                run_results.append(
                    {
                        "run": run_idx + 1,
                        "rss_ok": rss_ok,
                        "rss_err": rss_err,
                        "search_ok": search_ok,
                        "wire_rx_bytes": wire["rx_bytes"],
                        "wire_tx_bytes": wire["tx_bytes"],
                        "body_bytes": body_total,
                    }
                )
    finally:
        mock_server.shutdown()
        mock_server.server_close()

    wire_rxs = [float(r["wire_rx_bytes"]) for r in run_results]
    body_vals = [float(r["body_bytes"]) for r in run_results]
    return {
        "status": "ok",
        "mode": "mock",
        "channels": len(channels),
        "runs": run_results,
        "median_wire_rx_bytes": median_or_none(wire_rxs),
        "median_wire_rx_kib": round((median_or_none(wire_rxs) or 0.0) / 1024.0, 2),
        "median_body_bytes": median_or_none(body_vals),
    }


def measure_m2(
    binary: Path | None = None,
    runs: int = 3,
    channels: list[str] | None = None,
    search_query: str = "rust programming",
    mock: bool = False,
    timeout_sec: float = 120.0,
) -> dict[str, Any]:
    """M2: 隔離アプリ本体（Rust `reqwest`）をローカル Wire 計測プロキシ経由で駆動する。

    20 チャンネル購読済みの `FeedPoller::poll_due` + InnerTube API 呼び出しを 3 回実行し、
    プロキシの Wire 受信バイト数（圧縮後実転送量）と `YB_PERF_LOG=1` の `http_rx`
    集計（展開後ボディサイズ）の双方を記録する。
    """
    ch_list = channels or DEFAULT_M2_CHANNELS[:20]
    if mock:
        return _measure_m2_mock(runs, ch_list, search_query)

    if binary is None or not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    run_results: list[dict[str, Any]] = []
    errors: list[str] = []
    with tempfile.TemporaryDirectory(prefix="yb-bench-m2-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        with WireCountingProxy() as proxy:
            for run_idx in range(runs):
                data_dir = tmp_path / f"run-{run_idx + 1}"
                data_dir.mkdir(parents=True, exist_ok=True)
                boot_log = tmp_path / f"boot-m2-{run_idx + 1}.jsonl"
                db_path = _bootstrap_db(binary, data_dir, boot_log)
                if db_path is None:
                    errors.append(f"run {run_idx + 1}: 初期 DB 生成失敗")
                    continue
                seed_channels_db(db_path, ch_list)

                perf_log = tmp_path / f"perf-m2-{run_idx + 1}.jsonl"
                proxy.stats.reset()
                proc = _launch_perf_app(
                    binary,
                    data_dir,
                    perf_log,
                    extra_env={
                        "HTTP_PROXY": proxy.url,
                        "HTTPS_PROXY": proxy.url,
                        "YB_PERF_M2_REFRESH": "1",
                    },
                )
                try:
                    reached, records = _wait_for_perf_event(
                        perf_log,
                        lambda r: r.get("event") == "startup"
                        and (r.get("data") or {}).get("phase") in ("m2_done", "m2_error"),
                        timeout_sec=timeout_sec,
                        proc=proc,
                    )
                finally:
                    _kill_perf_tree(proc)
                    time.sleep(1.0)

                wire = proxy.stats.reset()
                http_summary = summarize_m2_logs(records)
                had_error = any(
                    r.get("event") == "startup"
                    and (r.get("data") or {}).get("phase") == "m2_error"
                    for r in records
                )
                by_src = http_summary.get("by_source") or {}
                feed_rss_count = int((by_src.get("feed_rss") or {}).get("count") or 0)
                innertube_count = sum(
                    int(v.get("count") or 0)
                    for k, v in by_src.items()
                    if k.startswith("innertube_")
                )
                if (
                    not reached
                    or had_error
                    or feed_rss_count < len(ch_list)
                    or innertube_count == 0
                ):
                    errors.append(
                        f"run {run_idx + 1}: M2 完了条件未達 "
                        f"(reached={reached}, had_error={had_error}, "
                        f"feed_rss={feed_rss_count}/{len(ch_list)}, innertube={innertube_count})"
                    )
                    continue
                run_results.append(
                    {
                        "run": run_idx + 1,
                        "wire_rx_bytes": wire["rx_bytes"],
                        "wire_tx_bytes": wire["tx_bytes"],
                        "connections": wire["connections"],
                        "http_rx_requests": http_summary["requests"],
                        "body_bytes": http_summary["total_body_bytes"],
                        "content_length_bytes": http_summary["total_content_length_bytes"],
                        "by_source": http_summary["by_source"],
                    }
                )

    if len(run_results) < runs:
        return {
            "status": "error",
            "mode": "app_reqwest_proxy",
            "error": "; ".join(errors) or f"有効サンプル不足 ({len(run_results)}/{runs})",
            "runs": run_results,
        }

    wire_rxs = [float(r["wire_rx_bytes"]) for r in run_results]
    body_vals = [float(r["body_bytes"]) for r in run_results]
    return {
        "status": "ok",
        "mode": "app_reqwest_proxy",
        "channels": len(ch_list),
        "runs": run_results,
        "median_wire_rx_bytes": median_or_none(wire_rxs),
        "median_wire_rx_kib": round((median_or_none(wire_rxs) or 0.0) / 1024.0, 2),
        "median_body_bytes": median_or_none(body_vals),
        "median_body_kib": round((median_or_none(body_vals) or 0.0) / 1024.0, 2),
    }


def measure_m3(
    binary: Path,
    runs: int = 5,
    timeout_sec: float = 30.0,
    target: str = "gpui",
) -> dict[str, Any]:
    """M3: コールド起動〜`setup_start`/`db_ready`/`setup_done`〜初回描画完了（5 回中央値）。"""
    del target
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    ready_phase = "first_frame"
    ready_key = "first_frame_ms"
    per_run: list[dict[str, Any]] = []
    errors: list[str] = []
    with tempfile.TemporaryDirectory(prefix="yb-bench-m3-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        for i in range(runs):
            data_dir = tmp_path / f"run-{i + 1}"
            data_dir.mkdir(parents=True, exist_ok=True)
            log_file = tmp_path / f"perf-m3-{i + 1}.jsonl"
            proc = _launch_perf_app(binary, data_dir, log_file)
            try:
                reached, records = _wait_for_perf_event(
                    log_file,
                    lambda r: r.get("event") == "startup"
                    and (r.get("data") or {}).get("phase") == ready_phase,
                    timeout_sec=timeout_sec,
                    proc=proc,
                )
                exit_code = proc.poll()
                summary = summarize_m3_run(records)
                per_run.append({"run": i + 1, "reached": reached, "exit_code": exit_code, **summary})
                if not reached or summary[ready_key] is None:
                    errors.append(
                        f"run {i + 1}: {ready_phase} 未到達 (exit_code={exit_code})"
                    )
            finally:
                _kill_perf_tree(proc)
                time.sleep(1.0)

    ready_vals = [
        r[ready_key]
        for r in per_run
        if r[ready_key] is not None
    ]
    if len(ready_vals) < runs:
        return {
            "status": "error",
            "error": "; ".join(errors) or f"有効サンプル不足 ({len(ready_vals)}/{runs})",
            "runs": per_run,
        }

    result: dict[str, Any] = {
        "status": "ok",
        "ready_phase": ready_phase,
        "runs": per_run,
        "median_setup_start_ms": median_or_none(
            [r["setup_start_ms"] for r in per_run if r["setup_start_ms"] is not None]
        ),
        "median_db_ready_ms": median_or_none(
            [r["db_ready_ms"] for r in per_run if r["db_ready_ms"] is not None]
        ),
        "median_setup_done_ms": median_or_none(
            [r["setup_done_ms"] for r in per_run if r["setup_done_ms"] is not None]
        ),
    }
    result["median_first_frame_ms"] = median_or_none(ready_vals)
    return result


def _prepare_template_seeded_db(
    binary: Path,
    tmp_path: Path,
    backend: str,
    hwdec: str | None = None,
    quality_preset: str | None = None,
) -> Path | None:
    """テンプレート分離 DB を 1 回だけマイグレーション生成し、設定をシードして返す。"""
    tpl_dir = tmp_path / f"tpl-{backend}"
    tpl_dir.mkdir(parents=True, exist_ok=True)
    boot_log = tmp_path / f"perf-boot-{backend}.jsonl"
    db_path = _bootstrap_db(binary, tpl_dir, boot_log)
    if db_path is None:
        return None
    seed_player_settings_db(db_path, backend=backend, hwdec=hwdec, quality_preset=quality_preset)
    return db_path


def _install_seeded_db(template_db: Path, data_dir: Path) -> None:
    """テンプレート DB を各試行の分離 `data_dir` へコピーする。"""
    data_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(template_db, data_dir / "yt-browser.db")


def _run_m4_trial(
    binary: Path,
    video_id: str,
    run_index: int,
    tmp_path: Path,
    template_db: Path | None,
    backend: str,
    timeout_sec: float,
    extra_backend_env: dict[str, str],
) -> dict[str, Any]:
    data_dir = tmp_path / f"{backend}-run-{run_index}"
    data_dir.mkdir(parents=True, exist_ok=True)
    if template_db is not None:
        _install_seeded_db(template_db, data_dir)
    log_file = tmp_path / f"perf-m4-{backend}-{run_index}.jsonl"
    env = {**extra_backend_env, "YB_PERF_M4_VIDEO_ID": video_id}
    proc = _launch_perf_app(binary, data_dir, log_file, extra_env=env)
    try:
        reached, records = _wait_for_perf_event(
            log_file,
            lambda r: r.get("event") == "mpv_file_loaded"
            or (
                r.get("event") == "startup"
                and (r.get("data") or {}).get("phase") == "m4_error"
            ),
            timeout_sec=timeout_sec,
            proc=proc,
        )
        exit_code = proc.poll()
        summary = summarize_m4_run(records)
        return {
            "run": run_index,
            "cold": run_index == 1,
            "reached": reached,
            "exit_code": exit_code,
            **summary,
        }
    finally:
        _kill_perf_tree(proc)
        time.sleep(1.5)


def _aggregate_m4_runs(
    video_id: str,
    backend: str,
    runs: int,
    per_run: list[dict[str, Any]],
) -> dict[str, Any]:
    errors = [
        f"run {r['run']}: mpv_file_loaded 未到達 (exit_code={r.get('exit_code')})"
        for r in per_run
        if not r.get("reached") or r.get("ttff_ms") is None
    ]
    ttff_vals = [r["ttff_ms"] for r in per_run if r.get("ttff_ms") is not None]
    warm_vals = [r["ttff_ms"] for r in per_run[1:] if r.get("ttff_ms") is not None]
    cold_val = per_run[0].get("ttff_ms") if per_run else None
    if len(ttff_vals) < runs:
        return {
            "status": "error",
            "backend": backend,
            "video_id": video_id,
            "error": "; ".join(errors) or f"有効サンプル不足 ({len(ttff_vals)}/{runs})",
            "runs": per_run,
        }
    return {
        "status": "ok",
        "backend": backend,
        "video_id": video_id,
        "runs": per_run,
        "cold_ttff_ms": cold_val,
        "warm_median_ttff_ms": median_or_none(warm_vals),
        "median_socket_ready_ms": median_or_none(
            [r["socket_ready_ms"] for r in per_run if r.get("socket_ready_ms") is not None]
        ),
        "median_observe_done_ms": median_or_none(
            [r["observe_done_ms"] for r in per_run if r.get("observe_done_ms") is not None]
        ),
        "median_ipc_observe_delta_ms": median_or_none(
            [
                r["ipc_observe_delta_ms"]
                for r in per_run
                if r.get("ipc_observe_delta_ms") is not None
            ]
        ),
        "median_ttff_ms": median_or_none(ttff_vals),
    }


def measure_m4(
    binary: Path,
    video_id: str | None,
    runs: int = 5,
    timeout_sec: float = 45.0,
    backend: str = "mpv",
    hwdec: str | None = None,
    quality_preset: str | None = None,
    ytb_player_path: Path | None = None,
    ffmpeg_bin: Path | None = None,
) -> dict[str, Any]:
    """M4: リリースバイナリで再生初動 TTFF・`socket_ready_ms`・`observe_done_ms` を計測。"""
    if not video_id:
        return {
            "status": "skipped",
            "reason": "--m4-video-id が未指定のためスキップ（例: --m4-video-id jNQXAC9IVRw）",
        }
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}
    ok, reason = check_backend_available(backend, ytb_player_path)
    if not ok:
        return {"status": "skipped", "reason": reason}

    extra_backend_env = build_backend_extra_env(backend, ytb_player_path, ffmpeg_bin)
    per_run: list[dict[str, Any]] = []
    with tempfile.TemporaryDirectory(prefix="yb-bench-m4-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        needs_seed = backend != "mpv" or bool(hwdec) or bool(quality_preset)
        template_db = (
            _prepare_template_seeded_db(binary, tmp_path, backend, hwdec, quality_preset)
            if needs_seed
            else None
        )
        if needs_seed and template_db is None:
            return {"status": "error", "backend": backend, "error": "分離 DB の初期ブートストラップに失敗"}
        for i in range(runs):
            per_run.append(
                _run_m4_trial(
                    binary,
                    video_id,
                    i + 1,
                    tmp_path,
                    template_db,
                    backend,
                    timeout_sec,
                    extra_backend_env,
                )
            )
    return _aggregate_m4_runs(video_id, backend, runs, per_run)


def measure_m5(
    binary: Path,
    warmup_sec: float = 120.0,
    window_sec: float = 300.0,
    backend: str = "mpv",
    hwdec: str | None = None,
    quality_preset: str | None = None,
    ytb_player_path: Path | None = None,
    ffmpeg_bin: Path | None = None,
) -> dict[str, Any]:
    """M5: 対象 0 件・再生停止状態で起動 `warmup_sec` 秒後から `window_sec` 秒間の起床集計。"""
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    extra_backend_env = build_backend_extra_env(backend, ytb_player_path, ffmpeg_bin)
    with tempfile.TemporaryDirectory(prefix="yb-bench-m5-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        needs_seed = backend != "mpv" or bool(hwdec) or bool(quality_preset)
        if needs_seed:
            tpl = _prepare_template_seeded_db(binary, tmp_path, backend, hwdec, quality_preset)
            if tpl is None:
                return {"status": "error", "backend": backend, "error": "分離 DB の初期ブートストラップに失敗"}
            _install_seeded_db(tpl, data_dir)
        log_file = tmp_path / "perf-m5.jsonl"
        proc = _launch_perf_app(binary, data_dir, log_file, extra_env=extra_backend_env)
        try:
            reached, _ = _wait_for_perf_event(
                log_file,
                lambda r: r.get("event") == "startup"
                and (r.get("data") or {}).get("phase") == "setup_done",
                timeout_sec=30.0,
                proc=proc,
            )
            if not reached or proc.poll() is not None:
                return {
                    "status": "error",
                    "backend": backend,
                    "error": f"setup_done 到達前に終了またはタイムアウト (exit_code={proc.poll()})",
                }
            deadline = time.monotonic() + warmup_sec + window_sec + 2.0
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    return {
                        "status": "error",
                        "backend": backend,
                        "error": f"M5 待機中にプロセスが異常終了した (exit_code={proc.returncode})",
                    }
                time.sleep(min(1.0, max(0.05, deadline - time.monotonic())))
            text = log_file.read_text(encoding="utf-8", errors="ignore") if log_file.exists() else ""
            records = parse_perf_jsonl(text)
            summary = summarize_m5_window(
                records,
                warmup_ms=warmup_sec * 1000.0,
                window_ms=window_sec * 1000.0,
            )
            return {"status": "ok", "backend": backend, **summary}
        finally:
            _kill_perf_tree(proc)


def measure_m5_paused(
    binary: Path,
    video_id: str | None,
    warmup_sec: float = 60.0,
    window_sec: float = 180.0,
    timeout_sec: float = 90.0,
    backend: str = "mpv",
    hwdec: str | None = None,
    quality_preset: str | None = None,
    ytb_player_path: Path | None = None,
    ffmpeg_bin: Path | None = None,
) -> dict[str, Any]:
    """M5（一時停止中）: 再生 → `pause(true)` → `m5_paused_ready` 後の起床集計と CPU 増分計測。"""
    if not video_id:
        return {
            "status": "skipped",
            "reason": "--m5-paused-video-id（または --m4-video-id）が未指定のためスキップ",
        }
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}
    ok, reason = check_backend_available(backend, ytb_player_path)
    if not ok:
        return {"status": "skipped", "reason": reason}

    extra_backend_env = build_backend_extra_env(backend, ytb_player_path, ffmpeg_bin)
    with tempfile.TemporaryDirectory(prefix="yb-bench-m5p-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        tpl = _prepare_template_seeded_db(binary, tmp_path, backend, hwdec, quality_preset)
        if tpl is None:
            return {"status": "error", "backend": backend, "error": "分離 DB の初期ブートストラップに失敗"}
        data_dir = tmp_path / "data"
        _install_seeded_db(tpl, data_dir)
        log_file = tmp_path / "perf-m5-paused.jsonl"
        env = {**extra_backend_env, "YB_PERF_M5_PAUSE_VIDEO_ID": video_id}
        proc = _launch_perf_app(binary, data_dir, log_file, extra_env=env)
        try:
            reached, records = _wait_for_perf_event(
                log_file,
                lambda r: r.get("event") == "startup"
                and (r.get("data") or {}).get("phase") in ("m5_paused_ready", "m5_paused_error"),
                timeout_sec=timeout_sec,
                proc=proc,
            )
            ready_rec = next(
                (
                    r
                    for r in records
                    if r.get("event") == "startup"
                    and (r.get("data") or {}).get("phase") == "m5_paused_ready"
                ),
                None,
            )
            if not reached or ready_rec is None or proc.poll() is not None:
                return {
                    "status": "error",
                    "backend": backend,
                    "video_id": video_id,
                    "error": f"m5_paused_ready 未到達 (exit_code={proc.poll()})",
                }
            ready_ts_ms = float(ready_rec.get("ts_ms") or 0.0)

            # ウォームアップ待機
            warmup_end = time.monotonic() + warmup_sec
            while time.monotonic() < warmup_end:
                if proc.poll() is not None:
                    return {
                        "status": "error",
                        "backend": backend,
                        "video_id": video_id,
                        "error": f"M5 一時停止ウォームアップ中に異常終了 (exit_code={proc.returncode})",
                    }
                time.sleep(min(1.0, max(0.05, warmup_end - time.monotonic())))

            # 計測窓の開始・終了でプロセスツリー CPU 時間スナップショットを取得
            snap_start = sample_process_tree_snapshot(proc.pid)
            window_end = time.monotonic() + window_sec + 1.0
            while time.monotonic() < window_end:
                if proc.poll() is not None:
                    return {
                        "status": "error",
                        "backend": backend,
                        "video_id": video_id,
                        "error": f"M5 一時停止計測窓中に異常終了 (exit_code={proc.returncode})",
                    }
                time.sleep(min(1.0, max(0.05, window_end - time.monotonic())))
            snap_end = sample_process_tree_snapshot(proc.pid)
            tree_summary = summarize_process_tree_samples([snap_start, snap_end])

            text = log_file.read_text(encoding="utf-8", errors="ignore") if log_file.exists() else ""
            all_records = parse_perf_jsonl(text)
            summary = summarize_m5_window(
                all_records,
                warmup_ms=ready_ts_ms + warmup_sec * 1000.0,
                window_ms=window_sec * 1000.0,
            )
            return {
                "status": "ok",
                "backend": backend,
                "video_id": video_id,
                "ready_ts_ms": round(ready_ts_ms, 3),
                "cpu_time_delta_sec": tree_summary.get("total_cpu_time_delta_sec"),
                "system_cpu_pct": tree_summary.get("median_system_cpu_pct"),
                "working_set_mib": tree_summary.get("median_working_set_mib"),
                "private_mib": tree_summary.get("median_private_mib"),
                **summary,
            }
        finally:
            _kill_perf_tree(proc)
            time.sleep(1.0)


def _run_queue_switch_trial(
    binary: Path,
    video_pair: tuple[str, str],
    run_index: int,
    tmp_path: Path,
    template_db: Path,
    backend: str,
    timeout_sec: float,
    extra_backend_env: dict[str, str],
) -> dict[str, Any]:
    data_dir = tmp_path / f"{backend}-run-{run_index}"
    _install_seeded_db(template_db, data_dir)
    log_file = tmp_path / f"perf-qs-{backend}-{run_index}.jsonl"
    env = {
        **extra_backend_env,
        "YB_PERF_QUEUE_SWITCH_VIDEOS": f"{video_pair[0]},{video_pair[1]}",
    }
    proc = _launch_perf_app(binary, data_dir, log_file, extra_env=env)
    try:
        reached, records = _wait_for_perf_event(
            log_file,
            lambda r: r.get("event") == "queue_switch_loaded"
            or (
                r.get("event") == "startup"
                and (r.get("data") or {}).get("phase") == "queue_switch_error"
            ),
            timeout_sec=timeout_sec,
            proc=proc,
        )
        exit_code = proc.poll()
        summary = summarize_queue_switch_run(records)
        return {
            "run": run_index,
            "cold": run_index == 1,
            "reached": reached,
            "exit_code": exit_code,
            **summary,
        }
    finally:
        _kill_perf_tree(proc)
        time.sleep(1.5)


def _aggregate_queue_switch_runs(
    video_pair: tuple[str, str],
    backend: str,
    runs: int,
    per_run: list[dict[str, Any]],
) -> dict[str, Any]:
    ttff_vals = [r["ttff_ms"] for r in per_run if r.get("ttff_ms") is not None]
    warm_vals = [r["ttff_ms"] for r in per_run[1:] if r.get("ttff_ms") is not None]
    cold_val = per_run[0].get("ttff_ms") if per_run else None
    modes = [r["mode"] for r in per_run if r.get("mode")]
    if len(ttff_vals) < runs:
        errors = [
            f"run {r['run']}: queue_switch_loaded 未到達 (had_error={r.get('had_error')}, exit_code={r.get('exit_code')})"
            for r in per_run
            if r.get("ttff_ms") is None
        ]
        return {
            "status": "error",
            "backend": backend,
            "videos": list(video_pair),
            "error": "; ".join(errors) or f"有効サンプル不足 ({len(ttff_vals)}/{runs})",
            "runs": per_run,
        }
    return {
        "status": "ok",
        "backend": backend,
        "videos": list(video_pair),
        "mode": modes[0] if modes else "loadfile",
        "runs": per_run,
        "cold_ttff_ms": cold_val,
        "warm_median_ttff_ms": median_or_none(warm_vals),
        "median_ttff_ms": median_or_none(ttff_vals),
    }


def measure_queue_switch(
    binary: Path,
    video_pair: tuple[str, str] | None,
    runs: int = 5,
    timeout_sec: float = 90.0,
    backend: str = "mpv",
    hwdec: str | None = None,
    quality_preset: str | None = None,
    ytb_player_path: Path | None = None,
    ffmpeg_bin: Path | None = None,
) -> dict[str, Any]:
    """連続再生キュー次項目切替（`loadfile` 経路）TTFF を計測する（#352 比較基準）。"""
    if not video_pair:
        return {
            "status": "skipped",
            "reason": "--queue-switch-videos <vid1>,<vid2> が未指定のためスキップ",
        }
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}
    ok, reason = check_backend_available(backend, ytb_player_path)
    if not ok:
        return {"status": "skipped", "reason": reason}

    extra_backend_env = build_backend_extra_env(backend, ytb_player_path, ffmpeg_bin)
    per_run: list[dict[str, Any]] = []
    with tempfile.TemporaryDirectory(prefix="yb-bench-qs-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        tpl = _prepare_template_seeded_db(binary, tmp_path, backend, hwdec, quality_preset)
        if tpl is None:
            return {"status": "error", "backend": backend, "error": "分離 DB の初期ブートストラップに失敗"}
        for i in range(runs):
            per_run.append(
                _run_queue_switch_trial(
                    binary,
                    video_pair,
                    i + 1,
                    tmp_path,
                    tpl,
                    backend,
                    timeout_sec,
                    extra_backend_env,
                )
            )
    return _aggregate_queue_switch_runs(video_pair, backend, runs, per_run)


def _run_multi_play_trial(
    binary: Path,
    video_ids: list[str],
    duration_sec: float,
    run_index: int,
    tmp_path: Path,
    template_db: Path,
    backend: str,
    ready_timeout_sec: float,
    extra_backend_env: dict[str, str],
) -> dict[str, Any]:
    data_dir = tmp_path / f"{backend}-run-{run_index}"
    _install_seeded_db(template_db, data_dir)
    log_file = tmp_path / f"perf-multi-{backend}-{run_index}.jsonl"
    env = {
        **extra_backend_env,
        "YB_PERF_MULTI_VIDEO_IDS": ",".join(video_ids),
        "YB_PERF_MULTI_DURATION_SEC": str(max(1, int(round(duration_sec)))),
    }
    proc = _launch_perf_app(binary, data_dir, log_file, extra_env=env)
    try:
        reached, records = _wait_for_perf_event(
            log_file,
            lambda r: r.get("event") == "startup"
            and (r.get("data") or {}).get("phase") in ("multi_play_ready", "multi_play_error"),
            timeout_sec=ready_timeout_sec,
            proc=proc,
        )
        has_ready = any(
            r.get("event") == "startup"
            and (r.get("data") or {}).get("phase") == "multi_play_ready"
            for r in records
        )
        if not reached or not has_ready or proc.poll() is not None:
            return {
                "run": run_index,
                "reached": False,
                "exit_code": proc.poll(),
                "error": f"multi_play_ready 未到達 (exit_code={proc.poll()})",
            }

        samples: list[dict[str, Any]] = []
        done_deadline = time.monotonic() + duration_sec + 30.0
        done_reached = False
        while time.monotonic() < done_deadline:
            if proc.poll() is not None:
                break
            samples.append(sample_process_tree_snapshot(proc.pid))
            if log_file.exists():
                cur_records = parse_perf_jsonl(log_file.read_text(encoding="utf-8", errors="ignore"))
                if any(
                    r.get("event") == "startup"
                    and (r.get("data") or {}).get("phase") in ("multi_play_done", "multi_play_error")
                    for r in cur_records
                ):
                    done_reached = any(
                        r.get("event") == "startup"
                        and (r.get("data") or {}).get("phase") == "multi_play_done"
                        for r in cur_records
                    )
                    break
            time.sleep(1.0)

        all_records = (
            parse_perf_jsonl(log_file.read_text(encoding="utf-8", errors="ignore"))
            if log_file.exists()
            else []
        )
        tree_summary = summarize_process_tree_samples(samples)
        drop_summary = summarize_frame_drop_snapshots(all_records)
        return {
            "run": run_index,
            "reached": done_reached,
            "exit_code": proc.poll(),
            "tree": tree_summary,
            "drops": drop_summary,
        }
    finally:
        _kill_perf_tree(proc)
        time.sleep(2.0)


def _aggregate_multi_play_runs(
    video_ids: list[str],
    duration_sec: float,
    backend: str,
    runs: int,
    per_run: list[dict[str, Any]],
) -> dict[str, Any]:
    expected_windows = len(video_ids)
    ok_runs: list[dict[str, Any]] = []
    errors: list[str] = []
    for r in per_run:
        run_no = r.get("run")
        if not r.get("reached"):
            errors.append(f"run {run_no}: {r.get('error') or 'multi_play_done 未到達'}")
            continue
        tree = r.get("tree") or {}
        drops = r.get("drops") or {}
        valid_windows = int(drops.get("valid_window_count") or 0)
        interval_count = int(tree.get("interval_count") or 0)
        if valid_windows < expected_windows:
            errors.append(
                f"run {run_no}: 有効窓数不足 ({valid_windows}/{expected_windows})"
            )
            continue
        if interval_count < 1 or not isinstance(tree.get("median_system_cpu_pct"), (int, float)):
            errors.append(
                f"run {run_no}: CPU サンプリング区間不足 (interval_count={interval_count})"
            )
            continue
        ok_runs.append(r)

    if len(ok_runs) < runs:
        return {
            "status": "error",
            "backend": backend,
            "videos": video_ids,
            "window_count": expected_windows,
            "duration_sec": duration_sec,
            "error": "; ".join(errors) or f"有効サンプル不足 ({len(ok_runs)}/{runs})",
            "runs": per_run,
        }

    def _vals(section: str, key: str) -> list[float]:
        return [
            float(r[section][key])
            for r in ok_runs
            if isinstance((r.get(section) or {}).get(key), (int, float))
        ]

    return {
        "status": "ok",
        "backend": backend,
        "videos": video_ids,
        "window_count": len(video_ids),
        "duration_sec": duration_sec,
        "runs": per_run,
        "median_system_cpu_pct": median_or_none(_vals("tree", "median_system_cpu_pct")),
        "median_core_cpu_pct": median_or_none(_vals("tree", "median_core_cpu_pct")),
        "median_working_set_mib": median_or_none(_vals("tree", "median_working_set_mib")),
        "median_root_working_set_mib": median_or_none(_vals("tree", "median_root_working_set_mib")),
        "median_child_working_set_mib": median_or_none(_vals("tree", "median_child_working_set_mib")),
        "median_private_mib": median_or_none(_vals("tree", "median_private_mib")),
        "median_root_private_mib": median_or_none(_vals("tree", "median_root_private_mib")),
        "median_child_private_mib": median_or_none(_vals("tree", "median_child_private_mib")),
        "overall_drop_rate_pct": median_or_none(_vals("drops", "overall_drop_rate_pct")),
        "max_window_drop_rate_pct": median_or_none(_vals("drops", "max_window_drop_rate_pct")),
    }


def measure_multi_play(
    binary: Path,
    video_ids: list[str] | None,
    duration_sec: float = 30.0,
    runs: int = 1,
    ready_timeout_sec: float = 120.0,
    backend: str = "mpv",
    hwdec: str | None = None,
    quality_preset: str | None = None,
    ytb_player_path: Path | None = None,
    ffmpeg_bin: Path | None = None,
) -> dict[str, Any]:
    """単窓・4 窓再生のプロセスツリー CPU 使用率・Working Set・Private Bytes・フレームドロップ率を計測する。"""
    if not video_ids:
        return {"status": "skipped", "reason": "対象動画 ID が未指定のためスキップ"}
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}
    ok, reason = check_backend_available(backend, ytb_player_path)
    if not ok:
        return {"status": "skipped", "reason": reason}

    extra_backend_env = build_backend_extra_env(backend, ytb_player_path, ffmpeg_bin)
    per_run: list[dict[str, Any]] = []
    with tempfile.TemporaryDirectory(prefix="yb-bench-multi-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        tpl = _prepare_template_seeded_db(binary, tmp_path, backend, hwdec, quality_preset)
        if tpl is None:
            return {"status": "error", "backend": backend, "error": "分離 DB の初期ブートストラップに失敗"}
        for i in range(runs):
            per_run.append(
                _run_multi_play_trial(
                    binary,
                    video_ids,
                    duration_sec,
                    i + 1,
                    tmp_path,
                    tpl,
                    backend,
                    ready_timeout_sec,
                    extra_backend_env,
                )
            )
    return _aggregate_multi_play_runs(video_ids, duration_sec, backend, runs, per_run)


def _measure_interleaved_pair(
    metric: str,
    binary: Path,
    runs: int,
    hwdec: str | None,
    quality_preset: str | None,
    ytb_player_path: Path | None,
    ffmpeg_bin: Path | None,
    **kwargs: Any,
) -> dict[str, dict[str, Any]]:
    """`--backend both` 時に 1 試行ごとに `mpv` と `ytb-player` を交互実行（A/B インターリーブ）する。"""
    backends = ("mpv", "ytb-player")
    if not binary.exists():
        return {
            b: {"status": "error", "backend": b, "error": f"リリースバイナリが見つからない: {binary}"}
            for b in backends
        }
    results: dict[str, dict[str, Any]] = {}
    avail: dict[str, tuple[bool, str | None]] = {
        b: check_backend_available(b, ytb_player_path) for b in backends
    }
    for b, (ok, reason) in avail.items():
        if not ok:
            results[b] = {"status": "skipped", "backend": b, "reason": reason}
    active = [b for b in backends if b not in results]
    if not active:
        return results

    with tempfile.TemporaryDirectory(prefix=f"yb-bench-ab-{metric}-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        tpls: dict[str, Path] = {}
        envs: dict[str, dict[str, str]] = {}
        for b in list(active):
            tpl = _prepare_template_seeded_db(binary, tmp_path, b, hwdec, quality_preset)
            if tpl is None:
                results[b] = {"status": "error", "backend": b, "error": "分離 DB の初期ブートストラップに失敗"}
                active.remove(b)
                continue
            tpls[b] = tpl
            envs[b] = build_backend_extra_env(b, ytb_player_path, ffmpeg_bin)

        per_backend_runs: dict[str, list[dict[str, Any]]] = {b: [] for b in active}
        for i in range(runs):
            order = active if i % 2 == 0 else list(reversed(active))
            for b in order:
                if metric == "m4":
                    per_backend_runs[b].append(
                        _run_m4_trial(
                            binary,
                            kwargs["video_id"],
                            i + 1,
                            tmp_path,
                            tpls[b],
                            b,
                            kwargs.get("timeout_sec", 45.0),
                            envs[b],
                        )
                    )
                elif metric == "queue_switch":
                    per_backend_runs[b].append(
                        _run_queue_switch_trial(
                            binary,
                            kwargs["video_pair"],
                            i + 1,
                            tmp_path,
                            tpls[b],
                            b,
                            kwargs.get("timeout_sec", 90.0),
                            envs[b],
                        )
                    )
                elif metric in ("play_1w", "play_4w"):
                    per_backend_runs[b].append(
                        _run_multi_play_trial(
                            binary,
                            kwargs["video_ids"],
                            kwargs.get("duration_sec", 30.0),
                            i + 1,
                            tmp_path,
                            tpls[b],
                            b,
                            kwargs.get("ready_timeout_sec", 120.0),
                            envs[b],
                        )
                    )

        for b in active:
            if metric == "m4":
                results[b] = _aggregate_m4_runs(kwargs["video_id"], b, runs, per_backend_runs[b])
            elif metric == "queue_switch":
                results[b] = _aggregate_queue_switch_runs(
                    kwargs["video_pair"], b, runs, per_backend_runs[b]
                )
            elif metric in ("play_1w", "play_4w"):
                results[b] = _aggregate_multi_play_runs(
                    kwargs["video_ids"],
                    kwargs.get("duration_sec", 30.0),
                    b,
                    runs,
                    per_backend_runs[b],
                )
    return results


def measure_m6(
    binary: Path,
    runs: int = 5,
    item_count: int = 500,
    timeout_sec: float = 120.0,
) -> dict[str, Any]:
    """M6: 固定 500 件シード DB＋リリースバイナリ内 `performance.measure` で一覧初回描画を計測。

    `YB_PERF_M6_ITEMS` / `YB_PERF_M6_RUNS` 指定により Windows / Linux 双方で
    CDP や dev サーバに依存せず本番バンドルを計測する。
    """
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    with tempfile.TemporaryDirectory(prefix="yb-bench-m6-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        bootstrap_log = tmp_path / "bootstrap.jsonl"
        db_path = _bootstrap_db(binary, data_dir, bootstrap_log)
        if db_path is None:
            return {"status": "error", "error": f"初期 DB が生成されなかった: {data_dir / 'yt-browser.db'}"}
        seed_feed_db(db_path, count=item_count)

        perf_log = tmp_path / "perf-m6.jsonl"
        proc = _launch_perf_app(
            binary,
            data_dir,
            perf_log,
            extra_env={
                "YB_PERF_M6_ITEMS": str(item_count),
                "YB_PERF_M6_RUNS": str(runs),
            },
        )
        try:
            reached, records = _wait_for_perf_event(
                perf_log,
                lambda r: r.get("event") == "startup"
                and (r.get("data") or {}).get("phase") in ("m6_done", "m6_error"),
                timeout_sec=timeout_sec,
                proc=proc,
            )
            exit_code = proc.poll()
        finally:
            _kill_perf_tree(proc)

        durations = summarize_m6_records(records)
        had_error = any(
            r.get("event") == "startup" and (r.get("data") or {}).get("phase") == "m6_error"
            for r in records
        )
        if not reached or had_error or len(durations) < runs:
            return {
                "status": "error",
                "item_count": item_count,
                "runs_ms": durations,
                "error": (
                    f"M6 計測失敗 (reached={reached}, had_error={had_error}, "
                    f"samples={len(durations)}/{runs}, exit_code={exit_code})"
                ),
            }

    return {
        "status": "ok",
        "item_count": item_count,
        "runs_ms": durations,
        "median_render_ms": median_or_none(durations),
    }


def measure_m7(
    binary: Path,
    runs: int = 3,
    wait_sec: float = 60.0,
    target: str = "gpui",
) -> dict[str, Any]:
    """M7: 最小化・非表示 `wait_sec` 秒後の待機合計メモリ（3 回中央値）。"""
    del target
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    ready_phase = "first_frame"
    per_run: list[dict[str, Any]] = []
    errors: list[str] = []
    with tempfile.TemporaryDirectory(prefix="yb-bench-m7-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        for i in range(runs):
            data_dir = tmp_path / f"run-{i + 1}"
            data_dir.mkdir(parents=True, exist_ok=True)
            log_file = tmp_path / f"perf-m7-{i + 1}.jsonl"
            proc = _launch_perf_app(binary, data_dir, log_file)
            try:
                reached, _ = _wait_for_perf_event(
                    log_file,
                    lambda r: r.get("event") == "startup"
                    and (r.get("data") or {}).get("phase") == ready_phase,
                    timeout_sec=30.0,
                    proc=proc,
                )
                if not reached or proc.poll() is not None:
                    errors.append(
                        f"run {i + 1}: {ready_phase} 未到達 (exit_code={proc.poll()})"
                    )
                    continue
                time.sleep(2.0)
                minimized = minimize_process_windows(proc.pid)
                deadline = time.monotonic() + wait_sec
                exited_early = False
                while time.monotonic() < deadline:
                    if proc.poll() is not None:
                        exited_early = True
                        break
                    time.sleep(min(1.0, max(0.05, deadline - time.monotonic())))
                if exited_early or proc.poll() is not None:
                    errors.append(
                        f"run {i + 1}: 待機中にプロセス終了 (exit_code={proc.poll()})"
                    )
                    continue
                mem = sample_tree_memory(proc.pid)
                if mem.get("process_count", 0) <= 0:
                    errors.append(f"run {i + 1}: 計測対象プロセスが 0 件")
                    continue
                per_run.append({"run": i + 1, "minimized": minimized, **mem})
            finally:
                _kill_perf_tree(proc)
                time.sleep(1.5)

    if len(per_run) < runs:
        return {
            "status": "error",
            "os": "windows" if os.name == "nt" else "linux",
            "wait_sec": wait_sec,
            "error": "; ".join(errors) or f"有効サンプル不足 ({len(per_run)}/{runs})",
            "runs": per_run,
        }

    if os.name == "nt":
        ws_vals = [float(r["working_set_bytes"]) for r in per_run]
        priv_vals = [float(r["private_bytes"]) for r in per_run]
        med_ws = median_or_none(ws_vals)
        med_priv = median_or_none(priv_vals)
        return {
            "status": "ok",
            "os": "windows",
            "wait_sec": wait_sec,
            "runs": per_run,
            "median_working_set_bytes": med_ws,
            "median_working_set_mib": round((med_ws or 0.0) / (1024 * 1024), 2),
            "median_private_bytes": med_priv,
            "median_private_mib": round((med_priv or 0.0) / (1024 * 1024), 2),
        }
    pss_vals = [float(r["pss_bytes"]) for r in per_run]
    med_pss = median_or_none(pss_vals)
    return {
        "status": "ok",
        "os": "linux",
        "wait_sec": wait_sec,
        "runs": per_run,
        "median_pss_bytes": med_pss,
        "median_pss_mib": round((med_pss or 0.0) / (1024 * 1024), 2),
    }


def format_markdown_summary(report: dict[str, Any]) -> str:
    """計測結果 JSON を PR / Issue 転記用の Markdown 表へ整形する。"""
    meta = report.get("meta") or {}
    metrics = report.get("metrics") or {}
    lines = [
        f"### ベースライン実測サマリ（{meta.get('os')} / {meta.get('arch')} / {meta.get('timestamp')}）",
        "",
        "| 指標 | 状態 | 実測値（中央値） | 備考 |",
        "| --- | --- | --- | --- |",
    ]

    def row(mid: str, m: dict[str, Any] | None, val: str, note: str) -> None:
        st = (m or {}).get("status", "not_run")
        lines.append(f"| {mid} | {st} | {val} | {note} |")

    m1 = metrics.get("m1")
    if m1:
        val = (
            f"{m1.get('size_bytes'):,} B ({m1.get('size_mib')} MiB)"
            if m1.get("size_bytes") is not None
            else "-"
        )
        note = m1.get("cargo_bloat_note") or ("cargo bloat 取得済" if m1.get("cargo_bloat_top30") else "")
        row("M1", m1, val, note)

    m2 = metrics.get("m2")
    if m2:
        if m2.get("median_wire_rx_bytes") is not None:
            val = f"Wire {int(m2['median_wire_rx_bytes']):,} B ({m2.get('median_wire_rx_kib')} KiB)"
            if m2.get("median_body_bytes") is not None:
                val += f" / Body {int(m2['median_body_bytes']):,} B"
        else:
            val = "-"
        row("M2", m2, val, m2.get("error") or f"mode={m2.get('mode')}, ch={m2.get('channels')}")

    m3 = metrics.get("m3")
    if m3:
        if m3.get("median_first_frame_ms") is not None:
            val = (
                f"first_frame {m3.get('median_first_frame_ms')} ms "
                f"(db_ready {m3.get('median_db_ready_ms')} ms / setup_done {m3.get('median_setup_done_ms')} ms)"
            )
        elif m3.get("median_dom_content_loaded_ms") is not None:
            val = (
                f"DOMContentLoaded {m3.get('median_dom_content_loaded_ms')} ms "
                f"(db_ready {m3.get('median_db_ready_ms')} ms / setup_done {m3.get('median_setup_done_ms')} ms)"
            )
        else:
            val = "-"
        row("M3", m3, val, m3.get("error") or f"runs={len(m3.get('runs') or [])}")

    m4 = metrics.get("m4")
    if m4:
        val = (
            f"TTFF {m4.get('median_ttff_ms')} ms "
            f"(socket {m4.get('median_socket_ready_ms')} ms / observe_done {m4.get('median_observe_done_ms')} ms)"
            if m4.get("median_ttff_ms") is not None
            else "-"
        )
        row("M4", m4, val, m4.get("reason") or m4.get("error") or f"video={m4.get('video_id')}")

    m5 = metrics.get("m5")
    if m5:
        val = (
            f"{m5.get('total_wakeups')} 回 / {m5.get('window_sec')}s ({m5.get('wakeups_per_min')} 回/分)"
            if m5.get("total_wakeups") is not None
            else "-"
        )
        row("M5", m5, val, m5.get("error") or f"by_worker={m5.get('by_worker')}")

    m6 = metrics.get("m6")
    if m6:
        val = (
            f"{m6.get('median_render_ms')} ms"
            if m6.get("median_render_ms") is not None
            else "-"
        )
        row("M6", m6, val, m6.get("error") or f"items={m6.get('item_count')}, runs={len(m6.get('runs_ms') or [])}")

    m7 = metrics.get("m7")
    if m7:
        if m7.get("os") == "windows":
            val = (
                f"WS {m7.get('median_working_set_mib')} MiB / Private {m7.get('median_private_mib')} MiB"
                if m7.get("median_working_set_mib") is not None
                else "-"
            )
        else:
            val = (
                f"PSS {m7.get('median_pss_mib')} MiB"
                if m7.get("median_pss_mib") is not None
                else "-"
            )
        row("M7", m7, val, m7.get("error") or f"wait={m7.get('wait_sec')}s, runs={len(m7.get('runs') or [])}")

    def _append_phase4b_rows(target_metrics: dict[str, Any], prefix: str = "") -> None:
        m5p = target_metrics.get("m5_paused")
        if m5p:
            val = (
                f"{m5p.get('total_wakeups')} 回 / {m5p.get('window_sec')}s ({m5p.get('wakeups_per_min')} 回/分)"
                if m5p.get("total_wakeups") is not None
                else "-"
            )
            note = m5p.get("reason") or m5p.get("error") or f"cpu_delta={m5p.get('cpu_time_delta_sec')}s"
            row(f"{prefix}M5(一時停止)", m5p, val, note)

        qs = target_metrics.get("queue_switch")
        if qs:
            val = (
                f"TTFF {qs.get('median_ttff_ms')} ms (cold {qs.get('cold_ttff_ms')} ms / warm {qs.get('warm_median_ttff_ms')} ms)"
                if qs.get("median_ttff_ms") is not None
                else "-"
            )
            row(f"{prefix}QueueSwitch", qs, val, qs.get("reason") or qs.get("error") or f"mode={qs.get('mode')}")

        for key, label in (("play_1w", "単窓再生"), ("play_4w", "4 窓再生")):
            pm = target_metrics.get(key)
            if pm:
                val = (
                    f"CPU {pm.get('median_system_cpu_pct')}% (1コア {pm.get('median_core_cpu_pct')}%) / "
                    f"WS {pm.get('median_working_set_mib')} MiB / Priv {pm.get('median_private_mib')} MiB / "
                    f"Drop {pm.get('overall_drop_rate_pct')}%"
                    if pm.get("median_system_cpu_pct") is not None
                    else "-"
                )
                row(f"{prefix}{label}", pm, val, pm.get("reason") or pm.get("error") or f"windows={pm.get('window_count')}")

    _append_phase4b_rows(metrics)

    backends_data = report.get("backends") or {}
    if backends_data:
        for b_name in ("mpv", "ytb-player"):
            bm = backends_data.get(b_name)
            if not bm:
                continue
            bm4 = bm.get("m4")
            if bm4:
                val = (
                    f"TTFF {bm4.get('median_ttff_ms')} ms (cold {bm4.get('cold_ttff_ms')} ms / warm {bm4.get('warm_median_ttff_ms')} ms)"
                    if bm4.get("median_ttff_ms") is not None
                    else "-"
                )
                row(f"[{b_name}] M4", bm4, val, bm4.get("reason") or bm4.get("error") or f"video={bm4.get('video_id')}")
            bm5 = bm.get("m5")
            if bm5:
                val = (
                    f"{bm5.get('total_wakeups')} 回 / {bm5.get('window_sec')}s ({bm5.get('wakeups_per_min')} 回/分)"
                    if bm5.get("total_wakeups") is not None
                    else "-"
                )
                row(f"[{b_name}] M5", bm5, val, bm5.get("error") or f"by_worker={bm5.get('by_worker')}")
            _append_phase4b_rows(bm, prefix=f"[{b_name}] ")

    comparison = report.get("comparison")
    if comparison and comparison.get("checks"):
        lines.extend(
            [
                "",
                "### Phase 4B-3 昇格判断基準 比較表（mpv 対 ytb-player）",
                "",
                "| 項目 | 基準 | mpv | ytb-player | 差分 (%) | 判定 | 備考 |",
                "| --- | --- | ---: | ---: | ---: | --- | --- |",
            ]
        )
        for chk in comparison["checks"]:
            delta = f"{chk['delta_pct']:+.2f}%" if chk.get("delta_pct") is not None else "-"
            mpv_s = "-" if chk.get("mpv") is None else str(chk["mpv"])
            ytb_s = "-" if chk.get("ytb_player") is None else str(chk["ytb_player"])
            lines.append(
                f"| {chk['label']} | {chk['criterion']} | {mpv_s} | {ytb_s} | {delta} | {chk['status']} | {chk.get('note', '')} |"
            )
        verdict = "PASS" if comparison.get("overall_passed") else "FAIL / 要確認"
        trig = ", ".join(comparison.get("triggers") or []) or "なし"
        lines.append("")
        lines.append(f"- 総合判定: **{verdict}**（再検討トリガ: {trig}）")

    return "\n".join(lines)


def parse_metric_selection(raw: str) -> list[str]:
    val = raw.strip().lower()
    if val == "all":
        return list(ALL_METRICS)
    if val == "phase4b":
        return list(PHASE4B_METRICS)
    selected: list[str] = []
    for part in val.split(","):
        p = part.strip()
        if not p:
            continue
        if p == "all":
            for m in ALL_METRICS:
                if m not in selected:
                    selected.append(m)
            continue
        if p == "phase4b":
            for m in PHASE4B_METRICS:
                if m not in selected:
                    selected.append(m)
            continue
        if p not in VALID_METRICS:
            raise ValueError(
                f"未知のメトリクス指定: {p}（指定可能: {', '.join(VALID_METRICS)}, all, phase4b）"
            )
        if p not in selected:
            selected.append(p)
    if not selected:
        raise ValueError("メトリクスが 1 件も指定されていない")
    return selected


def _parse_video_pair(raw: str | None) -> tuple[str, str] | None:
    if not raw:
        return None
    parts = [p.strip() for p in raw.split(",") if p.strip()]
    if len(parts) < 2:
        raise ValueError("--queue-switch-videos はカンマ区切りで 2 件指定する（例: vid1,vid2）")
    return (parts[0], parts[1])


def _parse_play_4w_videos(raw: str | None, fallback_single: str | None = None) -> list[str] | None:
    source = raw if raw else fallback_single
    if not source:
        return None
    parts = [p.strip() for p in source.split(",") if p.strip()]
    if not parts:
        return None
    if len(parts) == 1:
        return [parts[0]] * 4
    return parts[:4]


def main() -> int:
    parser = argparse.ArgumentParser(
        description="yt-browser ベースライン計測ハーネス（M1〜M7・Phase 4B 比較）"
    )
    parser.add_argument(
        "--metrics",
        default="all",
        help="計測対象（カンマ区切り m1..m7, m5_paused, queue_switch, play_1w, play_4w, all, phase4b。既定: all）",
    )
    parser.add_argument("--output", default=None, help="JSON レポート出力先パス")
    parser.add_argument("--markdown", default=None, help="Markdown サマリ出力先パス")
    parser.add_argument("--skip-build", action="store_true", help="M1 の cargo build --release を省略")
    parser.add_argument(
        "--target",
        choices=("gpui",),
        default="gpui",
        help="計測対象バイナリ種別（既定: gpui）",
    )
    parser.add_argument("--binary", default=None, help="リリースバイナリの明示パス")
    parser.add_argument(
        "--backend",
        choices=VALID_BACKENDS,
        default="mpv",
        help="再生バックエンド指定（mpv | ytb-player | both。既定: mpv）",
    )
    parser.add_argument("--ytb-player-path", default=None, help="ytb-player 実行ファイルの明示パス")
    parser.add_argument("--ffmpeg-bin", default=None, help="FFmpeg 共有 DLL の bin ディレクトリ")
    parser.add_argument("--hwdec", default=None, help="分離 DB へ投入する mpv.hwdec 設定値（例: auto-safe, no）")
    parser.add_argument("--quality-preset", default=None, help="分離 DB へ投入する quality.preset 設定値")
    parser.add_argument("--m2-runs", type=int, default=3)
    parser.add_argument("--m2-mock", action="store_true", help="M2 をローカルモック HTTP サーバで計測")
    parser.add_argument("--m3-runs", type=int, default=5)
    parser.add_argument("--m4-runs", type=int, default=5)
    parser.add_argument("--m4-video-id", default=None, help="M4 計測対象の YouTube 動画 ID または URL")
    parser.add_argument("--m5-warmup", type=float, default=120.0)
    parser.add_argument("--m5-window", type=float, default=300.0)
    parser.add_argument("--m5-paused-video-id", default=None, help="M5 一時停止計測の動画 ID（未指定時は --m4-video-id）")
    parser.add_argument("--m5-paused-warmup", type=float, default=60.0)
    parser.add_argument("--m5-paused-window", type=float, default=180.0)
    parser.add_argument("--queue-switch-videos", default=None, help="連続再生キュー切替の 2 動画（vid1,vid2）")
    parser.add_argument("--queue-switch-runs", type=int, default=5)
    parser.add_argument("--play-1w-video-id", default=None, help="単窓再生計測の動画 ID（未指定時は --m4-video-id）")
    parser.add_argument("--play-4w-video-ids", default=None, help="4 窓再生計測の動画 ID（1 件指定で 4 窓複製、最大 4 件カンマ区切り）")
    parser.add_argument("--play-duration", type=float, default=30.0, help="単窓・4 窓再生の計測秒数（既定: 30）")
    parser.add_argument("--play-runs", type=int, default=1, help="単窓・4 窓再生の試行回数（既定: 1）")
    parser.add_argument("--m6-runs", type=int, default=5)
    parser.add_argument("--m7-runs", type=int, default=3)
    parser.add_argument("--m7-wait", type=float, default=60.0)
    args = parser.parse_args()

    try:
        selected = parse_metric_selection(args.metrics)
        queue_pair = _parse_video_pair(args.queue_switch_videos)
    except ValueError as e:
        print(f"引数エラー: {e}", file=sys.stderr)
        return 2

    binary = release_binary_path(args.binary, target=args.target)
    ytb_player_path = resolve_ytb_player_binary(args.ytb_player_path, app_binary=binary)
    ffmpeg_bin = resolve_ffmpeg_bin_dir(args.ffmpeg_bin)
    m5_paused_vid = args.m5_paused_video_id or args.m4_video_id
    play_1w_vid = args.play_1w_video_id or args.m4_video_id
    play_4w_vids = _parse_play_4w_videos(args.play_4w_video_ids, fallback_single=args.m4_video_id)

    report: dict[str, Any] = {
        "meta": {
            "timestamp": datetime.now(timezone.utc).isoformat(),
            "os": platform.system(),
            "os_release": platform.release(),
            "arch": platform.machine(),
            "python": platform.python_version(),
            "target": args.target,
            "backend": args.backend,
            "hwdec": args.hwdec,
            "quality_preset": args.quality_preset,
            "binary": str(binary),
            "ytb_player_path": str(ytb_player_path) if ytb_player_path else None,
            "ffmpeg_bin": str(ffmpeg_bin) if ffmpeg_bin else None,
        },
        "metrics": {},
    }

    if "m1" in selected:
        report["metrics"]["m1"] = measure_m1(
            binary, skip_build=args.skip_build, target=args.target
        )
    if "m2" in selected:
        report["metrics"]["m2"] = measure_m2(
            binary=binary, runs=args.m2_runs, mock=args.m2_mock
        )
    if "m3" in selected:
        report["metrics"]["m3"] = measure_m3(
            binary, runs=args.m3_runs, target=args.target
        )
    if "m6" in selected:
        report["metrics"]["m6"] = measure_m6(binary, runs=args.m6_runs)
    if "m7" in selected:
        report["metrics"]["m7"] = measure_m7(
            binary, runs=args.m7_runs, wait_sec=args.m7_wait, target=args.target
        )

    if args.backend == "both":
        ab: dict[str, dict[str, Any]] = {"mpv": {}, "ytb-player": {}}
        if "m4" in selected:
            if not args.m4_video_id:
                for b in ab:
                    ab[b]["m4"] = {"status": "skipped", "backend": b, "reason": "--m4-video-id が未指定"}
            else:
                pair_res = _measure_interleaved_pair(
                    "m4",
                    binary,
                    args.m4_runs,
                    args.hwdec,
                    args.quality_preset,
                    ytb_player_path,
                    ffmpeg_bin,
                    video_id=args.m4_video_id,
                )
                for b, r in pair_res.items():
                    ab[b]["m4"] = r
        if "m5" in selected:
            for b in ("mpv", "ytb-player"):
                ab[b]["m5"] = measure_m5(
                    binary,
                    warmup_sec=args.m5_warmup,
                    window_sec=args.m5_window,
                    backend=b,
                    hwdec=args.hwdec,
                    quality_preset=args.quality_preset,
                    ytb_player_path=ytb_player_path,
                    ffmpeg_bin=ffmpeg_bin,
                )
        if "m5_paused" in selected:
            for b in ("mpv", "ytb-player"):
                ab[b]["m5_paused"] = measure_m5_paused(
                    binary,
                    video_id=m5_paused_vid,
                    warmup_sec=args.m5_paused_warmup,
                    window_sec=args.m5_paused_window,
                    backend=b,
                    hwdec=args.hwdec,
                    quality_preset=args.quality_preset,
                    ytb_player_path=ytb_player_path,
                    ffmpeg_bin=ffmpeg_bin,
                )
        if "queue_switch" in selected:
            if not queue_pair:
                for b in ab:
                    ab[b]["queue_switch"] = {
                        "status": "skipped",
                        "backend": b,
                        "reason": "--queue-switch-videos が未指定",
                    }
            else:
                pair_res = _measure_interleaved_pair(
                    "queue_switch",
                    binary,
                    args.queue_switch_runs,
                    args.hwdec,
                    args.quality_preset,
                    ytb_player_path,
                    ffmpeg_bin,
                    video_pair=queue_pair,
                )
                for b, r in pair_res.items():
                    ab[b]["queue_switch"] = r
        if "play_1w" in selected:
            if not play_1w_vid:
                for b in ab:
                    ab[b]["play_1w"] = {"status": "skipped", "backend": b, "reason": "対象動画 ID 未指定"}
            else:
                pair_res = _measure_interleaved_pair(
                    "play_1w",
                    binary,
                    args.play_runs,
                    args.hwdec,
                    args.quality_preset,
                    ytb_player_path,
                    ffmpeg_bin,
                    video_ids=[play_1w_vid],
                    duration_sec=args.play_duration,
                )
                for b, r in pair_res.items():
                    ab[b]["play_1w"] = r
        if "play_4w" in selected:
            if not play_4w_vids:
                for b in ab:
                    ab[b]["play_4w"] = {"status": "skipped", "backend": b, "reason": "対象動画 ID 未指定"}
            else:
                pair_res = _measure_interleaved_pair(
                    "play_4w",
                    binary,
                    args.play_runs,
                    args.hwdec,
                    args.quality_preset,
                    ytb_player_path,
                    ffmpeg_bin,
                    video_ids=play_4w_vids,
                    duration_sec=args.play_duration,
                )
                for b, r in pair_res.items():
                    ab[b]["play_4w"] = r
        report["backends"] = ab
        report["comparison"] = evaluate_phase4b_criteria(ab["mpv"], ab["ytb-player"])
    else:
        b = args.backend
        if "m4" in selected:
            report["metrics"]["m4"] = measure_m4(
                binary=binary,
                video_id=args.m4_video_id,
                runs=args.m4_runs,
                backend=b,
                hwdec=args.hwdec,
                quality_preset=args.quality_preset,
                ytb_player_path=ytb_player_path,
                ffmpeg_bin=ffmpeg_bin,
            )
        if "m5" in selected:
            report["metrics"]["m5"] = measure_m5(
                binary,
                warmup_sec=args.m5_warmup,
                window_sec=args.m5_window,
                backend=b,
                hwdec=args.hwdec,
                quality_preset=args.quality_preset,
                ytb_player_path=ytb_player_path,
                ffmpeg_bin=ffmpeg_bin,
            )
        if "m5_paused" in selected:
            report["metrics"]["m5_paused"] = measure_m5_paused(
                binary,
                video_id=m5_paused_vid,
                warmup_sec=args.m5_paused_warmup,
                window_sec=args.m5_paused_window,
                backend=b,
                hwdec=args.hwdec,
                quality_preset=args.quality_preset,
                ytb_player_path=ytb_player_path,
                ffmpeg_bin=ffmpeg_bin,
            )
        if "queue_switch" in selected:
            report["metrics"]["queue_switch"] = measure_queue_switch(
                binary,
                video_pair=queue_pair,
                runs=args.queue_switch_runs,
                backend=b,
                hwdec=args.hwdec,
                quality_preset=args.quality_preset,
                ytb_player_path=ytb_player_path,
                ffmpeg_bin=ffmpeg_bin,
            )
        if "play_1w" in selected:
            report["metrics"]["play_1w"] = measure_multi_play(
                binary,
                video_ids=[play_1w_vid] if play_1w_vid else None,
                duration_sec=args.play_duration,
                runs=args.play_runs,
                backend=b,
                hwdec=args.hwdec,
                quality_preset=args.quality_preset,
                ytb_player_path=ytb_player_path,
                ffmpeg_bin=ffmpeg_bin,
            )
        if "play_4w" in selected:
            report["metrics"]["play_4w"] = measure_multi_play(
                binary,
                video_ids=play_4w_vids,
                duration_sec=args.play_duration,
                runs=args.play_runs,
                backend=b,
                hwdec=args.hwdec,
                quality_preset=args.quality_preset,
                ytb_player_path=ytb_player_path,
                ffmpeg_bin=ffmpeg_bin,
            )

    md = format_markdown_summary(report)
    print(md)

    if args.output:
        out_path = Path(args.output)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    if args.markdown:
        md_path = Path(args.markdown)
        md_path.parent.mkdir(parents=True, exist_ok=True)
        md_path.write_text(md + "\n", encoding="utf-8")

    return 0


if __name__ == "__main__":
    sys.exit(main())
