//! mpv の IPC イベントポンプ、ロード失敗診断と自動再送、SponsorBlock スキップ処理。
use super::state::{is_continuable_end_reason, EndedSignal, RetryAttempt, SponsorState};
use super::{LoadMeasureKind, MpvPlayer};
use crate::model::{PlayStatus, PlayerAction};
use crate::mpv::error_diag::{self, PlaybackErrorKind, YtdlErrorBuffer, END_MARKER_WAIT};
use crate::mpv::player_args::video_aspect_of;
use crate::mpv::IpcEvent;
use crate::ports::{emit_event, AppEvent, MediaTransportAction, PlayerWindowAction};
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

/// IPC イベントを状態スナップショットと終了通知へ変換するループ。
pub(super) async fn event_pump(player: Arc<MpvPlayer>, mut rx: mpsc::Receiver<IpcEvent>) {
    while let Some(ev) = rx.recv().await {
        match ev {
            IpcEvent::PropertyChange { name, data, .. } => {
                let eof_reached_now = name == "eof-reached" && data.as_bool().unwrap_or(false);
                // フルスクリーン状態の追従（respawn 復元および連続再生時の再保証用）
                if name == "fullscreen" {
                    let is_fs = data.as_bool().unwrap_or(false);
                    lock(&player.fs_track).on_fullscreen_change(is_fs);
                }
                // `video-params` 由来の表示アスペクト比を保持する（一括整列のセル内接配置に使用）
                if name == "video-params" {
                    let aspect = data.as_json().and_then(video_aspect_of);
                    *lock(&player.video_aspect) = aspect;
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
                    let mut signal = EndedSignal::eof_kept_open();
                    if player.is_ipc_disconnected().await {
                        signal.allow_continue = false;
                    }
                    let _ = player.ended_tx.send(signal);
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
                    let level = data
                        .get("level")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let text = data
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if player.loading_age().is_some() {
                        let is_end_marker =
                            lock(&player.ytdl_errors).push_log_message(prefix, text);
                        if is_end_marker {
                            player.notify_ytdl_signal();
                        }
                    } else {
                        lock(&player.runtime_errors).push_log_message(prefix, level, text);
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
                    if reason == "error" && player.loading_age().is_none() {
                        let runtime_lines = lock(&player.runtime_errors).snapshot();
                        let snap = player.snapshot();
                        player.prefetch.evict_cached_video(&snap.video_id);
                        tracing::warn!(
                            instance_id = player.instance_id(),
                            video_id = %snap.video_id,
                            position = snap.position,
                            duration = snap.duration,
                            runtime_lines = ?runtime_lines,
                            "再生開始後にエラーで終了しました"
                        );
                    }
                    player.clear_load_requested_at();
                    player.clear_pending_loadfile_key();
                    player.end_loading();
                    player.on_end_file_for_prefetch();
                    player.mutate_state(|st| {
                        let changed = st.state != PlayStatus::Ended;
                        st.state = PlayStatus::Ended;
                        ((), changed)
                    });
                    let signal = if is_continuable_end_reason(&reason)
                        && player.is_ipc_disconnected().await
                    {
                        EndedSignal::terminal_only(reason)
                    } else {
                        EndedSignal::plain(reason)
                    };
                    let _ = player.ended_tx.send(signal);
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
                    lock(&player.runtime_errors).clear();
                    player.end_loading();
                    player.mark_healthy();
                    player.on_file_loaded_for_prefetch();
                }
                "manifest-resolved" => {
                    player.record_resolved_manifest_event(&data);
                }
                "smtc-action" => {
                    if let Some(action) = parse_smtc_action(&data) {
                        emit_event(
                            player.events.as_ref(),
                            AppEvent::PlayerMediaAction {
                                instance_id: player.instance_id(),
                                action,
                            },
                        );
                    }
                }
                "player-action" => {
                    if let Some(action) = parse_player_action(&data) {
                        // 通常操作はブロードキャスト経由で ShellView へ届くため wake_host() を呼ばない。
                        emit_event(
                            player.events.as_ref(),
                            AppEvent::PlayerWindowAction {
                                instance_id: player.instance_id(),
                                action,
                            },
                        );
                    }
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
                player.mutate_state(|st| {
                    let changed = st.state != PlayStatus::Ended;
                    st.state = PlayStatus::Ended;
                    ((), changed)
                });
                let _ = player.ended_tx.send(EndedSignal::plain("process_exit"));
            }
        }
    }
}

/// `smtc-action` IPC イベントペイロードを `MediaTransportAction` へ変換する。
/// 未知の `action` 値や文字列以外の値は `None` を返して無視する。
pub(super) fn parse_smtc_action(data: &serde_json::Value) -> Option<MediaTransportAction> {
    match data.get("action").and_then(serde_json::Value::as_str) {
        Some("next") => Some(MediaTransportAction::Next),
        Some("previous") => Some(MediaTransportAction::Previous),
        _ => None,
    }
}

/// `player-action` IPC イベントペイロードを `PlayerWindowAction` へ変換する。
/// 未知の `action` 値や文字列以外・不正ペイロードは `None` を返して無視する。
pub(super) fn parse_player_action(data: &serde_json::Value) -> Option<PlayerWindowAction> {
    match data.get("action").and_then(serde_json::Value::as_str) {
        Some("screenshot") => Some(PlayerWindowAction::Screenshot),
        Some("set-quality") => {
            let raw = data.get("format").and_then(serde_json::Value::as_str)?;
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > crate::model::MAX_SETTING_VALUE_LEN
                || raw.chars().any(char::is_control)
            {
                return None;
            }
            Some(PlayerWindowAction::SetQuality {
                format: trimmed.to_string(),
            })
        }
        Some("cycle-loop") => Some(PlayerWindowAction::CycleLoop),
        Some("copy-link") => Some(PlayerWindowAction::CopyLink),
        Some("add-bookmark") => Some(PlayerWindowAction::AddBookmark),
        Some("chat-popout") => Some(PlayerWindowAction::ChatPopout),
        _ => None,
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
            RetryAttempt::ManifestFallbackToLoadfile {
                retry_gen,
                failed_video_id,
            } => {
                // `load-manifest` 失敗時は `LOAD_RETRY_DELAY` なしで最大 1 回 `loadfile` へ即時フォールバックする
                if let Some(failed_vid) = failed_video_id {
                    player.prefetch.evict_cached_video(&failed_vid);
                }
                player.clear_load_requested_at();
                let p = player.clone();
                tokio::spawn(
                    async move { p.retry_failed_load(retry_gen, expected_gen, true).await },
                );
                return;
            }
            RetryAttempt::Scheduled(retry_gen) => {
                if let Some(failed_vid) = player.pending_loadfile_video_id(expected_gen) {
                    player.prefetch.evict_cached_video(&failed_vid);
                }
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
    if let Some(failed_vid) = player.pending_loadfile_video_id(expected_gen) {
        player.prefetch.evict_cached_video(&failed_vid);
    }
    player.clear_load_requested_at();
    player.clear_pending_loadfile_key();
    player.end_loading();
    player.on_end_file_for_prefetch();
    player.mutate_state(|st| {
        let changed = st.state != PlayStatus::Ended;
        st.state = PlayStatus::Ended;
        ((), changed)
    });
    let allow_continue = !player.is_ipc_disconnected().await;
    let _ = player
        .ended_tx
        .send(EndedSignal::with_error(summary, allow_continue));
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
    emit_event(player.events.as_ref(), AppEvent::SponsorSkipped(payload));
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
