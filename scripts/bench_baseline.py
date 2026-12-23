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
import json
import platform
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

_SCRIPTS_DIR = Path(__file__).resolve().parent
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))

from _bench.process_sampler import (  # noqa: E402, F401
    PdhVramSampler,
    _bootstrap_db,
    _kill_perf_tree,
    _launch_perf_app,
    _sample_process_tree_linux,
    _sample_process_tree_windows_ctypes,
    _wait_for_perf_event,
    minimize_process_windows,
    parse_linux_smaps_rollup_pss_bytes,
    parse_pdh_vram_instance_pid,
    parse_windows_memory_json,
    sample_process_tree_snapshot,
    sample_process_tree_vram_windows_pdh,
    sample_tree_memory,
    sample_tree_memory_linux,
    sample_tree_memory_windows,
)
from _bench.report import (  # noqa: E402, F401
    ALL_METRICS,
    PHASE4B_EXTRA_METRICS,
    PHASE4B_METRICS,
    VALID_BACKENDS,
    VALID_METRICS,
    _parse_play_4w_videos,
    _parse_video_pair,
    format_markdown_summary,
    parse_metric_selection,
)
from _bench.runners import (  # noqa: E402, F401
    DEFAULT_M2_CHANNELS,
    M1_LIMIT_BYTES,
    M1_LIMIT_MIB,
    _aggregate_m4_runs,
    _aggregate_multi_play_runs,
    _aggregate_queue_switch_runs,
    _install_seeded_db,
    _measure_interleaved_pair,
    _measure_m2_mock,
    _prepare_template_seeded_db,
    _run_m4_trial,
    _run_multi_play_trial,
    _run_queue_switch_trial,
    measure_m1,
    measure_m2,
    measure_m3,
    measure_m4,
    measure_m5,
    measure_m5_paused,
    measure_m6,
    measure_m7,
    measure_multi_play,
    measure_queue_switch,
    parse_llvm_objdump_sections,
)
from _bench.seed_and_proxy import (  # noqa: E402, F401
    QUALITY_PRESET_FORMATS,
    ROOT,
    SCRIPTS_DIR,
    WireCountingProxy,
    _ProxyHandler,
    _ProxyServer,
    _WireStats,
    build_backend_extra_env,
    check_backend_available,
    release_binary_path,
    resolve_ffmpeg_bin_dir,
    resolve_ytb_player_binary,
    seed_channels_db,
    seed_feed_db,
    seed_player_settings_db,
)
from _bench.summary import (  # noqa: E402, F401
    compute_frame_drop_rate_pct,
    evaluate_phase4b_criteria,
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
        default="ytb-player",
        help="再生バックエンド指定（mpv | ytb-player | both。既定: ytb-player）",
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
            binary,
            skip_build=args.skip_build,
            target=args.target,
            ytb_player_path=ytb_player_path,
        )
        # クリーンビルド直後に生成された ytb-player を後続指標（M4 / M5 / phase4b）へ引き継ぐ
        if ytb_player_path is None:
            ytb_player_path = resolve_ytb_player_binary(args.ytb_player_path, app_binary=binary)
            report["meta"]["ytb_player_path"] = (
                str(ytb_player_path) if ytb_player_path else None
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
