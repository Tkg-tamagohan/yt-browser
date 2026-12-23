"""JSONL パース・各指標集計・プロセスツリー集計・Phase 4B 判定基準。"""

from __future__ import annotations

import json
import os
import statistics
from typing import Any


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
        "tracing_ready_ms": None,
        "setup_start_ms": None,
        "db_ready_ms": None,
        "setup_done_ms": None,
        "dom_content_loaded_ms": None,
        "dom_content_loaded_client_ms": None,
        "first_frame_ms": None,
    }
    key_map = {
        "tracing_ready": "tracing_ready_ms",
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


def summarize_m6_data_ready_records(records: list[dict[str, Any]]) -> list[float]:
    """`m6_feed_data_ready` レコード群から VSync 非量子化のデータ到着時間（ms）を抽出する。"""
    durations: list[float] = []
    for rec in records:
        if rec.get("event") != "startup":
            continue
        data = rec.get("data") or {}
        if data.get("phase") == "m6_feed_data_ready":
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
        resolution = next(
            (v.strip() for v in (e.get("video_resolution"), s.get("video_resolution")) if isinstance(v, str) and v.strip()),
            None,
        )
        codec = next(
            (v.strip() for v in (e.get("codec"), s.get("codec")) if isinstance(v, str) and v.strip()),
            None,
        )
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
                "video_resolution": resolution,
                "codec": codec,
            }
        )

    resolutions = list(
        dict.fromkeys(
            w["video_resolution"] for w in windows if isinstance(w.get("video_resolution"), str)
        )
    )
    codecs = list(
        dict.fromkeys(w["codec"] for w in windows if isinstance(w.get("codec"), str))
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
        "video_resolutions": resolutions,
        "video_resolution": ",".join(resolutions) if resolutions else None,
        "codecs": codecs,
        "codec": ",".join(codecs) if codecs else None,
        "total_delta_drops": total_delta_drops if valid_drop_rates else None,
        "total_expected_frames": round(total_expected_frames, 2) if valid_drop_rates else None,
        "overall_drop_rate_pct": overall_rate,
        "max_window_drop_rate_pct": max(valid_drop_rates) if valid_drop_rates else None,
    }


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
            "window_max_working_set_mib": None,
            "peak_working_set_mib": None,
            "peak_root_working_set_mib": None,
            "peak_child_working_set_mib": None,
            "median_root_working_set_mib": None,
            "median_child_working_set_mib": None,
            "median_private_mib": None,
            "max_private_mib": None,
            "window_max_private_mib": None,
            "peak_pagefile_mib": None,
            "median_root_private_mib": None,
            "median_child_private_mib": None,
            "median_vram_dedicated_mib": None,
            "max_vram_dedicated_mib": None,
            "max_process_count": 0,
        }

    ws_total_list: list[float] = []
    ws_root_list: list[float] = []
    ws_child_list: list[float] = []
    priv_total_list: list[float] = []
    priv_root_list: list[float] = []
    priv_child_list: list[float] = []
    peak_ws_total_list: list[float] = []
    peak_ws_root_list: list[float] = []
    peak_ws_child_list: list[float] = []
    peak_pf_total_list: list[float] = []
    vram_total_list: list[float] = []
    max_procs = 0

    for s in samples:
        procs = s.get("processes") or {}
        max_procs = max(max_procs, len(procs))
        r_ws = 0
        c_ws = 0
        r_priv = 0
        c_priv = 0
        r_peak_ws = 0
        c_peak_ws = 0
        t_peak_pf = 0
        has_peak_ws = False
        has_peak_pf = False
        proc_vram_sum = 0
        has_proc_vram = False
        for pinfo in procs.values():
            ws = int(pinfo.get("working_set_bytes") or 0)
            priv = int(pinfo.get("private_bytes") or 0)
            p_ws_raw = pinfo.get("peak_working_set_bytes")
            p_pf_raw = pinfo.get("peak_pagefile_bytes")
            vram_raw = pinfo.get("vram_dedicated_bytes")
            if pinfo.get("is_root"):
                r_ws += ws
                r_priv += priv
                if p_ws_raw is not None:
                    r_peak_ws += int(p_ws_raw)
                    has_peak_ws = True
            else:
                c_ws += ws
                c_priv += priv
                if p_ws_raw is not None:
                    c_peak_ws += int(p_ws_raw)
                    has_peak_ws = True
            if p_pf_raw is not None:
                t_peak_pf += int(p_pf_raw)
                has_peak_pf = True
            if vram_raw is not None:
                proc_vram_sum += int(vram_raw)
                has_proc_vram = True
        mib = 1024 * 1024
        ws_root_list.append(r_ws / mib)
        ws_child_list.append(c_ws / mib)
        ws_total_list.append((r_ws + c_ws) / mib)
        priv_root_list.append(r_priv / mib)
        priv_child_list.append(c_priv / mib)
        priv_total_list.append((r_priv + c_priv) / mib)
        if has_peak_ws:
            peak_ws_root_list.append(r_peak_ws / mib)
            peak_ws_child_list.append(c_peak_ws / mib)
            peak_ws_total_list.append((r_peak_ws + c_peak_ws) / mib)
        if has_peak_pf:
            peak_pf_total_list.append(t_peak_pf / mib)
        if s.get("vram_dedicated_bytes") is not None:
            vram_total_list.append(int(s["vram_dedicated_bytes"]) / mib)
        elif has_proc_vram:
            vram_total_list.append(proc_vram_sum / mib)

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

    win_max_ws = _max_or_none(ws_total_list)
    win_max_priv = _max_or_none(priv_total_list)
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
        "max_working_set_mib": win_max_ws,
        "window_max_working_set_mib": win_max_ws,
        "peak_working_set_mib": _max_or_none(peak_ws_total_list),
        "peak_root_working_set_mib": _max_or_none(peak_ws_root_list),
        "peak_child_working_set_mib": _max_or_none(peak_ws_child_list),
        "median_root_working_set_mib": median_or_none(ws_root_list),
        "median_child_working_set_mib": median_or_none(ws_child_list),
        "median_private_mib": median_or_none(priv_total_list),
        "max_private_mib": win_max_priv,
        "window_max_private_mib": win_max_priv,
        "peak_pagefile_mib": _max_or_none(peak_pf_total_list),
        "median_root_private_mib": median_or_none(priv_root_list),
        "median_child_private_mib": median_or_none(priv_child_list),
        "median_vram_dedicated_mib": median_or_none(vram_total_list),
        "max_vram_dedicated_mib": _max_or_none(vram_total_list),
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
