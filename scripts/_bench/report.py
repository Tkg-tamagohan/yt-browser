"""Markdown サマリ生成とメトリクス・動画引数パーサ。"""

from __future__ import annotations

from typing import Any

ALL_METRICS = ("m1", "m2", "m3", "m4", "m5", "m6", "m7")
PHASE4B_EXTRA_METRICS = ("m5_paused", "queue_switch", "play_1w", "play_4w")
PHASE4B_METRICS = ("m4", "m5", "m5_paused", "queue_switch", "play_1w", "play_4w")
VALID_METRICS = ALL_METRICS + PHASE4B_EXTRA_METRICS
VALID_BACKENDS = ("mpv", "ytb-player", "both")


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
        if m1.get("size_bytes") is not None:
            verdict = m1.get("verdict")
            verdict_suffix = f" [{verdict} <= {m1.get('limit_mib')} MiB]" if verdict else ""
            val = f"{m1.get('size_bytes'):,} B ({m1.get('size_mib')} MiB){verdict_suffix}"
            if m1.get("ytb_player_size_mib") is not None:
                val += f" / ytb-player {m1.get('ytb_player_size_mib')} MiB"
        else:
            val = "-"
        note = m1.get("cargo_bloat_note") or (
            "cargo bloat 取得済"
            if m1.get("cargo_bloat_top30")
            else ("llvm-objdump 取得済" if m1.get("pe_sections") else "")
        )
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
            tr_part = (
                f"tracing_ready {m3.get('median_tracing_ready_ms')} ms / "
                if m3.get("median_tracing_ready_ms") is not None
                else ""
            )
            val = (
                f"first_frame {m3.get('median_first_frame_ms')} ms "
                f"({tr_part}db_ready {m3.get('median_db_ready_ms')} ms / setup_done {m3.get('median_setup_done_ms')} ms)"
            )
        elif m3.get("median_dom_content_loaded_ms") is not None:
            tr_part = (
                f"tracing_ready {m3.get('median_tracing_ready_ms')} ms / "
                if m3.get("median_tracing_ready_ms") is not None
                else ""
            )
            val = (
                f"DOMContentLoaded {m3.get('median_dom_content_loaded_ms')} ms "
                f"({tr_part}db_ready {m3.get('median_db_ready_ms')} ms / setup_done {m3.get('median_setup_done_ms')} ms)"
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
        if m6.get("median_render_ms") is not None:
            dr_part = (
                f" (feed_data_ready {m6.get('median_data_ready_ms')} ms)"
                if m6.get("median_data_ready_ms") is not None
                else ""
            )
            val = f"{m6.get('median_render_ms')} ms{dr_part}"
        else:
            val = "-"
        row("M6", m6, val, m6.get("error") or f"items={m6.get('item_count')}, runs={len(m6.get('runs_ms') or [])}")

    m7 = metrics.get("m7")
    if m7:
        if m7.get("os") == "windows":
            if m7.get("median_working_set_mib") is not None:
                peak_part = (
                    f" (Peak {m7.get('median_peak_working_set_mib')})"
                    if m7.get("median_peak_working_set_mib") is not None
                    else ""
                )
                val = f"WS {m7.get('median_working_set_mib')} MiB{peak_part} / Private {m7.get('median_private_mib')} MiB"
            else:
                val = "-"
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
                if pm.get("median_system_cpu_pct") is not None:
                    ws_extra = ""
                    if pm.get("window_max_working_set_mib") is not None:
                        ws_extra += f" (窓max {pm.get('window_max_working_set_mib')})"
                    if pm.get("peak_working_set_mib") is not None:
                        ws_extra += f" (Peak {pm.get('peak_working_set_mib')})"
                    vram_part = (
                        f" / VRAM {pm.get('median_vram_dedicated_mib')} MiB (max {pm.get('max_vram_dedicated_mib')})"
                        if pm.get("median_vram_dedicated_mib") is not None
                        else ""
                    )
                    val = (
                        f"CPU {pm.get('median_system_cpu_pct')}% (1コア {pm.get('median_core_cpu_pct')}%) / "
                        f"WS {pm.get('median_working_set_mib')} MiB{ws_extra} / "
                        f"Priv {pm.get('median_private_mib')} MiB{vram_part} / "
                        f"Drop {pm.get('overall_drop_rate_pct')}%"
                    )
                else:
                    val = "-"
                fmt_parts = [p for p in (pm.get("video_resolution"), pm.get("codec")) if p]
                default_note = f"windows={pm.get('window_count')}"
                if fmt_parts:
                    default_note += f", {' '.join(fmt_parts)}"
                row(f"{prefix}{label}", pm, val, pm.get("reason") or pm.get("error") or default_note)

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
