"""M1〜M7 および Phase 4B 比較（m5_paused / queue_switch / multi_play）の計測ランナー。"""

from __future__ import annotations

import json
import os
import re
import shutil
import socketserver
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

from .process_sampler import (
    PdhVramSampler,
    _bootstrap_db,
    _kill_perf_tree,
    _launch_perf_app,
    _wait_for_perf_event,
    minimize_process_windows,
    sample_process_tree_snapshot,
    sample_tree_memory,
)
from .seed_and_proxy import (
    ROOT,
    WireCountingProxy,
    build_backend_extra_env,
    check_backend_available,
    seed_channels_db,
    seed_feed_db,
    seed_player_settings_db,
)
from .summary import (
    median_or_none,
    parse_perf_jsonl,
    summarize_frame_drop_snapshots,
    summarize_m2_logs,
    summarize_m3_run,
    summarize_m4_run,
    summarize_m5_window,
    summarize_m6_data_ready_records,
    summarize_m6_records,
    summarize_process_tree_samples,
    summarize_queue_switch_run,
)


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


M1_LIMIT_MIB = 20.0
M1_LIMIT_BYTES = int(M1_LIMIT_MIB * 1024 * 1024)
_OBJDUMP_SECTION_RE = re.compile(
    r"^\s*\d+\s+(\S+)\s+([0-9a-fA-F]+)\s+[0-9a-fA-F]+\s+(.+?)\s*$"
)


def parse_llvm_objdump_sections(text: str) -> list[dict[str, Any]]:
    """`llvm-objdump -h` のセクション一覧出力からサイズ降順の内訳を抽出する。"""
    sections: list[dict[str, Any]] = []
    for line in text.splitlines():
        m = _OBJDUMP_SECTION_RE.match(line)
        if not m:
            continue
        name = m.group(1)
        size_bytes = int(m.group(2), 16)
        sec_type = m.group(3).strip()
        sections.append(
            {
                "name": name,
                "size_bytes": size_bytes,
                "size_kib": round(size_bytes / 1024.0, 2),
                "type": sec_type,
            }
        )
    sections.sort(key=lambda s: s["size_bytes"], reverse=True)
    return sections


def measure_m1(
    binary: Path,
    skip_build: bool = False,
    target: str = "gpui",
    ytb_player_path: Path | None = None,
) -> dict[str, Any]:
    """M1: release ビルド後の strip 済みバイナリ容量（<= 20 MiB 自動判定）、`ytb-player` 容量、およびセクション内訳。"""
    del target
    if not skip_build:
        build_env = os.environ.copy()
        if os.name == "nt" and not build_env.get("FFMPEG_DIR"):
            cached_ff = ROOT / ".ffmpeg-cache" / "windows" / "ffmpeg"
            if cached_ff.is_dir():
                build_env["FFMPEG_DIR"] = str(cached_ff)
        subprocess.run(
            ["cargo", "build", "--release", "--locked", "-p", "ytb-gpui", "--bin", "yt-browser"],
            cwd=str(ROOT),
            env=build_env,
            check=True,
        )
        subprocess.run(
            ["cargo", "build", "--release", "--locked", "-p", "ytb-player", "--bin", "ytb-player"],
            cwd=str(ROOT),
            env=build_env,
            check=True,
        )
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    size_bytes = binary.stat().st_size
    size_mib = round(size_bytes / (1024 * 1024), 3)
    passed = size_bytes <= M1_LIMIT_BYTES
    verdict = "PASS" if passed else "FAIL"

    player_exe = "ytb-player.exe" if os.name == "nt" else "ytb-player"
    resolved_player = ytb_player_path or (binary.parent / player_exe)
    player_size_bytes: int | None = None
    player_size_mib: float | None = None
    player_bin_str: str | None = None
    if resolved_player.exists():
        player_size_bytes = resolved_player.stat().st_size
        player_size_mib = round(player_size_bytes / (1024 * 1024), 3)
        player_bin_str = str(resolved_player)

    bloat_output: str | None = None
    bloat_note: str | None = None
    pe_sections: list[dict[str, Any]] | None = None
    objdump_output: str | None = None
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
    elif shutil.which("llvm-objdump") is not None:
        res = subprocess.run(
            ["llvm-objdump", "-h", str(binary)],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
        )
        if res.returncode == 0:
            objdump_output = res.stdout.strip()
            pe_sections = parse_llvm_objdump_sections(objdump_output)
            bloat_note = "cargo-bloat 未導入（llvm-objdump -h セクション内訳へフォールバック）"
        else:
            bloat_note = f"llvm-objdump 実行失敗 (code={res.returncode}): {res.stderr.strip()[:200]}"
    else:
        bloat_note = "cargo-bloat / llvm-objdump 未導入（セクション内訳取得スキップ）"

    total_bytes = size_bytes + (player_size_bytes or 0)
    return {
        "status": "ok",
        "binary_path": str(binary),
        "size_bytes": size_bytes,
        "size_mib": size_mib,
        "limit_bytes": M1_LIMIT_BYTES,
        "limit_mib": M1_LIMIT_MIB,
        "passed": passed,
        "verdict": verdict,
        "ytb_player_binary_path": player_bin_str,
        "ytb_player_size_bytes": player_size_bytes,
        "ytb_player_size_mib": player_size_mib,
        "total_binaries_size_bytes": total_bytes if player_size_bytes is not None else None,
        "total_binaries_size_mib": (
            round(total_bytes / (1024 * 1024), 3) if player_size_bytes is not None else None
        ),
        "cargo_bloat_top30": bloat_output,
        "pe_sections": pe_sections,
        "objdump_sections_output": objdump_output,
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
        "median_tracing_ready_ms": median_or_none(
            [r["tracing_ready_ms"] for r in per_run if r["tracing_ready_ms"] is not None]
        ),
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
    backend: str = "ytb-player",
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
    backend: str = "ytb-player",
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
    backend: str = "ytb-player",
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
    backend: str = "ytb-player",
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
        with PdhVramSampler(min_interval_sec=5.0) as vram_sampler:
            while time.monotonic() < done_deadline:
                if proc.poll() is not None:
                    break
                samples.append(sample_process_tree_snapshot(proc.pid, vram_sampler=vram_sampler))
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

    resolutions = list(
        dict.fromkeys(
            res
            for r in ok_runs
            for res in ((r.get("drops") or {}).get("video_resolutions") or [])
            if isinstance(res, str) and res
        )
    )
    codecs = list(
        dict.fromkeys(
            c
            for r in ok_runs
            for c in ((r.get("drops") or {}).get("codecs") or [])
            if isinstance(c, str) and c
        )
    )
    return {
        "status": "ok",
        "backend": backend,
        "videos": video_ids,
        "window_count": len(video_ids),
        "duration_sec": duration_sec,
        "video_resolutions": resolutions,
        "video_resolution": ",".join(resolutions) if resolutions else None,
        "codecs": codecs,
        "codec": ",".join(codecs) if codecs else None,
        "runs": per_run,
        "median_system_cpu_pct": median_or_none(_vals("tree", "median_system_cpu_pct")),
        "median_core_cpu_pct": median_or_none(_vals("tree", "median_core_cpu_pct")),
        "median_working_set_mib": median_or_none(_vals("tree", "median_working_set_mib")),
        "window_max_working_set_mib": median_or_none(_vals("tree", "window_max_working_set_mib")),
        "peak_working_set_mib": median_or_none(_vals("tree", "peak_working_set_mib")),
        "median_root_working_set_mib": median_or_none(_vals("tree", "median_root_working_set_mib")),
        "median_child_working_set_mib": median_or_none(_vals("tree", "median_child_working_set_mib")),
        "median_private_mib": median_or_none(_vals("tree", "median_private_mib")),
        "window_max_private_mib": median_or_none(_vals("tree", "window_max_private_mib")),
        "peak_pagefile_mib": median_or_none(_vals("tree", "peak_pagefile_mib")),
        "median_root_private_mib": median_or_none(_vals("tree", "median_root_private_mib")),
        "median_child_private_mib": median_or_none(_vals("tree", "median_child_private_mib")),
        "median_vram_dedicated_mib": median_or_none(_vals("tree", "median_vram_dedicated_mib")),
        "max_vram_dedicated_mib": median_or_none(_vals("tree", "max_vram_dedicated_mib")),
        "overall_drop_rate_pct": median_or_none(_vals("drops", "overall_drop_rate_pct")),
        "max_window_drop_rate_pct": median_or_none(_vals("drops", "max_window_drop_rate_pct")),
    }


def measure_multi_play(
    binary: Path,
    video_ids: list[str] | None,
    duration_sec: float = 30.0,
    runs: int = 1,
    ready_timeout_sec: float = 120.0,
    backend: str = "ytb-player",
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
        data_ready_durations = summarize_m6_data_ready_records(records)
        had_error = any(
            r.get("event") == "startup" and (r.get("data") or {}).get("phase") == "m6_error"
            for r in records
        )
        if not reached or had_error or len(durations) < runs:
            return {
                "status": "error",
                "item_count": item_count,
                "runs_ms": durations,
                "runs_data_ready_ms": data_ready_durations,
                "error": (
                    f"M6 計測失敗 (reached={reached}, had_error={had_error}, "
                    f"samples={len(durations)}/{runs}, exit_code={exit_code})"
                ),
            }

    return {
        "status": "ok",
        "item_count": item_count,
        "runs_ms": durations,
        "runs_data_ready_ms": data_ready_durations,
        "median_data_ready_ms": median_or_none(data_ready_durations),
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
        peak_ws_vals = [
            float(r["peak_working_set_bytes"])
            for r in per_run
            if r.get("peak_working_set_bytes") is not None
        ]
        peak_pf_vals = [
            float(r["peak_pagefile_bytes"])
            for r in per_run
            if r.get("peak_pagefile_bytes") is not None
        ]
        med_ws = median_or_none(ws_vals)
        med_priv = median_or_none(priv_vals)
        med_peak_ws = median_or_none(peak_ws_vals)
        med_peak_pf = median_or_none(peak_pf_vals)
        return {
            "status": "ok",
            "os": "windows",
            "wait_sec": wait_sec,
            "runs": per_run,
            "median_working_set_bytes": med_ws,
            "median_working_set_mib": round((med_ws or 0.0) / (1024 * 1024), 2),
            "median_private_bytes": med_priv,
            "median_private_mib": round((med_priv or 0.0) / (1024 * 1024), 2),
            "median_peak_working_set_mib": (
                round(med_peak_ws / (1024 * 1024), 2) if med_peak_ws is not None else None
            ),
            "median_peak_pagefile_mib": (
                round(med_peak_pf / (1024 * 1024), 2) if med_peak_pf is not None else None
            ),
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
