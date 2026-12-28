use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use ffmpeg::format::context::Input;
use ffmpeg::Packet;
use ffmpeg_next as ffmpeg;

use crate::error::{
    is_permanent_http_client_error_message, is_permanent_http_ffmpeg_error,
    redact_manifest_error_text, YtbError,
};

use super::open::{
    open_media_input_with_interrupts, open_media_input_with_interrupts_and_abort,
    open_media_input_with_interrupts_ffmpeg,
};
use super::queue::{DemuxEvent, DemuxPacketStream, SharedPacketMemory};
use super::{DemuxThreadState, AV_TIME_BASE_SECONDS, LIVE_JUMP_TIMEOUT};

/// split DASH 等で複数 demuxer のライブ復帰を原子的（2 相コミット）に揃えるための準備済みハンドル。
/// `commit()` を呼ばずに破棄した場合は自動ロールバックされ、既存入力・世代・パケットキューは変更されない。
pub struct PreparedLiveJump {
    pub(super) aborted: Arc<AtomicBool>,
    pub(super) interrupt: Arc<AtomicBool>,
    pub(super) memory: Arc<SharedPacketMemory>,
    pub(super) streams: Vec<Arc<DemuxPacketStream>>,
    pub(super) commit_tx: Option<mpsc::Sender<bool>>,
    pub(super) commit_ack_rx: mpsc::Receiver<Result<u64, String>>,
}

impl PreparedLiveJump {
    fn wake_waiters(&self) {
        self.memory.wake();
        for stream in &self.streams {
            stream.wake();
        }
    }

    pub fn commit(mut self) -> Result<u64, YtbError> {
        let Some(tx) = self.commit_tx.take() else {
            return Err(YtbError::InvalidInput(
                "ライブ復帰は既に確定済みです".into(),
            ));
        };
        if tx.send(true).is_err() {
            return Err(YtbError::InvalidInput("demuxer が停止しました".into()));
        }
        match self.commit_ack_rx.recv_timeout(LIVE_JUMP_TIMEOUT) {
            Ok(Ok(generation)) => Ok(generation),
            Ok(Err(error)) => Err(YtbError::InvalidInput(error)),
            Err(_) => {
                self.aborted.store(true, Ordering::Release);
                self.interrupt.store(true, Ordering::Release);
                self.wake_waiters();
                Err(YtbError::InvalidInput(
                    "demuxer ライブ復帰の確定がタイムアウトしました".into(),
                ))
            }
        }
    }

    pub fn rollback(mut self) {
        self.aborted.store(true, Ordering::Release);
        if let Some(tx) = self.commit_tx.take() {
            let _ = tx.send(false);
        }
        self.wake_waiters();
    }
}

impl Drop for PreparedLiveJump {
    fn drop(&mut self) {
        if let Some(tx) = self.commit_tx.take() {
            self.aborted.store(true, Ordering::Release);
            let _ = tx.send(false);
            self.wake_waiters();
        }
    }
}

pub(super) struct LiveJumpTwoPhase {
    pub(super) commit_rx: mpsc::Receiver<bool>,
    pub(super) commit_ack: mpsc::Sender<Result<u64, String>>,
}

pub(super) enum DemuxControl {
    Seek {
        target_seconds: f64,
        cache_leading_frames: bool,
        ack: mpsc::Sender<Result<u64, String>>,
    },
    JumpToLive {
        jump_id: u64,
        target_master_seconds: f64,
        aborted: Arc<AtomicBool>,
        ack: mpsc::Sender<Result<u64, String>>,
        two_phase: Option<LiveJumpTwoPhase>,
    },
    Stop,
}

pub(super) fn perform_seek(
    input: &mut Input,
    origin_seconds: f64,
    target_seconds: f64,
) -> Result<(), String> {
    let timestamp = ((target_seconds + origin_seconds).max(0.0) * AV_TIME_BASE_SECONDS) as i64;
    input.seek(timestamp, ..).map_err(|error| {
        let sanitized = redact_manifest_error_text(&error.to_string());
        format!("ictx.seek に失敗: {sanitized}")
    })
}

pub(super) struct ReopenFailure {
    pub(super) permanent_http_client_error: bool,
    pub(super) message: String,
}

pub(super) fn reopen_input_for_reconnect(state: &DemuxThreadState) -> Result<Input, ReopenFailure> {
    let reopened = open_media_input_with_interrupts_ffmpeg(
        &state.input,
        Arc::clone(&state.cancel),
        Arc::clone(&state.interrupt),
    )
    .map_err(|error| {
        let sanitized = redact_manifest_error_text(&error.to_string());
        let permanent_http_client_error = is_permanent_http_ffmpeg_error(&error)
            || is_permanent_http_client_error_message(&sanitized);
        ReopenFailure {
            permanent_http_client_error,
            message: format!("入力の再オープンに失敗: {sanitized}"),
        }
    })?;
    #[cfg(test)]
    if let Some(hook) = state.after_reopen_for_reconnect_hook.as_ref() {
        hook(state);
    }
    Ok(reopened)
}

pub(super) fn reopen_input(state: &DemuxThreadState) -> Result<Input, String> {
    open_media_input_with_interrupts(
        &state.input,
        Arc::clone(&state.cancel),
        Arc::clone(&state.interrupt),
    )
    .map_err(|error| {
        let sanitized = redact_manifest_error_text(&error.to_string());
        format!("入力の再オープンに失敗: {sanitized}")
    })
}

pub(super) fn reopen_input_with_abort(
    state: &DemuxThreadState,
    aborted: Arc<AtomicBool>,
) -> Result<Input, String> {
    open_media_input_with_interrupts_and_abort(
        &state.input,
        Arc::clone(&state.cancel),
        Arc::clone(&state.interrupt),
        aborted,
    )
    .map_err(|error| {
        let sanitized = redact_manifest_error_text(&error.to_string());
        format!("入力の再オープンに失敗: {sanitized}")
    })
}

pub(super) fn clear_and_broadcast_seek(
    state: &DemuxThreadState,
    target_seconds: f64,
    generation: u64,
    cache_leading_frames: bool,
) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.clear();
        queue.push_control(DemuxEvent::Seek {
            target_seconds,
            generation,
            cache_leading_frames,
        });
    }
}

pub(super) fn note_packet_position(
    state: &DemuxThreadState,
    positions: &mut (Option<f64>, Option<f64>),
    stream_index: usize,
    packet: &Packet,
) {
    let timestamp = packet.pts().or_else(|| packet.dts());
    let Some(timestamp) = timestamp else {
        return;
    };
    if state
        .video_stream
        .as_ref()
        .is_some_and(|(index, _)| *index == stream_index)
    {
        if let Some(time_base) = state.video_time_base {
            positions.0 = Some(timestamp as f64 * f64::from(time_base) - state.origin_seconds);
        }
    } else if state
        .audio_stream
        .as_ref()
        .is_some_and(|(index, _)| *index == stream_index)
    {
        if let Some(time_base) = state.audio_time_base {
            positions.1 = Some(timestamp as f64 * f64::from(time_base) - state.origin_seconds);
        }
    }
}

pub(super) fn current_stream_pts(positions: (Option<f64>, Option<f64>)) -> Option<f64> {
    match positions {
        (Some(video), Some(audio)) => Some(video.min(audio)),
        (Some(video), None) => Some(video),
        (None, Some(audio)) => Some(audio),
        (None, None) => None,
    }
}

pub(super) fn max_stream_pts(positions: (Option<f64>, Option<f64>)) -> Option<f64> {
    match positions {
        (Some(video), Some(audio)) => Some(video.max(audio)),
        (Some(video), None) => Some(video),
        (None, Some(audio)) => Some(audio),
        (None, None) => None,
    }
}

pub(super) fn resume_position_after_reopen(
    state: &DemuxThreadState,
    positions: (Option<f64>, Option<f64>),
) -> f64 {
    current_stream_pts(positions)
        .unwrap_or_else(|| *crate::sync::lock_or_recover(&state.last_seek_target_seconds))
}

pub(super) fn reset_positions_for_seek(
    state: &DemuxThreadState,
    local_positions: &mut (Option<f64>, Option<f64>),
    target_seconds: f64,
) {
    *crate::sync::lock_or_recover(&state.last_seek_target_seconds) = target_seconds;
    *crate::sync::lock_or_recover(&state.stream_positions) = (None, None);
    *local_positions = (None, None);
}

pub(super) fn broadcast_reconnect(state: &DemuxThreadState, discard_before_seconds: Option<f64>) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.push_control(DemuxEvent::Reconnect {
            discard_before_seconds,
        });
    }
}

/// 未処理の制御要求（`pending_controls > 0`）が無いことを確認した上で `interrupt` を解除する。
/// 解除中に別スレッドが制御要求を投入した場合は `interrupt` を `true` へ戻し `false` を返す。
pub(super) fn clear_interrupt_if_no_pending(
    interrupt: &AtomicBool,
    pending_controls: &AtomicUsize,
) -> bool {
    if pending_controls.load(Ordering::SeqCst) > 0 {
        return false;
    }
    interrupt.store(false, Ordering::SeqCst);
    if pending_controls.load(Ordering::SeqCst) > 0 {
        interrupt.store(true, Ordering::SeqCst);
        return false;
    }
    true
}

pub(super) fn process_control(
    ictx: &mut Input,
    state: &DemuxThreadState,
    control: DemuxControl,
    eof: &mut bool,
    local_positions: &mut (Option<f64>, Option<f64>),
) -> bool {
    match control {
        DemuxControl::Seek {
            target_seconds,
            cache_leading_frames,
            ack,
        } => {
            state.pending_controls.fetch_sub(1, Ordering::SeqCst);
            let _ = clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls);
            // 終端を超えた seek では EOF 直前へ clamp し、最終映像フレームを
            // decoder drain で提示できるようにする。ライブ等 duration 不明の入力は clamp しない。
            let seek_target_seconds = if state.duration_seconds.is_finite()
                && state.duration_seconds > 0.0
                && target_seconds > state.duration_seconds
            {
                (state.duration_seconds - 0.1).max(0.0)
            } else {
                target_seconds
            };
            let mut result = perform_seek(ictx, state.origin_seconds, seek_target_seconds);
            let mut interrupted_after_reopen = false;
            if result.is_err()
                && clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls)
            {
                match reopen_input(state) {
                    Ok(mut reopened) => {
                        #[cfg(test)]
                        if let Some(hook) = state.after_reopen_for_seek_hook.as_ref() {
                            hook(state);
                        }
                        if clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls)
                        {
                            result = perform_seek(
                                &mut reopened,
                                state.origin_seconds,
                                seek_target_seconds,
                            )
                            .map(|()| {
                                *ictx = reopened;
                            });
                        } else {
                            interrupted_after_reopen = true;
                        }
                    }
                    Err(error) => {
                        result = Err(error);
                    }
                }
            }
            let succeeded = result.is_ok();
            let ack_result = if succeeded {
                *eof = false;
                reset_positions_for_seek(state, local_positions, target_seconds);
                // 共有 generation は投入前ではなくシーク適用確定時にのみ採番し、
                // 拒否・失敗時の一時的な世代不一致窓と巻き戻し競合を防ぐ。
                let generation = state.generation.fetch_add(1, Ordering::AcqRel) + 1;
                clear_and_broadcast_seek(state, target_seconds, generation, cache_leading_frames);
                Ok(generation)
            } else {
                let err_msg = result.err().unwrap_or_else(|| "seek に失敗".to_string());
                if !interrupted_after_reopen {
                    // Seek 失敗時は DemuxEvent::Error を確定送出するため eof=true へ遷移させ、
                    // 直前のバックオフ中断で残った needs_reopen による旧位置再接続と二重エラーを防ぐ。
                    *eof = true;
                    for (_, queue) in [&state.video_stream, &state.audio_stream]
                        .into_iter()
                        .flatten()
                    {
                        queue.push_control(DemuxEvent::Error(err_msg.clone()));
                    }
                }
                Err(err_msg)
            };
            let _ = ack.send(ack_result);
            succeeded
        }
        DemuxControl::JumpToLive {
            jump_id,
            target_master_seconds,
            aborted,
            ack,
            two_phase,
        } => {
            state.pending_controls.fetch_sub(1, Ordering::SeqCst);
            let _ = clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls);
            if aborted.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                let _ = ack.send(Err("ライブ復帰が中断されました".to_string()));
                return false;
            }
            if !state.is_live {
                let _ = ack.send(Err("ライブ配信ではありません".to_string()));
                return false;
            }
            match reopen_input_with_abort(state, Arc::clone(&aborted)) {
                Ok(reopened) => {
                    let _ =
                        clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls);
                    if aborted.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                        let _ = ack.send(Err("ライブ復帰が中断されました".to_string()));
                        return false;
                    }
                    let commit_result_tx = if let Some(LiveJumpTwoPhase {
                        commit_rx,
                        commit_ack,
                    }) = two_phase
                    {
                        if ack.send(Ok(0)).is_err() {
                            return false;
                        }
                        match commit_rx.recv_timeout(LIVE_JUMP_TIMEOUT + Duration::from_secs(1)) {
                            Ok(true)
                                if !aborted.load(Ordering::Acquire)
                                    && !state.cancel.load(Ordering::Acquire) =>
                            {
                                commit_ack
                            }
                            _ => {
                                let _ = commit_ack
                                    .send(Err("ライブ復帰がキャンセルされました".to_string()));
                                return false;
                            }
                        }
                    } else {
                        ack
                    };
                    *ictx = reopened;
                    *eof = false;
                    *crate::sync::lock_or_recover(&state.stream_positions) = (None, None);
                    *local_positions = (None, None);
                    let generation = state.generation.fetch_add(1, Ordering::AcqRel) + 1;
                    for (_, queue) in [&state.video_stream, &state.audio_stream]
                        .into_iter()
                        .flatten()
                    {
                        queue.clear();
                        queue.push_control(DemuxEvent::LiveJump {
                            generation,
                            jump_id,
                            target_master_seconds,
                        });
                    }
                    let _ = commit_result_tx.send(Ok(generation));
                    true
                }
                Err(error) => {
                    let _ =
                        clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls);
                    let _ = ack.send(Err(error));
                    false
                }
            }
        }
        DemuxControl::Stop => false,
    }
}

pub(super) fn broadcast_eof(state: &DemuxThreadState) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.push_control(DemuxEvent::Eof);
    }
}

pub(super) fn broadcast_error(state: &DemuxThreadState, error: String) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.push_control(DemuxEvent::Error(error.clone()));
    }
}
