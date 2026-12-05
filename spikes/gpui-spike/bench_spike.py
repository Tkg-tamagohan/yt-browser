"""Phase 4-0 GPUI スパイク定量計測スクリプト（M1 / M3 / M7 およびクリーンビルド時間）。

Windows 対話 GUI 実機環境で gpui 単体構成と gpui-component 比較構成を計測し、
JSON および Markdown サマリーを出力する。
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

SPIKE_DIR = Path(__file__).resolve().parent
TARGET_EXE = SPIKE_DIR / "target" / "release" / "gpui-spike.exe"


def run_clean_release_build(features: str | None, out_bin: Path) -> dict:
    subprocess.run(["cargo", "clean"], cwd=SPIKE_DIR, check=True)
    cmd = ["cargo", "build", "--release"]
    if features:
        cmd += ["--features", features]
    t0 = time.perf_counter()
    subprocess.run(cmd, cwd=SPIKE_DIR, check=True)
    elapsed_sec = time.perf_counter() - t0
    out_bin.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(TARGET_EXE, out_bin)
    size_bytes = out_bin.stat().st_size
    return {
        "clean_build_sec": round(elapsed_sec, 2),
        "m1_bytes": size_bytes,
        "m1_mib": round(size_bytes / (1024 * 1024), 3),
        "binary_path": str(out_bin),
    }


def measure_m3(bin_path: Path, runs: int = 5) -> dict:
    values: list[float] = []
    wall_values: list[float] = []
    for i in range(runs):
        t0 = time.perf_counter()
        proc = subprocess.run(
            [str(bin_path), "--bench-first-frame"],
            capture_output=True,
            text=True,
            timeout=30,
            check=True,
        )
        wall_ms = (time.perf_counter() - t0) * 1000.0
        m = re.search(r"FIRST_FRAME_MS=([0-9.]+)", proc.stdout)
        if not m:
            raise RuntimeError(
                f"FIRST_FRAME_MS not found (run {i + 1}): stdout={proc.stdout!r}, stderr={proc.stderr!r}"
            )
        values.append(float(m.group(1)))
        wall_values.append(round(wall_ms, 3))
        time.sleep(0.5)
    return {
        "runs": runs,
        "first_frame_ms_list": [round(v, 3) for v in values],
        "first_frame_ms_median": round(statistics.median(values), 3),
        "first_frame_ms_min": round(min(values), 3),
        "first_frame_ms_max": round(max(values), 3),
        "wall_ms_median": round(statistics.median(wall_values), 3),
    }


def sample_windows_memory(pid: int) -> dict:
    ps = f"""
$p = Get-Process -Id {pid} -ErrorAction Stop
$perf = Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess = {pid}" -ErrorAction SilentlyContinue
$pws = if ($perf) {{ [int64]$perf.WorkingSetPrivate }} else {{ 0 }}
[PSCustomObject]@{{
    pid = $p.Id
    working_set_bytes = [int64]$p.WorkingSet64
    private_memory_bytes = [int64]$p.PrivateMemorySize64
    private_working_set_bytes = $pws
    handle_count = [int]$p.HandleCount
    thread_count = [int]$p.Threads.Count
}} | ConvertTo-Json -Compress
"""
    out = subprocess.check_output(
        ["powershell", "-NoProfile", "-Command", ps], text=True
    ).strip()
    data = json.loads(out)
    mib = 1024 * 1024
    data["working_set_mib"] = round(data["working_set_bytes"] / mib, 2)
    data["private_memory_mib"] = round(data["private_memory_bytes"] / mib, 2)
    data["private_working_set_mib"] = round(data["private_working_set_bytes"] / mib, 2)
    return data


def measure_m7(bin_path: Path, wait_sec: int = 60, runs: int = 3) -> dict:
    samples: list[dict] = []
    for _ in range(runs):
        proc = subprocess.Popen(
            [str(bin_path), "--bench-idle-sec", str(wait_sec + 5)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            time.sleep(wait_sec)
            if proc.poll() is not None:
                raise RuntimeError(f"Process exited early with code {proc.returncode}")
            samples.append(sample_windows_memory(proc.pid))
        finally:
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.terminate()
                proc.wait(timeout=5)
        time.sleep(1.0)
    return {
        "wait_sec": wait_sec,
        "runs": runs,
        "samples": samples,
        "private_working_set_mib_median": round(
            statistics.median(s["private_working_set_mib"] for s in samples), 2
        ),
        "private_memory_mib_median": round(
            statistics.median(s["private_memory_mib"] for s in samples), 2
        ),
        "working_set_mib_median": round(
            statistics.median(s["working_set_mib"] for s in samples), 2
        ),
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--wait-sec", type=int, default=60)
    parser.add_argument("--m3-runs", type=int, default=5)
    parser.add_argument("--m7-runs", type=int, default=3)
    parser.add_argument("--out", type=Path, default=None)
    args = parser.parse_args()

    bin_dir = Path(tempfile.gettempdir()) / "yt-browser-gpui-spike-bins"
    configs = [
        ("gpui_only", None, bin_dir / "gpui-spike-only.exe"),
        ("gpui_component", "with-component", bin_dir / "gpui-spike-component.exe"),
    ]

    results: dict[str, dict] = {}
    for name, feat, bin_path in configs:
        print(f"=== [{name}] ===", flush=True)
        entry: dict = {}
        if not args.skip_build:
            print(f"  clean release build (features={feat})...", flush=True)
            entry["build"] = run_clean_release_build(feat, bin_path)
            print(
                f"  build={entry['build']['clean_build_sec']}s, M1={entry['build']['m1_mib']} MiB",
                flush=True,
            )
        else:
            size_bytes = bin_path.stat().st_size
            entry["build"] = {
                "m1_bytes": size_bytes,
                "m1_mib": round(size_bytes / (1024 * 1024), 3),
                "binary_path": str(bin_path),
            }

        print(f"  measuring M3 ({args.m3_runs} runs)...", flush=True)
        entry["m3"] = measure_m3(bin_path, runs=args.m3_runs)
        print(
            f"  M3 median={entry['m3']['first_frame_ms_median']} ms "
            f"(min={entry['m3']['first_frame_ms_min']}, max={entry['m3']['first_frame_ms_max']})",
            flush=True,
        )

        print(f"  measuring M7 ({args.wait_sec}s x {args.m7_runs} runs)...", flush=True)
        entry["m7"] = measure_m7(bin_path, wait_sec=args.wait_sec, runs=args.m7_runs)
        print(
            f"  M7 median: PrivateWS={entry['m7']['private_working_set_mib_median']} MiB, "
            f"PrivateMem={entry['m7']['private_memory_mib_median']} MiB, "
            f"WS={entry['m7']['working_set_mib_median']} MiB",
            flush=True,
        )
        results[name] = entry

    output_json = json.dumps(results, indent=2, ensure_ascii=False)
    print("\n=== JSON RESULT ===")
    print(output_json)
    if args.out:
        args.out.write_text(output_json, encoding="utf-8")


if __name__ == "__main__":
    main()
