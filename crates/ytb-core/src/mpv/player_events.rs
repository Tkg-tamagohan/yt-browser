//! mpv の IPC イベントポンプ、ロード失敗診断と自動再送、SponsorBlock スキップ処理。
use super::error_diag::{self, PlaybackErrorKind, YtdlErrorBuffer, END_MARKER_WAIT};
use super::player::{
    EndedSignal, LoadMeasureKind, MpvPlayer, RetryAttempt, SponsorState, PWM_TRANSITION_WAIT,
};
use super::player_args::video_aspect_of;
use super::IpcEvent;
use crate::model::{PlayStatus, PlayerAction};
use crate::ports::emit_event;
use crate::util::lock;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

/// player へ注入するためのイベントポンプ起動関数。
pub(crate) fn event_pump_boxed(
    player: Arc<MpvPlayer>,
    rx: mpsc::Receiver<IpcEvent>,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(event_pump(player, rx))
}

/// PiP 窓のアスペクト追従再適用を非同期タスクへ逃がす。
/// 連打時は `pip_reapply_seq` で最新世代だけを実行する。
/// フルスクリーン解除契機では WM 遷移中の geometry ドロップ（X11 等）を防ぐため
/// `delay`（`PWM_TRANSITION_WAIT`）を挟んでから再適用する。
fn schedule_pip_reapply(player: &Arc<MpvPlayer>, delay: Option<Duration>) {
    let seq = player.pip_reapply_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let p = Arc::clone(player);
    tokio::spawn(async move {
        if let Some(wait) = delay {
            tokio::time::sleep(wait).await;
        }
        // 後続の video-params やフルスクリーン解除が既に来ていれば最新側のタスクに譲る
        if p.pip_reapply_seq.load(Ordering::Relaxed) != seq {
            return;
        }
        if let Err(e) = p.reapply_pip_geometry().await {
            tracing::warn!(
                instance_id = p.instance_id(),
                error = %e,
                "PiP 窓のアスペクト追従に失敗"
            );
        }
    });
}

/// IPC イベントを状態スナップショットと終了通知へ変換するループ。
pub(super) async fn event_pump(player: Arc<MpvPlayer>, mut rx: mpsc::Receiver<IpcEvent>) {
    while let Some(ev) = rx.recv().await {
        match ev {
            IpcEvent::PropertyChange { name, data, .. } => {
                let eof_reached_now = name == "eof-reached" && data.as_bool().unwrap_or(false);
                // フルスクリーン状態の追従（FR-103、仕様決定 EJ）。
                // フルスクリーン中にアスペクト比変化で抑止された PiP 再適用があれば、
                // フルスクリーン解除時（true -> false）に遅延再適用する
                if name == "fullscreen" {
                    let is_fs = data.as_bool().unwrap_or(false);
                    let is_pip = lock(&player.state).pip;
                    let pip_fit = *lock(&player.pip_fit);
                    if lock(&player.fs_pip).on_fullscreen_change(is_fs, is_pip, pip_fit) {
                        schedule_pip_reapply(&player, Some(PWM_TRANSITION_WAIT));
                    }
                }
                // PiP のアスペクト追従（FR-19、仕様決定 AL・EJ）。
                // 比率が変わったときだけ窓を再フィットする（同一値の再通知や
                // アンロード時の null では動かさず、手動リサイズを維持する）。
                // フルスクリーン中は送信を抑止して解除時に遅延再適用する
                if name == "video-params" {
                    let aspect = video_aspect_of(&data);
                    let prev = std::mem::replace(&mut *lock(&player.video_aspect), aspect);
                    if aspect.is_some() && prev != aspect {
                        let is_pip = lock(&player.state).pip;
                        let pip_fit = *lock(&player.pip_fit);
                        if lock(&player.fs_pip).on_aspect_change_needs_reapply(is_pip, pip_fit) {
                            schedule_pip_reapply(&player, None);
                        }
                    }
                }
                let pos = if name == "time-pos" {
                    data.as_f64()
                } else {
                    None
                };
                player.apply_property(&name, data);
                // --keep-open=yes では EOF で end-file が発生せず mpv が pause で残るため、
                // observe 済みの eof-reached を終端（reason=eof）として扱う。
                // 先に apply_property で eof_reached=true / Ended 状態を確定してから終端監視タスクへ通知する。
                if eof_reached_now && player.terminal.on_eof() {
                    let _ = player.ended_tx.send(EndedSignal::eof_kept_open());
                }
                if let Some(pos) = pos {
                    sponsor_check(&player, pos);
                }
            }
            IpcEvent::Event { name, data } => match name.as_str() {
                "log-message" => {
                    let prefix = data
                        .get("prefix")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let text = data
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let is_end_marker = lock(&player.ytdl_errors).push_log_message(prefix, text);
                    if is_end_marker {
                        player.notify_ytdl_signal();
                    }
                }
                "end-file" => {
                    let reason = data
                        .get("reason")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    // replace（画質変更）由来の end-file は終了イベントとしない。
                    // 予約で消化されたものは新ファイルの読み込みが続くため
                    // loadfile 処理中フラグも維持する
                    if !player.terminal.on_end_file(&reason) {
                        continue;
                    }
                    // file-loaded 前の読み込み失敗は原因分類と 1 回自動再送（仕様決定 BJ・EA）を
                    // 別タスクへ逃がし、event_pump 自体は遅れて届く log-message を受け続けられるようにする
                    if reason == "error" && player.loading_age().is_some() {
                        let expected_gen = player.load_gen.load(Ordering::SeqCst);
                        let p = player.clone();
                        tokio::spawn(async move {
                            handle_load_error(p, expected_gen).await;
                        });
                        continue;
                    }
                    player.clear_load_requested_at();
                    player.end_loading();
                    player.on_end_file_for_prefetch();
                    {
                        let mut st = lock(&player.state);
                        st.state = PlayStatus::Ended;
                    }
                    player.notify_state_dirty();
                    let _ = player.ended_tx.send(EndedSignal::plain(reason));
                }
                "file-loaded" => {
                    // 新ファイルのロード完了。replace 予約の取りこぼしを掃除し、
                    // オープン完了として loadfile 猶予を終わらせる。
                    // 回復判定の基準時刻とループ連続エラー回数もここで更新する（仕様決定 BE・EA）
                    if crate::util::perf::enabled() {
                        if let Some((kind, ttff_ms)) = player.take_load_requested_elapsed_ms() {
                            match kind {
                                LoadMeasureKind::Initial => {
                                    crate::util::perf::log_mpv_file_loaded(
                                        player.instance_id(),
                                        ttff_ms,
                                    );
                                }
                                LoadMeasureKind::QueueSwitch(mode) => {
                                    crate::util::perf::log_queue_switch_loaded(
                                        player.instance_id(),
                                        ttff_ms,
                                        mode,
                                    );
                                }
                            }
                        }
                    }
                    player.terminal.on_file_loaded();
                    lock(&player.armed).reset_error_streak();
                    player.end_loading();
                    player.mark_healthy();
                    player.on_file_loaded_for_prefetch();
                }
                _ => {}
            },
            IpcEvent::Disconnected => {
                player.cancel_all_prefetch();
                lock(&player.ytdl_errors).mark_disconnected();
                player.notify_ytdl_signal();
                player.clear_load_requested_at();
                player.end_loading();
                if !player.terminal.on_disconnect() {
                    continue;
                }
                {
                    let mut st = lock(&player.state);
                    st.state = PlayStatus::Ended;
                }
                player.notify_state_dirty();
                let _ = player.ended_tx.send(EndedSignal::plain("process_exit"));
            }
        }
    }
}

/// 終端印（`youtube-dl failed`）または IPC 切断を最大 `wait_limit` まで待ち、
/// 世代一致時のみ保持バッファのスナップショットを返す（FR-95、仕様決定 EA）。
/// 待機中に `load_gen` が進んだ場合（新規読み込み開始やポンプ停止）は `None` を返す。
pub(super) async fn wait_for_load_error_snapshot(
    ytdl_errors: &Mutex<YtdlErrorBuffer>,
    ytdl_signal_tx: &watch::Sender<u64>,
    load_gen: &AtomicU64,
    expected_gen: u64,
    wait_limit: Duration,
) -> Option<Vec<String>> {
    let mut sig_rx = ytdl_signal_tx.subscribe();
    let deadline = tokio::time::Instant::now() + wait_limit;
    loop {
        if load_gen.load(Ordering::SeqCst) != expected_gen {
            return None;
        }
        if lock(ytdl_errors).is_ready_to_classify() {
            break;
        }
        match tokio::time::timeout_at(deadline, sig_rx.changed()).await {
            Ok(Ok(())) => continue,
            _ => break,
        }
    }
    if load_gen.load(Ordering::SeqCst) != expected_gen {
        return None;
    }
    Some(lock(ytdl_errors).snapshot())
}

/// 予約済み自動再送を実行してよいかの判定は player 側で行う。
/// `video_unavailable` は再送しても結果が変わらないため自動再送を省く（仕様決定 EA）。
pub(super) fn should_retry_load_error(kind: PlaybackErrorKind) -> bool {
    kind != PlaybackErrorKind::VideoUnavailable
}

/// 連続再生の終端準備は player 側で行う。
/// `file-loaded` 到達前の `end-file (reason="error")` を非同期で分類し、
/// 再送予約または原因付き終端通知を実行する（FR-95、仕様決定 BJ・EA）。
async fn handle_load_error(player: Arc<MpvPlayer>, expected_gen: u64) {
    let Some(lines) = wait_for_load_error_snapshot(
        &player.ytdl_errors,
        &player.ytdl_signal_tx,
        &player.load_gen,
        expected_gen,
        END_MARKER_WAIT,
    )
    .await
    else {
        return;
    };

    let summary = error_diag::classify(&lines);
    let sanitized = error_diag::sanitize_lines(&lines);
    tracing::warn!(
        instance_id = player.instance_id(),
        video_id = %player.video_id(),
        error_kind = summary.kind.as_str(),
        error_detail = summary.detail.as_deref().unwrap_or(""),
        ytdl_lines = ?sanitized,
        "再生開始に失敗（ytdl_hook 診断結果）"
    );

    let disconnected = lock(&player.ytdl_errors).is_disconnected();
    if !disconnected
        && (player.is_prefetched_manifest_load(expected_gen)
            || should_retry_load_error(summary.kind))
    {
        match player.try_begin_load_retry(expected_gen) {
            RetryAttempt::Stale => return,
            RetryAttempt::ManifestFallbackToLoadfile(retry_gen) => {
                // `load-manifest` 失敗時は `LOAD_RETRY_DELAY` なしで最大 1 回 `loadfile` へ即時フォールバックする
                player.clear_load_requested_at();
                let p = player.clone();
                tokio::spawn(
                    async move { p.retry_failed_load(retry_gen, expected_gen, true).await },
                );
                return;
            }
            RetryAttempt::Scheduled(retry_gen) => {
                // 自動再送は LOAD_RETRY_DELAY を含むため初回/切替 TTFF 計測対象から外す
                player.clear_load_requested_at();
                let p = player.clone();
                tokio::spawn(
                    async move { p.retry_failed_load(retry_gen, expected_gen, false).await },
                );
                return;
            }
            RetryAttempt::Exhausted => {}
        }
    } else if player.load_gen.load(Ordering::SeqCst) != expected_gen {
        return;
    }

    if player.load_gen.load(Ordering::SeqCst) != expected_gen {
        return;
    }
    player.clear_load_requested_at();
    player.end_loading();
    player.on_end_file_for_prefetch();
    {
        let mut st = lock(&player.state);
        st.state = PlayStatus::Ended;
    }
    player.notify_state_dirty();
    let _ = player.ended_tx.send(EndedSignal::with_error(summary));
}

/// スキップの seek に失敗した区間を再試行するまでの間隔。
const SPONSOR_RETRY_BACKOFF: Duration = Duration::from_secs(2);
/// 非同期 seek 実行中に後続の time-pos ティックで同じ区間を多重発火させないための仮バックオフ。
/// IPC コマンドタイムアウト（10 秒）より長めに取り、完了時に明示的に解除する。
const SPONSOR_INFLIGHT_GUARD: Duration = Duration::from_secs(12);

fn emit_sponsor_skipped(player: &MpvPlayer, seg: &crate::sponsor::ActiveSegment) {
    let payload = crate::sponsor::SkippedPayload {
        instance_id: player.instance_id(),
        video_id: player.video_id(),
        category: seg.category.clone(),
        segment: [seg.start, seg.end],
        action: crate::sponsor::action_name(seg.action),
    };
    emit_event(player.events.as_ref(), "sponsor://skipped", &payload);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SponsorSkipOutcome {
    Stale,
    Applied,
    Failed,
}

/// SponsorBlock 区間の世代照合による差し込みは player 側で行う。
/// 動画切替ロック（`video_switch_op`）と世代番号（`sponsor_gen`）を照合したうえで
/// SponsorBlock のスキップシークを実行し、切替後動画への誤シークと状態汚染を防ぐ。
pub(super) async fn execute_sponsor_skip<F, Fut, E>(
    sponsor: &Mutex<SponsorState>,
    sponsor_gen: &AtomicU64,
    video_switch_op: &tokio::sync::Mutex<()>,
    gen: u64,
    seg_idx: usize,
    send_seek: F,
) -> SponsorSkipOutcome
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    let _switch = video_switch_op.lock().await;
    if sponsor_gen.load(Ordering::Acquire) != gen {
        return SponsorSkipOutcome::Stale;
    }
    match send_seek().await {
        Ok(()) => {
            if sponsor_gen.load(Ordering::Acquire) != gen {
                return SponsorSkipOutcome::Stale;
            }
            {
                let mut sp = lock(sponsor);
                sp.backoff.remove(&seg_idx);
                sp.fired.insert(seg_idx);
            }
            SponsorSkipOutcome::Applied
        }
        Err(e) => {
            if sponsor_gen.load(Ordering::Acquire) != gen {
                return SponsorSkipOutcome::Stale;
            }
            // 失敗時は発火済みにせず通知も出さない。短いバックオフ後に再試行する
            tracing::warn!(error = %e, "SponsorBlock スキップの seek に失敗");
            lock(sponsor)
                .backoff
                .insert(seg_idx, Instant::now() + SPONSOR_RETRY_BACKOFF);
            SponsorSkipOutcome::Failed
        }
    }
}

/// time-pos が SponsorBlock 区間に入ったときの処理（設計書 §4.4）。
/// Skip は区間末尾への seek をバックグラウンドで実行して `sponsor://skipped`、
/// Notify は同イベントを即時に通知だけ送る。
/// 各区間は再生ごとに 1 回だけ発火する（戻って再侵入しても再発火しない）。
/// 発火済み区間とバックオフ中の区間は `next_candidate` が除外するので、
/// 区間が重なっていても未発火の候補に到達できる。
fn sponsor_check(player: &Arc<MpvPlayer>, pos: f64) {
    let picked = {
        let mut sp = lock(&player.sponsor);
        let gen = player.sponsor_gen.load(Ordering::Acquire);
        crate::sponsor::next_candidate(&sp.segments, &sp.fired, &sp.backoff, pos).map(|i| {
            match sp.segments[i].action {
                crate::sponsor::CategoryAction::Notify => {
                    sp.fired.insert(i);
                }
                crate::sponsor::CategoryAction::Skip => {
                    // seek IPC 応答を event_pump 上で待たず、並行発火も防ぐ
                    sp.backoff
                        .insert(i, Instant::now() + SPONSOR_INFLIGHT_GUARD);
                }
                crate::sponsor::CategoryAction::Off => {}
            }
            (gen, i, sp.segments[i].clone())
        })
    };
    let Some((gen, i, seg)) = picked else { return };
    if seg.action == crate::sponsor::CategoryAction::Skip {
        let p = Arc::clone(player);
        tokio::spawn(async move {
            let outcome = execute_sponsor_skip(
                &p.sponsor,
                &p.sponsor_gen,
                &p.video_switch_op,
                gen,
                i,
                || async { p.control(&PlayerAction::Seek { seconds: seg.end }).await },
            )
            .await;
            if outcome == SponsorSkipOutcome::Applied {
                emit_sponsor_skipped(&p, &seg);
            }
        });
        return;
    }
    emit_sponsor_skipped(player, &seg);
}
