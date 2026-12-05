#!/usr/bin/env python3
"""yt-browser Phase 0 ベースライン計測ハーネス（Issue #236 / 親 Issue #235）。

M1〜M7 の定量指標を Windows（WebView2）および Linux（WebKitGTK）の
リリースバイナリで再現計測し、JSON と Markdown サマリを出力する。

依存は Python 3.10+ 標準ライブラリと、同梱の `scripts/e2e_dev.py` のみ。

使い方:
    python scripts/bench_baseline.py --metrics all --m4-video-id jNQXAC9IVRw --output baseline.json
    python scripts/bench_baseline.py --metrics m1,m3,m5,m7 --output baseline.json
    python scripts/bench_baseline.py --metrics m2 --m2-mock
    python scripts/bench_baseline.py --skip-build --metrics m6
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
SRC_TAURI = ROOT / "src-tauri"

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
                    upstream.sendall(rest)
                    server.stats.add(tx=len(rest))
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
                upstream.sendall(rebuilt)
                server.stats.add(tx=len(rebuilt))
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
                        upstream.sendall(data)
                        stats.add(tx=len(data))
                    else:
                        client.sendall(data)
                        stats.add(rx=len(data))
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


def release_binary_path(override: str | None = None, target: str = "tauri") -> Path:
    if override:
        return Path(override).resolve()
    base = "yt-browser-gpui" if target == "gpui" else "yt-browser"
    name = f"{base}.exe" if os.name == "nt" else base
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
    """Windows で親 PID と全子孫（WebView2 含む）の WorkingSet64 / PrivateMemorySize64 を合算する。"""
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
    """Linux で親 PID と全子孫（WebKitGTK 含む）の `/proc/<pid>/smaps_rollup` PSS を合算する。"""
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
    if os.name == "nt":
        wv2_dir = data_dir / "webview2"
        wv2_dir.mkdir(parents=True, exist_ok=True)
        env["WEBVIEW2_USER_DATA_FOLDER"] = str(wv2_dir)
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


def measure_m1(binary: Path, skip_build: bool = False, target: str = "tauri") -> dict[str, Any]:
    """M1: release ビルド後の strip 済みバイナリ容量と `cargo bloat --release -n 30`。"""
    if not skip_build:
        if target == "gpui":
            subprocess.run(
                ["cargo", "build", "--release", "-p", "ytb-gpui"],
                cwd=str(ROOT),
                check=True,
            )
        else:
            subprocess.run(
                ["cargo", "build", "--release", "--features", "tauri/custom-protocol"],
                cwd=str(SRC_TAURI),
                check=True,
            )
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    size_bytes = binary.stat().st_size
    bloat_output: str | None = None
    bloat_note: str | None = None
    if shutil.which("cargo-bloat") is not None:
        bloat_cmd = (
            ["cargo", "bloat", "--release", "-p", "ytb-gpui", "--bin", "yt-browser-gpui", "-n", "30"]
            if target == "gpui"
            else ["cargo", "bloat", "--release", "-n", "30"]
        )
        bloat_cwd = str(ROOT) if target == "gpui" else str(SRC_TAURI)
        res = subprocess.run(
            bloat_cmd,
            cwd=bloat_cwd,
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
    target: str = "tauri",
) -> dict[str, Any]:
    """M3: コールド起動〜`setup_start`/`db_ready`/`setup_done`〜初回描画完了（5 回中央値）。"""
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    ready_phase = "first_frame" if target == "gpui" else "dom_content_loaded"
    ready_key = "first_frame_ms" if target == "gpui" else "dom_content_loaded_ms"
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
    if target == "gpui":
        result["median_first_frame_ms"] = median_or_none(ready_vals)
    else:
        result["median_dom_content_loaded_ms"] = median_or_none(ready_vals)
    return result


def measure_m4(
    binary: Path,
    video_id: str | None,
    runs: int = 5,
    timeout_sec: float = 45.0,
) -> dict[str, Any]:
    """M4: リリースバイナリで再生初動 TTFF・`socket_ready_ms`・`observe_done_ms` を 5 回計測。

    `YB_PERF_M4_VIDEO_ID` 指定により Windows / Linux 双方で CDP に依存せず計測する。
    """
    if not video_id:
        return {
            "status": "skipped",
            "reason": "--m4-video-id が未指定のためスキップ（例: --m4-video-id jNQXAC9IVRw）",
        }
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}
    if shutil.which("mpv") is None:
        return {"status": "skipped", "reason": "mpv が PATH に見つからない"}

    per_run: list[dict[str, Any]] = []
    errors: list[str] = []
    with tempfile.TemporaryDirectory(prefix="yb-bench-m4-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        for i in range(runs):
            data_dir = tmp_path / f"run-{i + 1}"
            data_dir.mkdir(parents=True, exist_ok=True)
            log_file = tmp_path / f"perf-m4-{i + 1}.jsonl"
            proc = _launch_perf_app(
                binary,
                data_dir,
                log_file,
                extra_env={"YB_PERF_M4_VIDEO_ID": video_id},
            )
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
                per_run.append({"run": i + 1, "reached": reached, "exit_code": exit_code, **summary})
                if not reached or summary["ttff_ms"] is None:
                    errors.append(
                        f"run {i + 1}: mpv_file_loaded 未到達 (exit_code={exit_code})"
                    )
            finally:
                _kill_perf_tree(proc)
                time.sleep(1.5)

    ttff_vals = [r["ttff_ms"] for r in per_run if r["ttff_ms"] is not None]
    if len(ttff_vals) < runs:
        return {
            "status": "error",
            "video_id": video_id,
            "error": "; ".join(errors) or f"有効サンプル不足 ({len(ttff_vals)}/{runs})",
            "runs": per_run,
        }

    return {
        "status": "ok",
        "video_id": video_id,
        "runs": per_run,
        "median_socket_ready_ms": median_or_none(
            [r["socket_ready_ms"] for r in per_run if r["socket_ready_ms"] is not None]
        ),
        "median_observe_done_ms": median_or_none(
            [r["observe_done_ms"] for r in per_run if r["observe_done_ms"] is not None]
        ),
        "median_ipc_observe_delta_ms": median_or_none(
            [
                r["ipc_observe_delta_ms"]
                for r in per_run
                if r["ipc_observe_delta_ms"] is not None
            ]
        ),
        "median_ttff_ms": median_or_none(ttff_vals),
    }


def measure_m5(
    binary: Path,
    warmup_sec: float = 120.0,
    window_sec: float = 300.0,
) -> dict[str, Any]:
    """M5: 対象 0 件・再生停止状態で起動 `warmup_sec` 秒後から `window_sec` 秒間の起床集計。"""
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    with tempfile.TemporaryDirectory(prefix="yb-bench-m5-", ignore_cleanup_errors=True) as tmp:
        tmp_path = Path(tmp)
        data_dir = tmp_path / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        log_file = tmp_path / "perf-m5.jsonl"
        proc = _launch_perf_app(binary, data_dir, log_file)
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
                    "error": f"setup_done 到達前に終了またはタイムアウト (exit_code={proc.poll()})",
                }
            deadline = time.monotonic() + warmup_sec + window_sec + 2.0
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    return {
                        "status": "error",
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
            return {"status": "ok", **summary}
        finally:
            _kill_perf_tree(proc)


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
    target: str = "tauri",
) -> dict[str, Any]:
    """M7: 最小化・非表示 `wait_sec` 秒後の待機合計メモリ（3 回中央値）。"""
    if not binary.exists():
        return {"status": "error", "error": f"リリースバイナリが見つからない: {binary}"}

    ready_phase = "first_frame" if target == "gpui" else "dom_content_loaded"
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

    return "\n".join(lines)


def parse_metric_selection(raw: str) -> list[str]:
    val = raw.strip().lower()
    if val == "all":
        return list(ALL_METRICS)
    selected: list[str] = []
    for part in val.split(","):
        p = part.strip()
        if not p:
            continue
        if p not in ALL_METRICS:
            raise ValueError(f"未知のメトリクス指定: {p}（指定可能: {', '.join(ALL_METRICS)}, all）")
        if p not in selected:
            selected.append(p)
    if not selected:
        raise ValueError("メトリクスが 1 件も指定されていない")
    return selected


def main() -> int:
    parser = argparse.ArgumentParser(
        description="yt-browser Phase 0 ベースライン計測ハーネス（M1〜M7）"
    )
    parser.add_argument(
        "--metrics",
        default="all",
        help="計測対象（カンマ区切り m1,m2,... または all。既定: all）",
    )
    parser.add_argument("--output", default=None, help="JSON レポート出力先パス")
    parser.add_argument("--markdown", default=None, help="Markdown サマリ出力先パス")
    parser.add_argument("--skip-build", action="store_true", help="M1 の cargo build --release を省略")
    parser.add_argument(
        "--target",
        choices=("tauri", "gpui"),
        default="tauri",
        help="計測対象バイナリ種別（tauri / gpui。既定: tauri）",
    )
    parser.add_argument("--binary", default=None, help="リリースバイナリの明示パス")
    parser.add_argument("--m2-runs", type=int, default=3)
    parser.add_argument("--m2-mock", action="store_true", help="M2 をローカルモック HTTP サーバで計測")
    parser.add_argument("--m3-runs", type=int, default=5)
    parser.add_argument("--m4-runs", type=int, default=5)
    parser.add_argument("--m4-video-id", default=None, help="M4 計測対象の YouTube 動画 ID または URL")
    parser.add_argument("--m5-warmup", type=float, default=120.0)
    parser.add_argument("--m5-window", type=float, default=300.0)
    parser.add_argument("--m6-runs", type=int, default=5)
    parser.add_argument("--m7-runs", type=int, default=3)
    parser.add_argument("--m7-wait", type=float, default=60.0)
    args = parser.parse_args()

    try:
        selected = parse_metric_selection(args.metrics)
    except ValueError as e:
        print(f"引数エラー: {e}", file=sys.stderr)
        return 2

    binary = release_binary_path(args.binary, target=args.target)
    report: dict[str, Any] = {
        "meta": {
            "timestamp": datetime.now(timezone.utc).isoformat(),
            "os": platform.system(),
            "os_release": platform.release(),
            "arch": platform.machine(),
            "python": platform.python_version(),
            "target": args.target,
            "binary": str(binary),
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
    if "m4" in selected:
        report["metrics"]["m4"] = measure_m4(
            binary=binary, video_id=args.m4_video_id, runs=args.m4_runs
        )
    if "m5" in selected:
        report["metrics"]["m5"] = measure_m5(
            binary, warmup_sec=args.m5_warmup, window_sec=args.m5_window
        )
    if "m6" in selected:
        report["metrics"]["m6"] = measure_m6(binary, runs=args.m6_runs)
    if "m7" in selected:
        report["metrics"]["m7"] = measure_m7(
            binary, runs=args.m7_runs, wait_sec=args.m7_wait, target=args.target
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
