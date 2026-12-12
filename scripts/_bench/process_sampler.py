"""OS 別プロセスツリー PSS/CPU サンプリングと計測用プロセスの起動・終了。"""

from __future__ import annotations

import ctypes
import json
import os
import re
import shutil
import signal
import subprocess
import time
from pathlib import Path
from typing import Any

from .summary import parse_perf_jsonl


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
