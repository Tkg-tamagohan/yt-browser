use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ffmpeg::format::context::Input;
use ffmpeg_next as ffmpeg;

use super::control::{
    broadcast_error, broadcast_reconnect, clear_interrupt_if_no_pending, perform_seek,
    reopen_input_for_reconnect,
};
use super::open::PREMATURE_EOF_RECHECK_ADVANCE_SECONDS;
use super::{DemuxThreadState, RECONNECT_BACKOFF_POLL_INTERVAL};

const RECONNECT_ATTEMPT_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(0),
    Duration::from_millis(250),
    Duration::from_millis(750),
];
const MAX_RECONNECT_EPISODES: u32 = 2;
const RECONNECT_PROGRESS_RESET_SECONDS: f64 = 2.0;
pub(super) const RECONNECT_PROGRESS_RESET_PACKETS: u64 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackoffWaitResult {
    Completed,
    Cancelled,
    Interrupted,
}

pub(super) fn wait_reconnect_backoff(
    delay: Duration,
    cancel: &AtomicBool,
    interrupt: &AtomicBool,
) -> BackoffWaitResult {
    if cancel.load(Ordering::Acquire) {
        return BackoffWaitResult::Cancelled;
    }
    if interrupt.load(Ordering::Acquire) {
        return BackoffWaitResult::Interrupted;
    }
    if delay.is_zero() {
        return BackoffWaitResult::Completed;
    }
    let deadline = Instant::now() + delay;
    loop {
        if cancel.load(Ordering::Acquire) {
            return BackoffWaitResult::Cancelled;
        }
        if interrupt.load(Ordering::Acquire) {
            return BackoffWaitResult::Interrupted;
        }
        let now = Instant::now();
        if now >= deadline {
            return BackoffWaitResult::Completed;
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(remaining.min(RECONNECT_BACKOFF_POLL_INTERVAL));
    }
}

#[derive(Debug, Default)]
pub(super) struct ReconnectTracker {
    pub(super) episodes: u32,
    pub(super) high_water_sec: Option<f64>,
    packets_since_reconnect: u64,
    saw_pts_since_reconnect: bool,
    pub(super) needs_reopen: bool,
    pub(super) pending_origin_error: Option<String>,
    pub(super) premature_eof_recheck_pending: bool,
    premature_eof_high_water_sec: Option<f64>,
}

impl ReconnectTracker {
    pub(super) fn reset_all(&mut self) {
        self.episodes = 0;
        self.high_water_sec = None;
        self.packets_since_reconnect = 0;
        self.saw_pts_since_reconnect = false;
        self.needs_reopen = false;
        self.pending_origin_error = None;
        self.premature_eof_recheck_pending = false;
        self.premature_eof_high_water_sec = None;
    }

    fn clear_recovery_progress(&mut self) {
        self.episodes = 0;
        self.high_water_sec = None;
        self.packets_since_reconnect = 0;
        self.saw_pts_since_reconnect = false;
        self.premature_eof_recheck_pending = false;
        self.premature_eof_high_water_sec = None;
    }

    pub(super) fn begin_premature_eof_recheck(&mut self, eof_position: f64) {
        self.premature_eof_recheck_pending = true;
        self.premature_eof_high_water_sec = Some(eof_position.max(0.0));
    }

    pub(super) fn clear_premature_eof_recheck(&mut self) {
        self.premature_eof_recheck_pending = false;
        self.premature_eof_high_water_sec = None;
    }

    pub(super) fn note_premature_eof_recheck_progress(&mut self, max_observed_pts: Option<f64>) {
        if !self.premature_eof_recheck_pending {
            return;
        }
        if let Some(pts) = max_observed_pts {
            let threshold = self.premature_eof_high_water_sec.or(self.high_water_sec);
            if threshold.is_none_or(|hw| pts > hw + PREMATURE_EOF_RECHECK_ADVANCE_SECONDS) {
                self.clear_premature_eof_recheck();
            }
        }
    }

    /// 新しい再接続エピソードを開始できるか判定し、可能ならエピソード数を進めて高水位を更新し
    /// 復帰目標位置を返す。
    pub(super) fn begin_episode(
        &mut self,
        current_pts: Option<f64>,
        fallback_position: f64,
    ) -> Option<f64> {
        if self.episodes >= MAX_RECONNECT_EPISODES {
            return None;
        }
        let observed = current_pts.map(|pts| pts.max(0.0));
        let candidate = observed.unwrap_or_else(|| {
            self.high_water_sec
                .unwrap_or_else(|| fallback_position.max(0.0))
        });
        let next_high_water = match self.high_water_sec {
            Some(prev) => prev.max(candidate),
            None => candidate,
        };
        self.high_water_sec = Some(next_high_water);
        self.episodes += 1;
        self.packets_since_reconnect = 0;
        self.saw_pts_since_reconnect = false;
        self.clear_premature_eof_recheck();
        Some(observed.unwrap_or(next_high_water))
    }

    /// `needs_reopen` から再接続を再開するときの復帰目標位置を返す。
    pub(super) fn resume_target_for_pending(
        &self,
        current_pts: Option<f64>,
        fallback_position: f64,
    ) -> f64 {
        current_pts
            .map(|pts| pts.max(0.0))
            .or(self.high_water_sec)
            .unwrap_or_else(|| fallback_position.max(0.0))
    }

    /// 再接続後のパケット進行を確認し、高水位から十分に前進したときのみエピソード数をリセットする。
    pub(super) fn note_packet_progress(
        &mut self,
        is_live: bool,
        observed_pts: Option<f64>,
    ) -> bool {
        if self.episodes == 0 || self.premature_eof_recheck_pending {
            return false;
        }
        self.packets_since_reconnect = self.packets_since_reconnect.saturating_add(1);
        if observed_pts.is_some() {
            self.saw_pts_since_reconnect = true;
        }
        let progressed = if is_live {
            match (self.high_water_sec, observed_pts) {
                (Some(high_water), Some(pts)) => {
                    pts >= high_water + RECONNECT_PROGRESS_RESET_SECONDS
                        && self.packets_since_reconnect >= RECONNECT_PROGRESS_RESET_PACKETS
                }
                (None, Some(pts)) => {
                    pts >= RECONNECT_PROGRESS_RESET_SECONDS
                        && self.packets_since_reconnect >= RECONNECT_PROGRESS_RESET_PACKETS
                }
                (_, None) => {
                    !self.saw_pts_since_reconnect
                        && self.packets_since_reconnect >= RECONNECT_PROGRESS_RESET_PACKETS
                }
            }
        } else {
            match (self.high_water_sec, observed_pts) {
                (Some(high_water), Some(pts)) => {
                    pts >= high_water + RECONNECT_PROGRESS_RESET_SECONDS
                }
                (None, Some(pts)) => pts >= RECONNECT_PROGRESS_RESET_SECONDS,
                (_, None) => {
                    !self.saw_pts_since_reconnect
                        && self.packets_since_reconnect >= RECONNECT_PROGRESS_RESET_PACKETS
                }
            }
        };
        if progressed {
            self.clear_recovery_progress();
        }
        progressed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReconnectEpisodeOutcome {
    Reconnected,
    Interrupted,
    Cancelled,
    Failed,
}

pub(super) fn attempt_reconnect_episode(
    ictx: &mut Input,
    state: &DemuxThreadState,
    origin_error: &str,
    resume_target: f64,
    episode: u32,
) -> ReconnectEpisodeOutcome {
    // 事前キャンセル・割り込み済みの呼び出しで再接続バッジを一瞬でも点灯させない。
    if state.cancel.load(Ordering::Acquire) {
        return ReconnectEpisodeOutcome::Cancelled;
    }
    if state.interrupt.load(Ordering::Acquire) {
        return ReconnectEpisodeOutcome::Interrupted;
    }
    let _reconnect_scope = state
        .reconnect_signal
        .as_ref()
        .map(|signal| signal.enter_episode());
    let mut last_attempt_error: Option<String> = None;
    for (attempt_idx, delay) in RECONNECT_ATTEMPT_BACKOFFS.into_iter().enumerate() {
        match wait_reconnect_backoff(delay, &state.cancel, &state.interrupt) {
            BackoffWaitResult::Completed => {}
            BackoffWaitResult::Cancelled => return ReconnectEpisodeOutcome::Cancelled,
            BackoffWaitResult::Interrupted => return ReconnectEpisodeOutcome::Interrupted,
        }
        match reopen_input_for_reconnect(state) {
            Ok(mut reopened) => {
                if state.cancel.load(Ordering::Acquire) {
                    return ReconnectEpisodeOutcome::Cancelled;
                }
                if state.interrupt.load(Ordering::Acquire)
                    || !clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls)
                {
                    return ReconnectEpisodeOutcome::Interrupted;
                }
                if state.is_live {
                    // ライブ配信では過去位置へシークせずライブエッジから再開する。
                    // 共有 LivePtsAnchor の再同期エポック更新は帯域外で行わず、
                    // インバンドの DemuxEvent::Reconnect { None } を受信した映像デコーダ側で
                    // キュー内旧パケット消費後に実行し、旧パケット誤確定と DASH 片側干渉を防ぐ。
                    // ReconnectEpisodeOutcome::Reconnected 返却時に呼び出し元の local_positions も同期リセットする。
                    *crate::sync::lock_or_recover(&state.stream_positions) = (None, None);
                    broadcast_reconnect(state, None);
                    *ictx = reopened;
                    tracing::warn!(
                        attempt = attempt_idx + 1,
                        episode,
                        "ライブ入力が切断されたためライブエッジから再接続しました"
                    );
                    return ReconnectEpisodeOutcome::Reconnected;
                }
                match perform_seek(&mut reopened, state.origin_seconds, resume_target) {
                    Ok(()) => {
                        // decoder 内の連続した圧縮状態は再接続後の packet と
                        // 整合しないため、通常 seek と同じ flush event を配信する。
                        // 既存 packet queue と decode 済み出力は保持し、
                        // decoder の圧縮状態だけを再接続境界で flush する。
                        // ReconnectEpisodeOutcome::Reconnected 返却時に呼び出し元の local_positions も同期リセットする。
                        *crate::sync::lock_or_recover(&state.stream_positions) = (None, None);
                        broadcast_reconnect(state, Some(resume_target));
                        *ictx = reopened;
                        tracing::warn!(
                            attempt = attempt_idx + 1,
                            episode,
                            resume_target_sec = resume_target,
                            "入力が切断されたため再接続しました"
                        );
                        return ReconnectEpisodeOutcome::Reconnected;
                    }
                    Err(seek_error) => {
                        // 再オープン直後のシーク失敗時は `reopened` を破棄して次バックオフで再オープンからやり直す。
                        drop(reopened);
                        if state.cancel.load(Ordering::Acquire) {
                            return ReconnectEpisodeOutcome::Cancelled;
                        }
                        if state.interrupt.load(Ordering::Acquire) {
                            return ReconnectEpisodeOutcome::Interrupted;
                        }
                        tracing::warn!(
                            attempt = attempt_idx + 1,
                            episode,
                            error = %seek_error,
                            "再接続後の位置復帰に失敗したため次バックオフへ進みます"
                        );
                        last_attempt_error = Some(seek_error);
                    }
                }
            }
            Err(reopen_failure) => {
                if state.cancel.load(Ordering::Acquire) {
                    return ReconnectEpisodeOutcome::Cancelled;
                }
                if state.interrupt.load(Ordering::Acquire) {
                    return ReconnectEpisodeOutcome::Interrupted;
                }
                if reopen_failure.permanent_http_client_error {
                    tracing::warn!(
                        attempt = attempt_idx + 1,
                        episode,
                        error = %reopen_failure.message,
                        "再オープンで確定 HTTP 4xx を受信したためバックオフ再接続を打ち切ります"
                    );
                    broadcast_error(
                        state,
                        format!(
                            "入力読み取りに失敗: {origin_error}; {}",
                            reopen_failure.message
                        ),
                    );
                    return ReconnectEpisodeOutcome::Failed;
                }
                tracing::warn!(
                    attempt = attempt_idx + 1,
                    episode,
                    error = %reopen_failure.message,
                    "再オープンに失敗したため次バックオフへ進みます"
                );
                last_attempt_error = Some(reopen_failure.message);
            }
        }
    }
    let final_error = last_attempt_error.unwrap_or_else(|| "再接続に失敗".to_string());
    tracing::warn!(
        episode,
        attempts = RECONNECT_ATTEMPT_BACKOFFS.len(),
        origin_error = %origin_error,
        final_error = %final_error,
        "バックオフ再接続の全試行に失敗しました"
    );
    broadcast_error(
        state,
        format!(
            "入力読み取りに失敗: {origin_error}; 再接続失敗 ({} 回試行): {final_error}",
            RECONNECT_ATTEMPT_BACKOFFS.len()
        ),
    );
    ReconnectEpisodeOutcome::Failed
}
