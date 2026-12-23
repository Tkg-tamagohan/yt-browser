#!/usr/bin/env python3
"""bench_baseline の単体テスト。

テスト ID:
  SC-12: bench_baseline のパーサ・集計・シード DB・ローカルモック M2 計測
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import bench_baseline  # noqa: E402


class TestBenchBaseline(unittest.TestCase):
    """SC-12: bench_baseline のパーサ・集計・シード DB・ローカルモック M2 計測。"""

    def test_parse_perf_jsonl_and_summarizers(self) -> None:
        log_text = "\n".join(
            [
                "2026-12-04T08:00:00Z INFO yb_perf: YB_PERF "
                + json.dumps({"event": "startup", "ts_ms": 10.0, "data": {"phase": "setup_start", "elapsed_ms": 10.0}}),
                json.dumps({"event": "startup", "ts_ms": 42.5, "data": {"phase": "db_ready", "elapsed_ms": 42.5}}),
                json.dumps({"event": "startup", "ts_ms": 95.0, "data": {"phase": "setup_done", "elapsed_ms": 95.0}}),
                json.dumps({"event": "startup", "ts_ms": 310.2, "data": {"phase": "dom_content_loaded", "elapsed_ms": 310.2, "client_ms": 150.1}}),
                json.dumps({"event": "http_rx", "ts_ms": 400.0, "data": {"source": "feed_rss", "status": 200, "content_length": 1200, "body_bytes": 1200}}),
                json.dumps({"event": "http_rx", "ts_ms": 410.0, "data": {"source": "ytapi", "status": 200, "content_length": None, "body_bytes": 800}}),
                json.dumps({"event": "mpv_launch", "ts_ms": 500.0, "data": {"socket_ready_ms": 62.5, "observe_done_ms": 112.5}}),
                json.dumps({"event": "mpv_file_loaded", "ts_ms": 1900.0, "data": {"instance_id": 1, "ttff_ms": 1450.0}}),
                json.dumps({"event": "wakeup", "ts_ms": 60_000.0, "data": {"worker": "FeedPoller"}}),
                json.dumps({"event": "wakeup", "ts_ms": 150_000.0, "data": {"worker": "FeedPoller"}}),
                json.dumps({"event": "wakeup", "ts_ms": 200_000.0, "data": {"worker": "LiveWaitPoller"}}),
                json.dumps({"event": "wakeup", "ts_ms": 430_000.0, "data": {"worker": "MetaResolver"}}),
            ]
        )
        records = bench_baseline.parse_perf_jsonl(log_text)
        self.assertEqual(len(records), 12)

        m2 = bench_baseline.summarize_m2_logs(records)
        self.assertEqual(m2["requests"], 2)
        self.assertEqual(m2["total_body_bytes"], 2000)
        self.assertEqual(m2["total_content_length_bytes"], 2000)

        records.insert(
            0,
            {"event": "startup", "ts_ms": 5.2, "data": {"phase": "tracing_ready", "elapsed_ms": 5.2}},
        )
        m3 = bench_baseline.summarize_m3_run(records)
        self.assertEqual(m3["tracing_ready_ms"], 5.2)
        self.assertEqual(m3["setup_start_ms"], 10.0)
        self.assertEqual(m3["db_ready_ms"], 42.5)
        self.assertEqual(m3["setup_done_ms"], 95.0)
        self.assertEqual(m3["dom_content_loaded_ms"], 310.2)
        self.assertEqual(m3["dom_content_loaded_client_ms"], 150.1)

        m4 = bench_baseline.summarize_m4_run(records)
        self.assertEqual(m4["socket_ready_ms"], 62.5)
        self.assertEqual(m4["observe_done_ms"], 112.5)
        self.assertEqual(m4["ipc_observe_delta_ms"], 50.0)
        self.assertEqual(m4["ttff_ms"], 1450.0)

        m5 = bench_baseline.summarize_m5_window(records, warmup_ms=120_000.0, window_ms=300_000.0)
        self.assertEqual(m5["total_wakeups"], 2)
        self.assertEqual(m5["by_worker"], {"FeedPoller": 1, "LiveWaitPoller": 1})
        self.assertEqual(m5["wakeups_per_min"], 0.4)

    def test_memory_parsers_and_metric_selection(self) -> None:
        smaps = "Rss:              12345 kB\nPss:               8192 kB\nPss_Anon:          4096 kB\n"
        self.assertEqual(bench_baseline.parse_linux_smaps_rollup_pss_bytes(smaps), 8192 * 1024)

        win_mem = bench_baseline.parse_windows_memory_json(
            json.dumps({
                "process_count": 3,
                "pids": [100, 200, 300],
                "working_set_bytes": 100 * 1024 * 1024,
                "private_bytes": 80 * 1024 * 1024,
            })
        )
        self.assertEqual(win_mem["process_count"], 3)
        self.assertEqual(win_mem["working_set_mib"], 100.0)
        self.assertEqual(win_mem["private_mib"], 80.0)

        self.assertEqual(bench_baseline.parse_metric_selection("all"), list(bench_baseline.ALL_METRICS))
        self.assertEqual(bench_baseline.parse_metric_selection("m1, m3, m1"), ["m1", "m3"])
        with self.assertRaises(ValueError):
            bench_baseline.parse_metric_selection("m99")

    def test_seed_feed_db_and_mock_m2_proxy(self) -> None:
        import sqlite3

        with tempfile.TemporaryDirectory() as td:
            db_path = Path(td) / "yt-browser.db"
            conn = sqlite3.connect(str(db_path))
            conn.executescript(
                """
                CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                CREATE TABLE channels (
                    channel_id TEXT PRIMARY KEY, title TEXT NOT NULL, thumbnail_url TEXT,
                    subscribed_at TEXT NOT NULL, last_polled_at TEXT
                );
                CREATE TABLE videos (
                    video_id TEXT PRIMARY KEY, channel_id TEXT NOT NULL, channel_title TEXT,
                    title TEXT NOT NULL, thumbnail_url TEXT, published_at TEXT, duration_sec INTEGER,
                    kind TEXT NOT NULL, is_read INTEGER NOT NULL, first_seen_at TEXT NOT NULL,
                    ingested INTEGER NOT NULL, kind_state INTEGER NOT NULL, meta_checked INTEGER NOT NULL
                );
                """
            )
            conn.close()
            bench_baseline.seed_feed_db(db_path, count=500, channel_count=20)
            conn = sqlite3.connect(str(db_path))
            v_count = conn.execute("SELECT COUNT(*) FROM videos WHERE is_read = 0 AND ingested = 1").fetchone()[0]
            c_count = conn.execute("SELECT COUNT(*) FROM channels").fetchone()[0]
            conn.close()
            self.assertEqual(v_count, 500)
            self.assertEqual(c_count, 20)

        m2_res = bench_baseline.measure_m2(runs=1, mock=True)
        self.assertEqual(m2_res["status"], "ok")
        self.assertEqual(m2_res["mode"], "mock")
        self.assertGreater(m2_res["median_wire_rx_bytes"], 0)
        self.assertEqual(m2_res["runs"][0]["rss_ok"], 20)
        self.assertTrue(m2_res["runs"][0]["search_ok"])

    def test_wire_proxy_large_payload_and_fail_closed_helpers(self) -> None:
        import os
        import socketserver
        import urllib.request

        # 1. 大容量（4 MiB）応答が BlockingIOError で途中切断されず完全中継されること
        payload = b"A" * (4 * 1024 * 1024)

        class _BigHandler(socketserver.BaseRequestHandler):
            def handle(self) -> None:
                self.request.recv(4096)
                header = (
                    f"HTTP/1.1 200 OK\r\nContent-Length: {len(payload)}\r\n"
                    "Connection: close\r\n\r\n"
                ).encode("ascii")
                self.request.sendall(header + payload)

        class _BigServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
            allow_reuse_address = True
            daemon_threads = True

        srv = _BigServer(("127.0.0.1", 0), _BigHandler)
        srv_port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            with bench_baseline.WireCountingProxy() as proxy:
                opener = urllib.request.build_opener(
                    urllib.request.ProxyHandler({"http": proxy.url})
                )
                with opener.open(f"http://127.0.0.1:{srv_port}/big", timeout=15) as r:
                    got = r.read()
                wire = proxy.stats.reset()
            self.assertEqual(len(got), len(payload))
            self.assertGreaterEqual(wire["rx_bytes"], len(payload))
            self.assertGreater(wire["tx_bytes"], 0)
        finally:
            srv.shutdown()
            srv.server_close()

        # 2. Windows メモリ JSON で pids に null が混入してもクラッシュしないこと
        empty_mem = bench_baseline.parse_windows_memory_json(
            json.dumps({
                "process_count": 0,
                "pids": [None],
                "working_set_bytes": 0,
                "private_bytes": 0,
            })
        )
        self.assertEqual(empty_mem["process_count"], 0)
        self.assertEqual(empty_mem["pids"], [])

        # 3. M6 レコード抽出と早期終了プロセスの fail-closed 検出
        m6_recs = [
            {"event": "startup", "ts_ms": 90.0, "data": {"phase": "m6_feed_data_ready", "client_ms": 11.2}},
            {"event": "startup", "ts_ms": 100.0, "data": {"phase": "m6_feed_render", "client_ms": 120.5}},
            {"event": "startup", "ts_ms": 190.0, "data": {"phase": "m6_feed_data_ready", "client_ms": 9.8}},
            {"event": "startup", "ts_ms": 200.0, "data": {"phase": "m6_feed_render", "client_ms": 110.0}},
            {"event": "startup", "ts_ms": 250.0, "data": {"phase": "m6_done", "client_ms": None}},
        ]
        self.assertEqual(bench_baseline.summarize_m6_records(m6_recs), [120.5, 110.0])
        self.assertEqual(bench_baseline.summarize_m6_data_ready_records(m6_recs), [11.2, 9.8])

        with tempfile.TemporaryDirectory() as td:
            missing_log = Path(td) / "none.jsonl"
            dead_proc = subprocess.Popen([sys.executable, "-c", "import sys; sys.exit(1)"])
            dead_proc.wait(timeout=5)
            reached, recs = bench_baseline._wait_for_perf_event(
                missing_log,
                lambda r: r.get("event") == "startup",
                timeout_sec=5.0,
                proc=dead_proc,
            )
            self.assertFalse(reached)
            self.assertEqual(recs, [])

        # 4. _kill_perf_tree が子プロセスを含めてプロセスツリーを確実に終了すること
        parent_code = (
            "import subprocess, sys, time; "
            "c = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)']); "
            "print(c.pid, flush=True); "
            "time.sleep(60)"
        )
        popen_kwargs: dict[str, object] = {
            "stdout": subprocess.PIPE,
            "stderr": subprocess.DEVNULL,
            "text": True,
        }
        if os.name != "nt":
            popen_kwargs["start_new_session"] = True
        parent = subprocess.Popen([sys.executable, "-c", parent_code], **popen_kwargs)
        try:
            child_pid_line = parent.stdout.readline().strip() if parent.stdout else ""
            self.assertTrue(child_pid_line.isdigit(), f"child pid 取得失敗: {child_pid_line!r}")
            child_pid = int(child_pid_line)
            bench_baseline._kill_perf_tree(parent)
            self.assertIsNotNone(parent.poll())
            # 子プロセスも回収されていること（OS ごとの終了反映待ちを短時間許容）
            dead = False
            for _ in range(20):
                if os.name == "nt":
                    chk = subprocess.run(
                        ["tasklist", "/FI", f"PID eq {child_pid}", "/NH"],
                        capture_output=True,
                        text=True,
                    )
                    if str(child_pid) not in chk.stdout:
                        dead = True
                        break
                else:
                    try:
                        os.kill(child_pid, 0)
                    except ProcessLookupError:
                        dead = True
                        break
                    else:
                        # POSIX コンテナ環境で PID 1 が wait() せずゾンビ（Z / X）として残る場合も終了済み扱い
                        status_path = Path(f"/proc/{child_pid}/status")
                        try:
                            status_text = status_path.read_text(encoding="utf-8", errors="ignore")
                        except OSError:
                            status_text = ""
                        for line in status_text.splitlines():
                            if line.startswith("State:"):
                                state_val = line.split(":", 1)[1].strip()
                                if state_val.startswith(("Z", "X")):
                                    dead = True
                                    break
                        if dead:
                            break
                import time as _time
                _time.sleep(0.1)
            self.assertTrue(dead, f"子プロセス {child_pid} が残留している")
        finally:
            if parent.stdout:
                parent.stdout.close()
            bench_baseline._kill_perf_tree(parent)

    def test_sc12_phase4b_metrics_seeding_and_env_resolution(self) -> None:
        import os
        import sqlite3

        # 既存 all の後方互換と phase4b エイリアス
        self.assertEqual(
            bench_baseline.parse_metric_selection("all"),
            ["m1", "m2", "m3", "m4", "m5", "m6", "m7"],
        )
        self.assertEqual(
            bench_baseline.parse_metric_selection("phase4b"),
            ["m4", "m5", "m5_paused", "queue_switch", "play_1w", "play_4w"],
        )
        self.assertEqual(
            bench_baseline.parse_metric_selection("m5_paused, queue_switch, play_1w, play_4w"),
            ["m5_paused", "queue_switch", "play_1w", "play_4w"],
        )

        # 分離 DB への player.backend / mpv.hwdec / quality.preset シード
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            db_path = td_path / "yt-browser.db"
            conn = sqlite3.connect(str(db_path))
            conn.execute("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            conn.close()

            bench_baseline.seed_player_settings_db(
                db_path, backend="ytb-player", hwdec="d3d11va-copy", quality_preset="2160p"
            )
            conn = sqlite3.connect(str(db_path))
            rows = dict(conn.execute("SELECT key, value FROM settings").fetchall())
            conn.close()
            self.assertEqual(rows["setup.deps_shown"], "1")
            self.assertEqual(rows["player.backend"], "ytb-player")
            self.assertEqual(rows["mpv.hwdec"], "d3d11va-copy")
            self.assertEqual(rows["quality.preset"], "2160p")
            self.assertEqual(rows["quality.format"], "bv*[height<=2160]+ba/b[height<=2160]")

            # アプリ本体プリセット識別子（1080 / 1080p60 / av1）も有効な yt-dlp 式へ写像されること
            for preset_id, expected_substr in (
                ("1080", "height<=1080"),
                ("1080p60", "fps>30"),
                ("av1", "vcodec^=av01"),
            ):
                bench_baseline.seed_player_settings_db(
                    db_path, backend="mpv", quality_preset=preset_id
                )
                conn = sqlite3.connect(str(db_path))
                qfmt = conn.execute(
                    "SELECT value FROM settings WHERE key = 'quality.format'"
                ).fetchone()[0]
                conn.close()
                self.assertIn(expected_substr, qfmt)

            with self.assertRaises(ValueError):
                bench_baseline.seed_player_settings_db(db_path, backend="invalid")

            # ytb-player バイナリと FFmpeg bin 解決 + 環境変数生成
            exe_name = "ytb-player.exe" if os.name == "nt" else "ytb-player"
            fake_worker = td_path / "target" / "release" / exe_name
            fake_worker.parent.mkdir(parents=True, exist_ok=True)
            fake_worker.write_bytes(b"fake")
            host = "windows" if os.name == "nt" else "linux"
            fake_ff_bin = td_path / ".ffmpeg-cache" / host / "ffmpeg" / "bin"
            fake_ff_bin.mkdir(parents=True, exist_ok=True)

            resolved = bench_baseline.resolve_ytb_player_binary(repo_root=td_path, env={})
            self.assertEqual(resolved, fake_worker)
            self.assertEqual(
                bench_baseline.resolve_ffmpeg_bin_dir(repo_root=td_path),
                fake_ff_bin,
            )
            ok, reason = bench_baseline.check_backend_available("ytb-player", fake_worker)
            self.assertTrue(ok)
            self.assertIsNone(reason)
            ok_missing, reason_missing = bench_baseline.check_backend_available("ytb-player", None)
            self.assertFalse(ok_missing)
            self.assertIsNotNone(reason_missing)

            extra_env = bench_baseline.build_backend_extra_env(
                "ytb-player", fake_worker, fake_ff_bin, base_env={"PATH": "orig"}
            )
            self.assertEqual(extra_env["YTB_PLAYER_PATH"], str(fake_worker))
            self.assertTrue(extra_env["PATH"].startswith(str(fake_ff_bin)))
            self.assertEqual(bench_baseline.build_backend_extra_env("mpv", fake_worker, fake_ff_bin), {})

    def test_sc12_phase4b_summarizers_tree_sampler_and_criteria(self) -> None:
        import os

        # 1. queue_switch / frame_drop_snapshot 集計
        qs_records = [
            {"event": "queue_switch_loaded", "ts_ms": 5000.0, "data": {"instance_id": 1, "ttff_ms": 620.5, "mode": "loadfile"}},
        ]
        qs = bench_baseline.summarize_queue_switch_run(qs_records)
        self.assertEqual(qs["ttff_ms"], 620.5)
        self.assertEqual(qs["mode"], "loadfile")
        self.assertFalse(qs["had_error"])

        fd_records = [
            {"event": "frame_drop_snapshot", "ts_ms": 1000.0, "data": {"instance_id": 1, "phase": "start", "frame_drop_count": 2, "fps": 60.0, "time_pos": 5.0, "video_resolution": "3840x2160", "codec": "av1"}},
            {"event": "frame_drop_snapshot", "ts_ms": 1001.0, "data": {"instance_id": 2, "phase": "start", "frame_drop_count": 0, "fps": 60.0, "time_pos": 4.0}},
            {"event": "frame_drop_snapshot", "ts_ms": 31000.0, "data": {"instance_id": 1, "phase": "end", "frame_drop_count": 8, "fps": 60.0, "time_pos": 35.0, "video_resolution": "3840x2160", "codec": "av1"}},
            {"event": "frame_drop_snapshot", "ts_ms": 31001.0, "data": {"instance_id": 2, "phase": "end", "frame_drop_count": 3, "fps": 60.0, "time_pos": 34.0, "video_resolution": "1920x1080", "codec": "vp9"}},
        ]
        fd = bench_baseline.summarize_frame_drop_snapshots(fd_records)
        self.assertEqual(fd["valid_window_count"], 2)
        self.assertEqual(fd["total_delta_drops"], 9)
        self.assertEqual(fd["video_resolutions"], ["3840x2160", "1920x1080"])
        self.assertEqual(fd["video_resolution"], "3840x2160,1920x1080")
        self.assertEqual(fd["codecs"], ["av1", "vp9"])
        self.assertEqual(fd["codec"], "av1,vp9")
        # 9 / (60 * 30 * 2) * 100 = 0.25%
        self.assertAlmostEqual(fd["overall_drop_rate_pct"], 0.25, places=3)
        self.assertIsNone(bench_baseline.compute_frame_drop_rate_pct(0, 5, 60.0, 10.0, 10.0))

        # 2. プロセスツリー時系列集計（負差分 PID の除外・親子内訳）
        mib = 1024 * 1024
        samples = [
            {
                "monotonic": 10.0,
                "root_pid": 100,
                "processes": {
                    100: {"name": "yt-browser.exe", "is_root": True, "cpu_sec": 1.0, "working_set_bytes": 100 * mib, "private_bytes": 80 * mib},
                    200: {"name": "ytb-player.exe", "is_root": False, "cpu_sec": 2.0, "working_set_bytes": 200 * mib, "private_bytes": 160 * mib},
                    300: {"name": "reused.exe", "is_root": False, "cpu_sec": 5.0, "working_set_bytes": 10 * mib, "private_bytes": 10 * mib},
                },
            },
            {
                "monotonic": 11.0,
                "root_pid": 100,
                "processes": {
                    100: {"name": "yt-browser.exe", "is_root": True, "cpu_sec": 1.1, "working_set_bytes": 100 * mib, "private_bytes": 80 * mib},
                    200: {"name": "ytb-player.exe", "is_root": False, "cpu_sec": 2.3, "working_set_bytes": 220 * mib, "private_bytes": 180 * mib},
                    300: {"name": "reused.exe", "is_root": False, "cpu_sec": 1.0, "working_set_bytes": 10 * mib, "private_bytes": 10 * mib},
                },
            },
        ]
        tree = bench_baseline.summarize_process_tree_samples(samples, logical_cpus=4)
        # delta_cpu = 0.1 + 0.3 = 0.4s over 1.0s => core 40%, system 10%（PID 300 は負差分で除外）
        self.assertAlmostEqual(tree["median_core_cpu_pct"], 40.0, places=2)
        self.assertAlmostEqual(tree["median_system_cpu_pct"], 10.0, places=2)
        self.assertAlmostEqual(tree["median_root_working_set_mib"], 100.0, places=2)
        self.assertAlmostEqual(tree["median_child_working_set_mib"], 220.0, places=2)

        # 自プロセスの実機スナップショット取得スモーク
        live = bench_baseline.sample_process_tree_snapshot(os.getpid())
        self.assertIn(os.getpid(), live["processes"])
        self.assertGreater(live["processes"][os.getpid()]["working_set_bytes"], 0)

        # 3. 昇格判断基準の PASS / FAIL / TRIGGER 判定と Markdown 比較表出力
        mpv_m = {
            "m4": {"status": "ok", "median_ttff_ms": 1000.0},
            "m5": {"status": "ok", "wakeups_per_min": 0.0},
            "m5_paused": {"status": "ok", "window_sec": 180.0, "wakeups_per_min": 4.0, "by_worker": {"spawn_emitter_watchdog": 12}},
            "queue_switch": {"status": "ok", "median_ttff_ms": 700.0},
            "play_1w": {"status": "ok", "median_system_cpu_pct": 10.0, "median_working_set_mib": 300.0, "median_private_mib": 250.0},
            "play_4w": {"status": "ok", "median_system_cpu_pct": 30.0, "median_working_set_mib": 900.0, "median_private_mib": 750.0, "overall_drop_rate_pct": 0.2},
        }
        ytb_pass = {
            "m4": {"status": "ok", "median_ttff_ms": 1090.0},
            "m5": {"status": "ok", "wakeups_per_min": 0.0},
            "m5_paused": {"status": "ok", "window_sec": 180.0, "wakeups_per_min": 4.0, "by_worker": {"spawn_emitter_watchdog": 12}},
            "queue_switch": {"status": "ok", "median_ttff_ms": 740.0},
            "play_1w": {"status": "ok", "median_system_cpu_pct": 11.0, "median_working_set_mib": 330.0, "median_private_mib": 270.0},
            "play_4w": {"status": "ok", "median_system_cpu_pct": 34.0, "median_working_set_mib": 1000.0, "median_private_mib": 820.0, "overall_drop_rate_pct": 0.5},
        }
        ev_pass = bench_baseline.evaluate_phase4b_criteria(mpv_m, ytb_pass)
        self.assertTrue(ev_pass["overall_passed"])
        self.assertEqual(ev_pass["failed_count"], 0)
        self.assertEqual(ev_pass["triggers"], [])

        ytb_trigger = {
            **ytb_pass,
            "m5_paused": {"status": "ok", "window_sec": 180.0, "wakeups_per_min": 4.5, "by_worker": {"spawn_emitter_watchdog": 12, "spawn_emitter": 2}},
            "play_4w": {**ytb_pass["play_4w"], "overall_drop_rate_pct": 1.8},
        }
        ev_fail = bench_baseline.evaluate_phase4b_criteria(mpv_m, ytb_trigger)
        self.assertFalse(ev_fail["overall_passed"])
        self.assertEqual(ev_fail["failed_count"], 1)
        self.assertEqual(ev_fail["triggers"], ["zero_copy_d3d11_frame_drop"])

        md = bench_baseline.format_markdown_summary(
            {
                "meta": {"os": "Windows", "arch": "AMD64", "timestamp": "2026-12-10T00:00:00Z"},
                "metrics": {},
                "backends": {"mpv": mpv_m, "ytb-player": ytb_trigger},
                "comparison": ev_fail,
            }
        )
        self.assertIn("Phase 4B-3 昇格判断基準 比較表", md)
        self.assertIn("zero_copy_d3d11_frame_drop", md)
        self.assertIn("TRIGGER", md)

        # エラー指標や 4 窓ドロップ率欠損が混在したときは黙って PASS にせずフェイルクローズする
        ytb_err = {
            "m5": {"status": "ok", "wakeups_per_min": 0.0},
            "m4": {"status": "error", "error": "timeout"},
            "play_4w": {"status": "ok", "median_system_cpu_pct": 10.0, "median_working_set_mib": 100.0, "median_private_mib": 100.0, "overall_drop_rate_pct": None},
        }
        ev_err = bench_baseline.evaluate_phase4b_criteria(mpv_m, ytb_err)
        self.assertFalse(ev_err["overall_passed"])
        self.assertGreaterEqual(ev_err["failed_count"], 2)
        err_ids = {c["id"] for c in ev_err["checks"] if c["status"] == "FAIL"}
        self.assertIn("m4_error", err_ids)
        self.assertIn("play_4w_drop_rate", err_ids)

        # 昇格必須指標が skipped のとき m5 のみ ok でも偽 PASS にしない
        mpv_skip = {
            "m5": {"status": "ok", "wakeups_per_min": 0.0},
            "m4": {"status": "skipped", "reason": "no video"},
            "play_1w": {"status": "skipped", "reason": "no video"},
            "play_4w": {"status": "skipped", "reason": "no video"},
        }
        ytb_skip = {
            "m5": {"status": "ok", "wakeups_per_min": 0.0},
            "m4": {"status": "skipped", "reason": "no worker"},
            "play_1w": {"status": "skipped", "reason": "no worker"},
            "play_4w": {"status": "skipped", "reason": "no worker"},
        }
        ev_skip = bench_baseline.evaluate_phase4b_criteria(mpv_skip, ytb_skip)
        self.assertFalse(ev_skip["overall_passed"])
        skip_fail_ids = {c["id"] for c in ev_skip["checks"] if c["status"] == "FAIL"}
        self.assertIn("m4_error", skip_fail_ids)
        self.assertIn("play_1w_error", skip_fail_ids)
        self.assertIn("play_4w_error", skip_fail_ids)

        # status == ok でも CPU / TTFF が None なら欠損 FAIL となること
        ev_none_cpu = bench_baseline.evaluate_phase4b_criteria(
            {
                "m4": {"status": "ok", "median_ttff_ms": 1000.0},
                "play_1w": {"status": "ok", "median_system_cpu_pct": 10.0, "median_working_set_mib": 200.0, "median_private_mib": 150.0},
            },
            {
                "m4": {"status": "ok", "median_ttff_ms": None},
                "play_1w": {"status": "ok", "median_system_cpu_pct": None, "median_working_set_mib": 200.0, "median_private_mib": 150.0},
            },
        )
        self.assertFalse(ev_none_cpu["overall_passed"])
        none_fail_ids = {c["id"] for c in ev_none_cpu["checks"] if c["status"] == "FAIL"}
        self.assertIn("m4_ttff", none_fail_ids)
        self.assertIn("play_1w_median_system_cpu_pct", none_fail_ids)

        # _aggregate_multi_play_runs: 4 窓中 1 窓のみ有効、または CPU 区間 0 は status == "error"
        agg_partial_win = bench_baseline._aggregate_multi_play_runs(
            ["v1", "v2", "v3", "v4"],
            30.0,
            "ytb-player",
            1,
            [
                {
                    "run": 1,
                    "reached": True,
                    "tree": {"interval_count": 29, "median_system_cpu_pct": 5.0},
                    "drops": {"valid_window_count": 1, "overall_drop_rate_pct": 0.0},
                }
            ],
        )
        self.assertEqual(agg_partial_win["status"], "error")
        self.assertIn("有効窓数不足", agg_partial_win["error"])

        agg_zero_cpu = bench_baseline._aggregate_multi_play_runs(
            ["v1"],
            1.0,
            "ytb-player",
            1,
            [
                {
                    "run": 1,
                    "reached": True,
                    "tree": {"interval_count": 0, "median_system_cpu_pct": None},
                    "drops": {"valid_window_count": 1, "overall_drop_rate_pct": 0.0},
                }
            ],
        )
        self.assertEqual(agg_zero_cpu["status"], "error")
        self.assertIn("CPU サンプリング区間不足", agg_zero_cpu["error"])

    def test_sc12_bench_package_reexports_and_cli_help(self) -> None:
        from _bench import process_sampler, report, runners, seed_and_proxy, summary

        self.assertIs(bench_baseline.parse_perf_jsonl, summary.parse_perf_jsonl)
        self.assertIs(bench_baseline.evaluate_phase4b_criteria, summary.evaluate_phase4b_criteria)
        self.assertIs(bench_baseline.WireCountingProxy, seed_and_proxy.WireCountingProxy)
        self.assertIs(bench_baseline.seed_feed_db, seed_and_proxy.seed_feed_db)
        self.assertIs(bench_baseline.sample_process_tree_snapshot, process_sampler.sample_process_tree_snapshot)
        self.assertIs(bench_baseline._kill_perf_tree, process_sampler._kill_perf_tree)
        self.assertIs(bench_baseline.measure_m2, runners.measure_m2)
        self.assertIs(bench_baseline._aggregate_multi_play_runs, runners._aggregate_multi_play_runs)
        self.assertIs(bench_baseline.format_markdown_summary, report.format_markdown_summary)
        self.assertIs(bench_baseline.parse_metric_selection, report.parse_metric_selection)
        self.assertEqual(bench_baseline.SCRIPTS_DIR, Path(__file__).resolve().parent)
        self.assertEqual(bench_baseline.ROOT, Path(__file__).resolve().parent.parent)

        proc = subprocess.run(
            [sys.executable, str(Path(__file__).resolve().parent / "bench_baseline.py"), "--help"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("--metrics", proc.stdout)
        self.assertIn("--backend", proc.stdout)
        self.assertIn("既定: ytb-player", proc.stdout)

    def test_w0c_m1_limit_player_size_and_objdump_fallback(self) -> None:
        from unittest import mock

        # W0C-01: M1 <= 20 MiB 自動 PASS / > 20 MiB 自動 FAIL・ytb-player 容量・llvm-objdump フォールバック
        sample_objdump = (
            "target/release/yt-browser.exe: file format coff-x86-64\n"
            "Sections:\n"
            "Idx Name          Size     VMA              Type\n"
            "  0 .text         00c00000 0000000140001000 TEXT\n"
            "  1 .rdata        00300000 0000000140c01000 DATA\n"
            "  2 .rsrc         00008000 0000000140f01000 DATA\n"
        )
        sections = bench_baseline.parse_llvm_objdump_sections(sample_objdump)
        self.assertEqual([s["name"] for s in sections], [".text", ".rdata", ".rsrc"])
        self.assertEqual(sections[0]["size_bytes"], 0x00C00000)

        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp).resolve()
            small_bin = tmp_dir / "yt-browser.exe"
            player_bin = tmp_dir / "ytb-player.exe"
            small_bin.write_bytes(b"\0" * (16 * 1024 * 1024))
            player_bin.write_bytes(b"\0" * (2 * 1024 * 1024))

            def fake_which(cmd: str) -> str | None:
                if cmd == "cargo-bloat":
                    return None
                if cmd == "llvm-objdump":
                    return "C:/LLVM/bin/llvm-objdump.exe"
                return None

            fake_proc = mock.Mock(returncode=0, stdout=sample_objdump, stderr="")
            with (
                mock.patch("shutil.which", side_effect=fake_which),
                mock.patch("subprocess.run", return_value=fake_proc),
            ):
                res_pass = bench_baseline.measure_m1(
                    small_bin, skip_build=True, ytb_player_path=player_bin
                )
            self.assertEqual(res_pass["status"], "ok")
            self.assertTrue(res_pass["passed"])
            self.assertEqual(res_pass["verdict"], "PASS")
            self.assertEqual(res_pass["limit_mib"], 20.0)
            self.assertEqual(res_pass["ytb_player_size_bytes"], 2 * 1024 * 1024)
            self.assertAlmostEqual(res_pass["total_binaries_size_mib"], 18.0, places=3)
            self.assertIsNotNone(res_pass["pe_sections"])
            self.assertEqual(res_pass["pe_sections"][0]["name"], ".text")

            over_bin = tmp_dir / "yt-browser-over.exe"
            over_bin.write_bytes(b"\0" * (20 * 1024 * 1024 + 1))
            with mock.patch("shutil.which", return_value=None):
                res_fail = bench_baseline.measure_m1(
                    over_bin, skip_build=True, ytb_player_path=player_bin
                )
            self.assertEqual(res_fail["status"], "ok")
            self.assertFalse(res_fail["passed"])
            self.assertEqual(res_fail["verdict"], "FAIL")

    def test_w0c_peak_window_max_vram_and_markdown(self) -> None:
        import os

        # W0C-02: OS PeakWorkingSetSize / PeakPagefileUsage と計測窓内 max(WS/Private) の分離および VRAM 集計
        mib = 1024 * 1024
        samples = [
            {
                "monotonic": 100.0,
                "root_pid": 10,
                "vram_dedicated_bytes": 120 * mib,
                "processes": {
                    10: {
                        "name": "yt-browser.exe",
                        "is_root": True,
                        "cpu_sec": 1.0,
                        "working_set_bytes": 100 * mib,
                        "private_bytes": 80 * mib,
                        "peak_working_set_bytes": 260 * mib,
                        "peak_pagefile_bytes": 210 * mib,
                        "vram_dedicated_bytes": 40 * mib,
                    },
                    20: {
                        "name": "ytb-player.exe",
                        "is_root": False,
                        "cpu_sec": 2.0,
                        "working_set_bytes": 150 * mib,
                        "private_bytes": 120 * mib,
                        "peak_working_set_bytes": 200 * mib,
                        "peak_pagefile_bytes": 170 * mib,
                        "vram_dedicated_bytes": 80 * mib,
                    },
                },
            },
            {
                "monotonic": 101.0,
                "root_pid": 10,
                "vram_dedicated_bytes": 160 * mib,
                "processes": {
                    10: {
                        "name": "yt-browser.exe",
                        "is_root": True,
                        "cpu_sec": 1.2,
                        "working_set_bytes": 110 * mib,
                        "private_bytes": 90 * mib,
                        "peak_working_set_bytes": 260 * mib,
                        "peak_pagefile_bytes": 210 * mib,
                        "vram_dedicated_bytes": 50 * mib,
                    },
                    20: {
                        "name": "ytb-player.exe",
                        "is_root": False,
                        "cpu_sec": 2.2,
                        "working_set_bytes": 180 * mib,
                        "private_bytes": 140 * mib,
                        "peak_working_set_bytes": 220 * mib,
                        "peak_pagefile_bytes": 180 * mib,
                        "vram_dedicated_bytes": 110 * mib,
                    },
                },
            },
        ]
        summary = bench_baseline.summarize_process_tree_samples(samples, logical_cpus=4)
        self.assertAlmostEqual(summary["window_max_working_set_mib"], 290.0, places=2)
        self.assertAlmostEqual(summary["window_max_private_mib"], 230.0, places=2)
        self.assertAlmostEqual(summary["peak_working_set_mib"], 480.0, places=2)
        self.assertAlmostEqual(summary["peak_pagefile_mib"], 390.0, places=2)
        self.assertAlmostEqual(summary["median_vram_dedicated_mib"], 140.0, places=2)
        self.assertAlmostEqual(summary["max_vram_dedicated_mib"], 160.0, places=2)

        # W0C-03: PDH VRAM インスタンス名パーサ（有効/不正混在）と実機スナップショットの Peak 取得
        self.assertEqual(
            bench_baseline.parse_pdh_vram_instance_pid(
                "pid_12345_luid_0x00000000_0x00012345_phys_0"
            ),
            12345,
        )
        self.assertIsNone(bench_baseline.parse_pdh_vram_instance_pid("_Total"))
        self.assertIsNone(bench_baseline.parse_pdh_vram_instance_pid("pid_abc_luid_0"))

        live = bench_baseline.sample_process_tree_snapshot(os.getpid())
        self.assertGreater(live["processes"][os.getpid()]["peak_working_set_bytes"], 0)
        if os.name == "nt":
            with bench_baseline.PdhVramSampler(min_interval_sec=5.0) as vram:
                live_vram = bench_baseline.sample_process_tree_snapshot(
                    os.getpid(), vram_sampler=vram
                )
                self.assertIn("vram_dedicated_bytes", live_vram)
                self.assertGreaterEqual(live_vram["vram_dedicated_bytes"], 0)

        # W0C-05: Markdown サマリに M1 PASS/ytb-player 容量・窓max/Peak/VRAM が併記されること
        md = bench_baseline.format_markdown_summary(
            {
                "meta": {"os": "Windows", "arch": "AMD64", "timestamp": "2026-12-17T04:00:00Z"},
                "metrics": {
                    "m1": {
                        "status": "ok",
                        "size_bytes": 16 * mib,
                        "size_mib": 16.0,
                        "limit_mib": 20.0,
                        "verdict": "PASS",
                        "ytb_player_size_mib": 2.27,
                        "pe_sections": [{"name": ".text", "size_bytes": 12 * mib}],
                    },
                    "m7": {
                        "status": "ok",
                        "os": "windows",
                        "wait_sec": 60.0,
                        "runs": [{}, {}, {}],
                        "median_working_set_mib": 59.7,
                        "median_private_mib": 52.25,
                        "median_peak_working_set_mib": 60.42,
                    },
                    "play_1w": {
                        "status": "ok",
                        "window_count": 1,
                        "median_system_cpu_pct": 4.2,
                        "median_core_cpu_pct": 33.6,
                        "median_working_set_mib": 270.0,
                        "window_max_working_set_mib": 290.0,
                        "peak_working_set_mib": 480.0,
                        "median_private_mib": 215.0,
                        "median_vram_dedicated_mib": 140.0,
                        "max_vram_dedicated_mib": 160.0,
                        "overall_drop_rate_pct": 0.0,
                    },
                },
            }
        )
        self.assertIn("PASS <= 20.0 MiB", md)
        self.assertIn("ytb-player 2.27 MiB", md)
        self.assertIn("WS 59.7 MiB (Peak 60.42) / Private 52.25 MiB", md)
        self.assertIn("窓max 290.0", md)
        self.assertIn("Peak 480.0", md)
        self.assertIn("VRAM 140.0 MiB (max 160.0)", md)

    def test_w0c_clean_build_re_resolves_ytb_player_after_m1(self) -> None:
        import os
        from unittest import mock

        # W0C-06: クリーンビルド状態で measure_m1 が生成した ytb-player を後続 M4 以降へ引き継ぐこと
        exe = "ytb-player.exe" if os.name == "nt" else "ytb-player"
        app_exe = "yt-browser.exe" if os.name == "nt" else "yt-browser"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp).resolve()
            app_bin = tmp_dir / app_exe
            player_bin = tmp_dir / exe
            out_json = tmp_dir / "out.json"
            captured_m4_player: list[Path | None] = []

            def fake_measure_m1(
                binary: Path,
                skip_build: bool = False,
                target: str = "gpui",
                ytb_player_path: Path | None = None,
            ) -> dict[str, object]:
                del skip_build, target, ytb_player_path
                binary.write_bytes(b"app")
                player_bin.write_bytes(b"player")
                return {
                    "status": "ok",
                    "size_bytes": 3,
                    "size_mib": 0.001,
                    "limit_mib": 20.0,
                    "passed": True,
                    "verdict": "PASS",
                    "ytb_player_size_bytes": 6,
                    "ytb_player_size_mib": 0.001,
                }

            def fake_measure_m4(**kwargs: object) -> dict[str, object]:
                captured_m4_player.append(kwargs.get("ytb_player_path"))  # type: ignore[arg-type]
                return {"status": "ok", "median_ttff_ms": 500.0, "video_id": "aqz-KE-bpKQ"}

            def fake_resolve(
                override: str | None = None,
                app_binary: Path | None = None,
                repo_root: Path = tmp_dir,
                env: dict[str, str] | None = None,
            ) -> Path | None:
                del override, repo_root, env
                assert app_binary is not None
                candidate = app_binary.parent / exe
                return candidate if candidate.exists() else None

            argv = [
                "bench_baseline.py",
                "--metrics",
                "m1,m4",
                "--binary",
                str(app_bin),
                "--m4-video-id",
                "aqz-KE-bpKQ",
                "--output",
                str(out_json),
            ]
            with (
                mock.patch.object(sys, "argv", argv),
                mock.patch.object(bench_baseline, "resolve_ytb_player_binary", side_effect=fake_resolve),
                mock.patch.object(bench_baseline, "measure_m1", side_effect=fake_measure_m1),
                mock.patch.object(bench_baseline, "measure_m4", side_effect=fake_measure_m4),
            ):
                rc = bench_baseline.main()

            self.assertEqual(rc, 0)
            self.assertEqual(captured_m4_player, [player_bin])
            saved = json.loads(out_json.read_text(encoding="utf-8"))
            self.assertEqual(saved["meta"]["ytb_player_path"], str(player_bin))


if __name__ == "__main__":
    unittest.main()
