use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(windows)]
use std::sync::Mutex;

use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::demux::{DemuxEvent, DemuxPacketStream, LivePtsAnchor};
use crate::error::{redact_manifest_error_text, YtbError};
use crate::model::{HwDecodeMode, PlaneBufferPool, TimedYuv420Frame};
#[cfg(windows)]
use crate::render::{D3d11DeviceProvider, ReentrantDeviceLock};

use super::cpu_video_queue_capacity;
use super::frame_cache::VideoPlaybackShared;
use super::hdr::VideoScalerState;
use super::hwdec::open_video_decoder;
#[cfg(windows)]
use super::hwdec::ZeroCopyState;

mod drain;
mod hw_transfer;
mod reinit;

use drain::{
    convert_decoded_video_frame, drain_video_frames, set_decoder_skip_nonref, wait_for_queue_space,
    VideoDecodeTimeline,
};
#[cfg(test)]
pub(super) use drain::{
    normalized_pts_seconds, record_skipped_seek_frame, CatchupGuard, CatchupPacketDecision,
    CatchupStage, LivePtsDecision, VideoCatchupController, CATCHUP_STAGE1_MAX_CONSECUTIVE_SKIPS,
    CATCHUP_STAGE3_COOLDOWN, CATCHUP_STAGE3_MAX_PACKET_SKIPS,
};
#[cfg(not(test))]
use drain::{CatchupGuard, CatchupPacketDecision, VideoCatchupController};
pub(super) use drain::{LivePtsResyncTracker, SeekEdgeFrame};
pub(super) use hw_transfer::HwTransferScratch;
#[cfg(test)]
pub(super) use hw_transfer::{
    copy_reused_transfer_scalar_props, is_hardware_video_frame, prepare_reused_transfer_buffer,
    should_reset_reused_transfer_buffer, HwFrameShape,
};
#[cfg(all(test, windows))]
pub(super) use hw_transfer::{
    d3d12_readback_format_from_sw_format, release_direct_display_buffer_if_needed,
    transfer_hardware_frame_reused, try_transfer_d3d12_direct, D3d12DirectOutcome,
};
use reinit::active_video_decoder_backend;
#[cfg(windows)]
use reinit::{reinitialize_d3d11_zero_copy_or_fallback, D3d11ReinitOutcome};

pub(super) const MAX_KEYFRAME_SKIP_PACKETS: u32 = 120;
pub(super) const MAX_CONSECUTIVE_INVALID_DATA: u32 = 8;

struct VideoDecodeError {
    error: YtbError,
    is_invalid_data: bool,
}

impl VideoDecodeError {
    fn from_ffmpeg(error: ffmpeg::Error) -> Self {
        let is_invalid_data = matches!(error, ffmpeg::Error::InvalidData);
        Self {
            error: YtbError::from(error),
            is_invalid_data,
        }
    }

    fn from_ytb(error: YtbError) -> Self {
        Self {
            error,
            is_invalid_data: false,
        }
    }
}

pub(super) struct PreparedVideoDecoder {
    pub(super) decoder: Option<ffmpeg::decoder::Video>,
    pub(super) hardware_copy: bool,
    pub(super) hwdec_mode: HwDecodeMode,
    #[cfg(windows)]
    pub(super) zero_copy: Option<ZeroCopyState>,
    #[cfg(windows)]
    pub(super) device_provider: Option<D3d11DeviceProvider>,
    #[cfg(windows)]
    pub(super) zero_copy_device_lock: Arc<Mutex<Option<Arc<ReentrantDeviceLock>>>>,
    pub(super) parameters: ffmpeg::codec::Parameters,
    pub(super) time_base: ffmpeg::Rational,
    pub(super) pts_origin_seconds: f64,
    pub(super) live_pts_anchor: Option<Arc<LivePtsAnchor>>,
}

// SAFETY: decoder は生成スレッドから worker スレッドへ一度だけ所有権を移し、
// 以後は worker 単一スレッドだけが FFmpeg コンテキストへアクセスするため Send は安全。
unsafe impl Send for PreparedVideoDecoder {}

/// 映像デコード失敗時の診断テキストを組み立てる。
/// `ytb-core` の `sanitize_line` は `=` 以降を `=***` へ置換するため、メタデータはコロン表記へ統一する。
pub(super) fn format_video_decode_error(
    backend: &str,
    hwdec: HwDecodeMode,
    output_started: bool,
    raw_error: &str,
) -> String {
    let sanitized = redact_manifest_error_text(raw_error);
    format!(
        "[backend: {backend}, hwdec: {}, output_started: {output_started}] {sanitized}",
        hwdec.as_mpv_name()
    )
}

pub(super) fn run_video_decoder(
    mut prepared: PreparedVideoDecoder,
    start_seconds: f64,
    packet_stream: Arc<DemuxPacketStream>,
    shared: Arc<VideoPlaybackShared>,
    cancel: Arc<AtomicBool>,
    initial_generation: u64,
) {
    let mut timeline = VideoDecodeTimeline {
        time_base: prepared.time_base,
        pts_origin_seconds: prepared.pts_origin_seconds,
        start_seconds,
        live_resync: prepared
            .live_pts_anchor
            .take()
            .map(LivePtsResyncTracker::new),
    };
    let mut scaler_state: Option<VideoScalerState> = None;
    let plane_pool = Arc::new(PlaneBufferPool::new());
    let mut decoded_scratch = Video::empty();
    let mut hw_transfer_frame = HwTransferScratch::empty();
    let mut seek_edge = SeekEdgeFrame::default();
    let mut hardware_output_started = false;
    // HW decoder が初期化には成功しても最初の packet で decode 不可を返す環境では、
    // 既読 packet を software decoder へ replay しないと映像先頭の keyframe を失う。
    // 最初の HW 出力が得られるまでの短期間だけ保持し、8 MiB で複製メモリを抑える。
    let mut pending_hardware_packets = VecDeque::new();
    let mut pending_hardware_bytes = 0usize;
    let mut generation = initial_generation;
    let mut decoder_eof = false;
    let mut decode_failed = false;
    let mut awaiting_keyframe = false;
    let mut keyframe_skip_count = 0u32;
    let mut consecutive_invalid_data = 0u32;
    let mut midstream_sw_fallback_used = false;
    let mut cache_leading_frames = false;
    let mut reconnect_discard_before_seconds = None;
    let mut catchup = VideoCatchupController::new();
    let mut applied_skip_nonref = false;
    loop {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let event = if decode_failed {
            packet_stream.pop_control_or_wait(&cancel)
        } else {
            packet_stream.pop()
        };
        let Some(event) = event else {
            return;
        };
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let result = match event {
            DemuxEvent::Packet(packet) => {
                if decoder_eof || decode_failed || shared.decode_generation() != generation {
                    continue;
                }
                #[cfg(windows)]
                if prepared
                    .zero_copy
                    .as_ref()
                    .is_some_and(|zc| zc.is_device_invalidated())
                {
                    match reinitialize_d3d11_zero_copy_or_fallback(
                        &mut prepared,
                        &shared,
                        &cancel,
                        &mut scaler_state,
                        &mut decoded_scratch,
                        &mut hw_transfer_frame,
                        &mut seek_edge,
                        &mut pending_hardware_packets,
                        &mut pending_hardware_bytes,
                    ) {
                        D3d11ReinitOutcome::ReinitializedD3d11 { new_generation } => {
                            tracing::info!(
                                new_generation,
                                "D3D11 デバイスロスト復旧に伴い D3D11VA ゼロコピーデコーダを再初期化しました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                            catchup.reset(std::time::Instant::now(), "d3d11_reinit");
                            applied_skip_nonref = false;
                        }
                        D3d11ReinitOutcome::ReinitializedD3d12 { new_generation } => {
                            tracing::info!(
                                new_generation,
                                "D3D11 デバイスロスト復旧に伴い D3D12VA クロス API ゼロコピーデコーダを再初期化しました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                            catchup.reset(std::time::Instant::now(), "d3d12_reinit");
                            applied_skip_nonref = false;
                        }
                        D3d11ReinitOutcome::SwitchedToCopyFallback => {
                            tracing::warn!(
                                "D3D11 デバイスロスト後に D3D12VA ゼロコピー再初期化できないため d3d12va-copy へフォールバックしました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                            catchup.reset(std::time::Instant::now(), "reinit_copy_fallback");
                            applied_skip_nonref = false;
                        }
                        D3d11ReinitOutcome::SwitchedToSoftware => {
                            let label = if prepared.hwdec_mode.prefers_d3d12_zero_copy() {
                                "D3D12VA"
                            } else {
                                "D3D11VA"
                            };
                            tracing::warn!(
                                backend = label,
                                "D3D11 デバイスロスト後に {label} 再初期化できないためソフトウェアデコーダへフォールバックしました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                            catchup.reset(std::time::Instant::now(), "reinit_sw_fallback");
                            applied_skip_nonref = false;
                        }
                        D3d11ReinitOutcome::Cancelled => return,
                        D3d11ReinitOutcome::Fatal(fallback_error) => {
                            decode_failed = true;
                            let backend = "d3d11-device-lost-fallback-init";
                            let formatted = format_video_decode_error(
                                backend,
                                prepared.hwdec_mode,
                                hardware_output_started,
                                &fallback_error.to_string(),
                            );
                            if shared.set_decode_error_for_generation(formatted.clone(), generation)
                            {
                                tracing::warn!(
                                    stage = "decode",
                                    backend,
                                    hwdec = prepared.hwdec_mode.as_mpv_name(),
                                    output_started = hardware_output_started,
                                    error = %formatted,
                                    "D3D11 デバイスロスト後のソフトウェアフォールバック初期化に失敗"
                                );
                            }
                            continue;
                        }
                    }
                }
                if awaiting_keyframe {
                    if packet.is_key() || keyframe_skip_count >= MAX_KEYFRAME_SKIP_PACKETS {
                        awaiting_keyframe = false;
                        keyframe_skip_count = 0;
                    } else {
                        keyframe_skip_count += 1;
                        continue;
                    }
                }
                if catchup.is_skipping_to_keyframe() {
                    let packet_pts_seconds =
                        packet.pts().or_else(|| packet.dts()).and_then(|raw| {
                            if let Some(tracker) = &timeline.live_resync {
                                tracker
                                    .normalize_readonly(raw as f64 * f64::from(timeline.time_base))
                            } else {
                                Some(drain::normalized_pts_seconds(
                                    raw,
                                    timeline.time_base,
                                    timeline.pts_origin_seconds,
                                ))
                            }
                        });
                    let master_seconds = shared.master_clock_seconds();
                    let guards = CatchupGuard {
                        paused: shared.is_playback_paused(),
                        cache_leading_frames,
                        hardware_output_started,
                        draining_eof: false,
                        step_pending: shared.has_step_frame(),
                    };
                    match catchup.on_packet(
                        std::time::Instant::now(),
                        packet.is_key(),
                        packet_pts_seconds,
                        master_seconds,
                        guards,
                    ) {
                        CatchupPacketDecision::SkipPacket => {
                            shared.increment_dropped_frames(1);
                            continue;
                        }
                        CatchupPacketDecision::DecodeNormal {
                            flush_before_decode,
                            set_discard_nonref,
                            await_keyframe,
                        } => {
                            if flush_before_decode {
                                if let Some(decoder) = prepared.decoder.as_mut() {
                                    decoder.flush();
                                }
                                #[cfg(windows)]
                                if let Some(zero_copy) = prepared.zero_copy.as_mut() {
                                    zero_copy.retire_sources_on_flush();
                                }
                            }
                            if let Some(decoder) = prepared.decoder.as_mut() {
                                set_decoder_skip_nonref(
                                    decoder,
                                    set_discard_nonref,
                                    &mut applied_skip_nonref,
                                );
                            }
                            if await_keyframe {
                                awaiting_keyframe = true;
                                keyframe_skip_count = 0;
                                continue;
                            }
                        }
                    }
                }
                let Some(decoder) = prepared.decoder.as_mut() else {
                    decode_failed = true;
                    continue;
                };
                if prepared.hardware_copy && !hardware_output_started {
                    let packet_bytes = packet.size();
                    pending_hardware_packets.push_back((packet.clone(), packet_bytes));
                    pending_hardware_bytes += packet_bytes;
                    while pending_hardware_bytes > 8 * 1024 * 1024 {
                        if let Some((_, dropped_bytes)) = pending_hardware_packets.pop_front() {
                            pending_hardware_bytes -= dropped_bytes;
                        } else {
                            break;
                        }
                    }
                }
                let decode_result = decoder
                    .send_packet(&packet)
                    .map_err(VideoDecodeError::from_ffmpeg)
                    .and_then(|()| {
                        drain_video_frames(
                            decoder,
                            &mut timeline,
                            &shared,
                            &cancel,
                            &mut scaler_state,
                            &plane_pool,
                            &mut decoded_scratch,
                            &mut hw_transfer_frame,
                            #[cfg(windows)]
                            &mut prepared.zero_copy,
                            &mut seek_edge,
                            cache_leading_frames,
                            generation,
                            reconnect_discard_before_seconds,
                            &mut hardware_output_started,
                            &mut catchup,
                            &mut applied_skip_nonref,
                            false,
                        )
                    });
                if matches!(decode_result, Ok(true)) {
                    consecutive_invalid_data = 0;
                }
                if hardware_output_started {
                    pending_hardware_packets.clear();
                    pending_hardware_bytes = 0;
                }
                decode_result.map(|_| ())
            }
            DemuxEvent::Seek {
                target_seconds,
                generation: next_generation,
                cache_leading_frames: next_cache_leading_frames,
            } => {
                if let Some(decoder) = prepared.decoder.as_mut() {
                    set_decoder_skip_nonref(decoder, false, &mut applied_skip_nonref);
                    decoder.flush();
                }
                catchup.reset(std::time::Instant::now(), "seek");
                #[cfg(windows)]
                if let Some(zero_copy) = prepared.zero_copy.as_mut() {
                    zero_copy.retire_sources_on_flush();
                }
                timeline.start_seconds = target_seconds;
                seek_edge = SeekEdgeFrame::default();
                generation = next_generation;
                if !cancel.load(Ordering::Acquire) {
                    shared.advance_decode_generation_from_worker(next_generation);
                }
                decoder_eof = false;
                decode_failed = prepared.decoder.is_none();
                awaiting_keyframe = false;
                keyframe_skip_count = 0;
                consecutive_invalid_data = 0;
                cache_leading_frames = next_cache_leading_frames;
                reconnect_discard_before_seconds = None;
                pending_hardware_packets.clear();
                pending_hardware_bytes = 0;
                Ok(())
            }
            DemuxEvent::Reconnect {
                discard_before_seconds,
            } => {
                if decode_failed {
                    Ok(())
                } else {
                    if let Some(decoder) = prepared.decoder.as_mut() {
                        set_decoder_skip_nonref(decoder, false, &mut applied_skip_nonref);
                        decoder.flush();
                    }
                    catchup.reset(std::time::Instant::now(), "reconnect");
                    #[cfg(windows)]
                    if let Some(zero_copy) = prepared.zero_copy.as_mut() {
                        zero_copy.retire_sources_on_flush();
                    }
                    decoder_eof = false;
                    awaiting_keyframe = true;
                    keyframe_skip_count = 0;
                    reconnect_discard_before_seconds = discard_before_seconds;
                    if discard_before_seconds.is_none() {
                        timeline.start_seconds = 0.0;
                        if let Some(tracker) = &mut timeline.live_resync {
                            tracker.begin_resync();
                        }
                    }
                    pending_hardware_packets.clear();
                    pending_hardware_bytes = 0;
                    Ok(())
                }
            }
            DemuxEvent::LiveJump {
                generation: next_generation,
                jump_id,
                target_master_seconds,
            } => {
                if let Some(decoder) = prepared.decoder.as_mut() {
                    set_decoder_skip_nonref(decoder, false, &mut applied_skip_nonref);
                    decoder.flush();
                }
                catchup.reset(std::time::Instant::now(), "live_jump");
                #[cfg(windows)]
                if let Some(zero_copy) = prepared.zero_copy.as_mut() {
                    zero_copy.retire_sources_on_flush();
                }
                timeline.start_seconds = 0.0;
                seek_edge = SeekEdgeFrame::default();
                generation = next_generation;
                if !cancel.load(Ordering::Acquire) {
                    shared.advance_decode_generation_from_worker(next_generation);
                }
                if let Some(tracker) = &mut timeline.live_resync {
                    tracker.begin_resync_for_jump(jump_id, target_master_seconds);
                }
                decoder_eof = false;
                decode_failed = prepared.decoder.is_none();
                awaiting_keyframe = false;
                keyframe_skip_count = 0;
                consecutive_invalid_data = 0;
                cache_leading_frames = false;
                reconnect_discard_before_seconds = None;
                pending_hardware_packets.clear();
                pending_hardware_bytes = 0;
                Ok(())
            }
            DemuxEvent::Eof => {
                if decoder_eof || decode_failed {
                    Ok(())
                } else {
                    decoder_eof = true;
                    catchup.reset(std::time::Instant::now(), "eof");
                    let Some(decoder) = prepared.decoder.as_mut() else {
                        decode_failed = true;
                        continue;
                    };
                    set_decoder_skip_nonref(decoder, false, &mut applied_skip_nonref);
                    decoder
                        .send_eof()
                        .map_err(VideoDecodeError::from_ffmpeg)
                        .and_then(|()| {
                            drain_video_frames(
                                decoder,
                                &mut timeline,
                                &shared,
                                &cancel,
                                &mut scaler_state,
                                &plane_pool,
                                &mut decoded_scratch,
                                &mut hw_transfer_frame,
                                #[cfg(windows)]
                                &mut prepared.zero_copy,
                                &mut seek_edge,
                                cache_leading_frames,
                                generation,
                                reconnect_discard_before_seconds,
                                &mut hardware_output_started,
                                &mut catchup,
                                &mut applied_skip_nonref,
                                true,
                            )
                        })
                        .and_then(|_| {
                            if !cancel.load(Ordering::Acquire) {
                                if !seek_edge.pushed_any {
                                    if let Some(mut raw) = seek_edge.latest_skipped_raw.take() {
                                        if wait_for_queue_space(&shared, &cancel) {
                                            let decoder_sar =
                                                (shared.params().sar_num, shared.params().sar_den);
                                            if let Some(yuv) = convert_decoded_video_frame(
                                                &mut raw.decoded,
                                                decoder_sar,
                                                &shared,
                                                &cancel,
                                                &mut scaler_state,
                                                &plane_pool,
                                                &mut hw_transfer_frame,
                                                #[cfg(windows)]
                                                &mut prepared.zero_copy,
                                                false,
                                            )
                                            .map_err(VideoDecodeError::from_ytb)?
                                            {
                                                hardware_output_started = true;
                                                if let Some(frame_epoch) = shared
                                                    .assign_decode_frame_metadata_for_generation(
                                                        raw.metadata,
                                                        generation,
                                                    )
                                                {
                                                    shared.push_frame_with_metadata_for_generation(
                                                        TimedYuv420Frame::new(raw.pts_seconds, yuv)
                                                            .with_transfer_epoch(frame_epoch),
                                                        raw.metadata,
                                                        generation,
                                                    );
                                                }
                                            }
                                        }
                                    } else if seek_edge.latest_skipped.is_some()
                                        && wait_for_queue_space(&shared, &cancel)
                                    {
                                        if let Some(frame) = seek_edge.latest_skipped.take() {
                                            shared.push_frame_for_generation(frame, generation);
                                        }
                                    }
                                }
                                shared.set_eof_for_generation(generation);
                            }
                            Ok(())
                        })
                }
            }
            DemuxEvent::Error(error) => {
                shared.set_error_for_generation(error, generation);
                Ok(())
            }
        };
        if let Err(mut decode_error) = result {
            while !cancel.load(Ordering::Acquire) {
                #[cfg(windows)]
                if !decoder_eof
                    && prepared.zero_copy.as_ref().is_some_and(|zc| {
                        if zc.is_device_invalidated() {
                            true
                        } else if zc.shared().device_removed_reason().is_err() {
                            zc.shared().mark_invalidated();
                            true
                        } else {
                            false
                        }
                    })
                {
                    match reinitialize_d3d11_zero_copy_or_fallback(
                        &mut prepared,
                        &shared,
                        &cancel,
                        &mut scaler_state,
                        &mut decoded_scratch,
                        &mut hw_transfer_frame,
                        &mut seek_edge,
                        &mut pending_hardware_packets,
                        &mut pending_hardware_bytes,
                    ) {
                        D3d11ReinitOutcome::ReinitializedD3d11 { new_generation } => {
                            tracing::info!(
                                new_generation,
                                "デコードエラー時の D3D11 デバイスロスト検知により D3D11VA デコーダを再初期化しました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                            catchup.reset(std::time::Instant::now(), "err_d3d11_reinit");
                            applied_skip_nonref = false;
                            break;
                        }
                        D3d11ReinitOutcome::ReinitializedD3d12 { new_generation } => {
                            tracing::info!(
                                new_generation,
                                "デコードエラー時の D3D11 デバイスロスト検知により D3D12VA ゼロコピーデコーダを再初期化しました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                            catchup.reset(std::time::Instant::now(), "err_d3d12_reinit");
                            applied_skip_nonref = false;
                            break;
                        }
                        D3d11ReinitOutcome::SwitchedToCopyFallback => {
                            tracing::warn!(
                                "デコードエラー時の D3D11 デバイスロスト検知後に d3d12va-copy へフォールバックしました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                            catchup.reset(std::time::Instant::now(), "err_reinit_copy_fallback");
                            applied_skip_nonref = false;
                            break;
                        }
                        D3d11ReinitOutcome::SwitchedToSoftware => {
                            tracing::warn!(
                                "デコードエラー時の D3D11 デバイスロスト検知後にソフトウェアデコーダへフォールバックしました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                            catchup.reset(std::time::Instant::now(), "err_reinit_sw_fallback");
                            applied_skip_nonref = false;
                            break;
                        }
                        D3d11ReinitOutcome::Cancelled => return,
                        D3d11ReinitOutcome::Fatal(fallback_error) => {
                            decode_failed = true;
                            let backend = "d3d11-device-lost-fallback-init";
                            let formatted = format_video_decode_error(
                                backend,
                                prepared.hwdec_mode,
                                hardware_output_started,
                                &fallback_error.to_string(),
                            );
                            if shared.set_decode_error_for_generation(formatted.clone(), generation)
                            {
                                tracing::warn!(
                                    stage = "decode",
                                    backend,
                                    hwdec = prepared.hwdec_mode.as_mpv_name(),
                                    output_started = hardware_output_started,
                                    error = %formatted,
                                    "D3D11 デバイスロスト後のソフトウェアフォールバック初期化に失敗"
                                );
                            }
                            break;
                        }
                    }
                }
                if !decoder_eof
                    && decode_error.is_invalid_data
                    && (hardware_output_started || !prepared.hardware_copy)
                    && consecutive_invalid_data < MAX_CONSECUTIVE_INVALID_DATA
                {
                    consecutive_invalid_data += 1;
                    if let Some(decoder) = prepared.decoder.as_mut() {
                        set_decoder_skip_nonref(decoder, false, &mut applied_skip_nonref);
                        decoder.flush();
                    }
                    catchup.reset(std::time::Instant::now(), "invalid_data_flush");
                    #[cfg(windows)]
                    if let Some(zero_copy) = prepared.zero_copy.as_mut() {
                        zero_copy.retire_sources_on_flush();
                    }
                    awaiting_keyframe = true;
                    keyframe_skip_count = 0;
                    if consecutive_invalid_data == 1 {
                        let backend = active_video_decoder_backend(&prepared);
                        let sanitized_error =
                            redact_manifest_error_text(&decode_error.error.to_string());
                        tracing::warn!(
                            stage = "decode",
                            backend,
                            hwdec = prepared.hwdec_mode.as_mpv_name(),
                            output_started = hardware_output_started,
                            consecutive_invalid_data,
                            error = %sanitized_error,
                            "video decoder skipped transient invalid packet and awaits next keyframe"
                        );
                    }
                    break;
                }
                if prepared.hardware_copy
                    && hardware_output_started
                    && !midstream_sw_fallback_used
                    && !decoder_eof
                {
                    #[cfg(windows)]
                    let (was_zero_copy, was_d3d12_zero_copy) = {
                        let taken = prepared.zero_copy.take();
                        let had = taken.is_some();
                        let is_d3d12 = taken.as_ref().is_some_and(ZeroCopyState::is_d3d12);
                        if had {
                            *crate::sync::lock_or_recover(&prepared.zero_copy_device_lock) = None;
                        }
                        (had, is_d3d12)
                    };
                    #[cfg(not(windows))]
                    let (was_zero_copy, was_d3d12_zero_copy) = (false, false);
                    let next_mode = if was_d3d12_zero_copy {
                        // D3D12VA クロス API 共有・同期の途中失敗はまず d3d12va-copy へ退避し、
                        // さらに失敗した場合に次ループで SW デコードへ退避できるようフラグを残す。
                        prepared.hwdec_mode
                    } else {
                        midstream_sw_fallback_used = true;
                        HwDecodeMode::No
                    };
                    if was_zero_copy {
                        shared.evict_gpu_frames_on_device_lost();
                        shared
                            .queue_capacity_frames
                            .store(cpu_video_queue_capacity(shared.params()), Ordering::Release);
                        {
                            let _queue_barrier = crate::sync::lock_or_recover(&shared.queue);
                        }
                        shared.wake_queue_waiters();
                    }
                    let sanitized_error =
                        redact_manifest_error_text(&decode_error.error.to_string());
                    let fallback_open = match open_video_decoder(
                        prepared.parameters.clone(),
                        next_mode,
                    ) {
                        Err(copy_init_error) if next_mode != HwDecodeMode::No => {
                            tracing::warn!(
                                stage = "decode",
                                was_zero_copy,
                                was_d3d12_zero_copy,
                                hwdec = prepared.hwdec_mode.as_mpv_name(),
                                error = %redact_manifest_error_text(&copy_init_error.to_string()),
                                "video hardware copy fallback failed midstream; retrying software decoder"
                            );
                            midstream_sw_fallback_used = true;
                            open_video_decoder(prepared.parameters.clone(), HwDecodeMode::No)
                        }
                        other => other,
                    };
                    match fallback_open {
                        Ok((fallback_decoder, hardware_copy)) => {
                            prepared.decoder = Some(fallback_decoder);
                            prepared.hardware_copy = hardware_copy;
                            if !hardware_copy {
                                midstream_sw_fallback_used = true;
                            }
                            scaler_state = None;
                            decoded_scratch = Video::empty();
                            hw_transfer_frame.reset();
                            seek_edge.latest_skipped_raw = None;
                            pending_hardware_packets.clear();
                            pending_hardware_bytes = 0;
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                            catchup.reset(std::time::Instant::now(), "midstream_fallback");
                            applied_skip_nonref = false;
                            tracing::warn!(
                                stage = "decode",
                                was_zero_copy,
                                was_d3d12_zero_copy,
                                fallback_hardware_copy = hardware_copy,
                                hwdec = prepared.hwdec_mode.as_mpv_name(),
                                error = %sanitized_error,
                                "video hardware decoder failed midstream; switched fallback decoder and awaiting next keyframe"
                            );
                            break;
                        }
                        Err(fallback_error) => {
                            decode_failed = true;
                            let backend = "software-fallback-init";
                            let formatted = format_video_decode_error(
                                backend,
                                prepared.hwdec_mode,
                                hardware_output_started,
                                &fallback_error.to_string(),
                            );
                            if shared.set_decode_error_for_generation(formatted.clone(), generation)
                            {
                                tracing::warn!(
                                    stage = "decode",
                                    backend,
                                    hwdec = prepared.hwdec_mode.as_mpv_name(),
                                    output_started = hardware_output_started,
                                    error = %formatted,
                                    "video decoder midstream software fallback initialization failed"
                                );
                            }
                            break;
                        }
                    }
                }
                if !prepared.hardware_copy || hardware_output_started {
                    decode_failed = true;
                    let backend = active_video_decoder_backend(&prepared);
                    let formatted = format_video_decode_error(
                        backend,
                        prepared.hwdec_mode,
                        hardware_output_started,
                        &decode_error.error.to_string(),
                    );
                    if shared.set_decode_error_for_generation(formatted.clone(), generation) {
                        tracing::warn!(
                            stage = "decode",
                            backend,
                            hwdec = prepared.hwdec_mode.as_mpv_name(),
                            output_started = hardware_output_started,
                            error = %formatted,
                            "video decoder failed"
                        );
                    }
                    break;
                }
                #[cfg(windows)]
                let was_zero_copy = {
                    let had = prepared.zero_copy.take().is_some();
                    if had {
                        *crate::sync::lock_or_recover(&prepared.zero_copy_device_lock) = None;
                    }
                    had
                };
                #[cfg(not(windows))]
                let was_zero_copy = false;
                let sanitized_error = redact_manifest_error_text(&decode_error.error.to_string());
                let next_mode = if was_zero_copy {
                    shared
                        .queue_capacity_frames
                        .store(cpu_video_queue_capacity(shared.params()), Ordering::Release);
                    {
                        let _queue_barrier = crate::sync::lock_or_recover(&shared.queue);
                    }
                    shared.wake_queue_waiters();
                    let label = if prepared.hwdec_mode.prefers_d3d12_zero_copy() {
                        "d3d12va"
                    } else {
                        "d3d11va"
                    };
                    tracing::warn!(
                        backend = label,
                        error = %sanitized_error,
                        "{label} zero-copy failed before first output; retrying with hwdec-copy/software"
                    );
                    prepared.hwdec_mode
                } else {
                    tracing::warn!(
                        error = %sanitized_error,
                        "hwdec-copy decode failed before first output; retrying with software decoder"
                    );
                    HwDecodeMode::No
                };
                match open_video_decoder(prepared.parameters.clone(), next_mode) {
                    Ok((decoder, hardware_copy)) => {
                        prepared.decoder = Some(decoder);
                        prepared.hardware_copy = hardware_copy;
                        scaler_state = None;
                        decoded_scratch = Video::empty();
                        hw_transfer_frame.reset();
                        hardware_output_started = false;
                        catchup.reset(std::time::Instant::now(), "startup_fallback");
                        applied_skip_nonref = false;
                        // hwdec-copy がさらに失敗した場合に software へ再リプレイできるよう、
                        // hardware_copy=true の間は pending_hardware_packets を保持して参照再生する。
                        let mut replay_failed: Option<VideoDecodeError> = None;
                        for (packet, _) in &pending_hardware_packets {
                            if cancel.load(Ordering::Acquire) {
                                break;
                            }
                            let Some(active_decoder) = prepared.decoder.as_mut() else {
                                break;
                            };
                            let replay_result = active_decoder
                                .send_packet(packet)
                                .map_err(VideoDecodeError::from_ffmpeg)
                                .and_then(|()| {
                                    drain_video_frames(
                                        active_decoder,
                                        &mut timeline,
                                        &shared,
                                        &cancel,
                                        &mut scaler_state,
                                        &plane_pool,
                                        &mut decoded_scratch,
                                        &mut hw_transfer_frame,
                                        #[cfg(windows)]
                                        &mut prepared.zero_copy,
                                        &mut seek_edge,
                                        cache_leading_frames,
                                        generation,
                                        reconnect_discard_before_seconds,
                                        &mut hardware_output_started,
                                        &mut catchup,
                                        &mut applied_skip_nonref,
                                        false,
                                    )
                                });
                            if matches!(replay_result, Ok(true)) {
                                consecutive_invalid_data = 0;
                            }
                            if let Err(replay_error) = replay_result {
                                replay_failed = Some(replay_error);
                                break;
                            }
                        }
                        if !prepared.hardware_copy || hardware_output_started {
                            pending_hardware_packets.clear();
                            pending_hardware_bytes = 0;
                        }
                        if let Some(replay_error) = replay_failed {
                            decode_error = replay_error;
                            continue;
                        }
                        if decoder_eof {
                            let Some(active_decoder) = prepared.decoder.as_mut() else {
                                break;
                            };
                            set_decoder_skip_nonref(
                                active_decoder,
                                false,
                                &mut applied_skip_nonref,
                            );
                            let eof_result = active_decoder
                                .send_eof()
                                .map_err(VideoDecodeError::from_ffmpeg)
                                .and_then(|()| {
                                    drain_video_frames(
                                        active_decoder,
                                        &mut timeline,
                                        &shared,
                                        &cancel,
                                        &mut scaler_state,
                                        &plane_pool,
                                        &mut decoded_scratch,
                                        &mut hw_transfer_frame,
                                        #[cfg(windows)]
                                        &mut prepared.zero_copy,
                                        &mut seek_edge,
                                        cache_leading_frames,
                                        generation,
                                        reconnect_discard_before_seconds,
                                        &mut hardware_output_started,
                                        &mut catchup,
                                        &mut applied_skip_nonref,
                                        true,
                                    )
                                });
                            match eof_result {
                                Ok(_) => {
                                    shared.set_eof_for_generation(generation);
                                    break;
                                }
                                Err(eof_error) => {
                                    decode_error = eof_error;
                                    continue;
                                }
                            }
                        }
                        break;
                    }
                    Err(fallback_error) => {
                        if next_mode != HwDecodeMode::No {
                            prepared.hardware_copy = true;
                            decode_error = VideoDecodeError::from_ytb(fallback_error);
                            continue;
                        }
                        decode_failed = true;
                        let backend = "software-fallback-init";
                        let formatted = format_video_decode_error(
                            backend,
                            prepared.hwdec_mode,
                            hardware_output_started,
                            &fallback_error.to_string(),
                        );
                        if shared.set_decode_error_for_generation(formatted.clone(), generation) {
                            tracing::warn!(
                                stage = "decode",
                                backend,
                                hwdec = prepared.hwdec_mode.as_mpv_name(),
                                output_started = hardware_output_started,
                                error = %formatted,
                                "video decoder software fallback initialization failed"
                            );
                        }
                        break;
                    }
                }
            }
        }
    }
}
