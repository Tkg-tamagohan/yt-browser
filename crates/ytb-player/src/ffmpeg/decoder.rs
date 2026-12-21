use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::Mutex;
use std::sync::{Arc, OnceLock};

use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::demux::{DemuxEvent, DemuxPacketStream, LivePtsAnchor};
use crate::error::{redact_manifest_error_text, YtbError};
use crate::hdr::VideoColorMetadata;
use crate::model::{HwDecodeMode, PlaneBufferPool, TimedYuv420Frame, Yuv420Frame};

use super::cpu_video_queue_capacity;
use super::frame_cache::VideoPlaybackShared;
use super::hdr::{
    color_metadata_from_frame, convert_frame_to_yuv420, frame_hdr_side_data, VideoScalerState,
};
use super::hwdec::open_video_decoder;
#[cfg(windows)]
use super::hwdec::{
    open_d3d11_zero_copy_decoder, open_d3d12_zero_copy_decoder, D3d11ZeroCopyState, ZeroCopyState,
};
#[cfg(windows)]
use crate::render::{D3d11DeviceProvider, ReentrantDeviceLock};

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

#[cfg(windows)]
enum D3d11ReinitOutcome {
    ReinitializedD3d11 { new_generation: u64 },
    ReinitializedD3d12 { new_generation: u64 },
    SwitchedToCopyFallback,
    SwitchedToSoftware,
    Cancelled,
    Fatal(YtbError),
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn reinitialize_d3d11_zero_copy_or_fallback(
    prepared: &mut PreparedVideoDecoder,
    shared: &VideoPlaybackShared,
    cancel: &AtomicBool,
    scaler_state: &mut Option<VideoScalerState>,
    decoded_scratch: &mut Video,
    hw_transfer_frame: &mut HwTransferScratch,
    seek_edge: &mut SeekEdgeFrame,
    pending_hardware_packets: &mut VecDeque<(ffmpeg::Packet, usize)>,
    pending_hardware_bytes: &mut usize,
) -> D3d11ReinitOutcome {
    let old_generation = prepared
        .zero_copy
        .as_ref()
        .map(|zc| zc.device_generation())
        .unwrap_or(0);

    // 新デバイス待機前に旧デコーダ・旧ゼロコピー状態・作業フレーム・キュー内旧 GPU フレームを
    // すべて先行 Drop し、旧 ID3D11Device の COM 参照を確実に解放する。
    *crate::sync::lock_or_recover(&prepared.zero_copy_device_lock) = None;
    prepared.zero_copy = None;
    prepared.decoder = None;
    *scaler_state = None;
    *decoded_scratch = Video::empty();
    hw_transfer_frame.reset();
    seek_edge.latest_skipped_raw = None;
    pending_hardware_packets.clear();
    *pending_hardware_bytes = 0;
    shared.evict_gpu_frames_on_device_lost();

    if cancel.load(Ordering::Acquire) {
        return D3d11ReinitOutcome::Cancelled;
    }

    let next_ctx = prepared
        .device_provider
        .as_ref()
        .and_then(|provider| provider(old_generation, cancel));
    if cancel.load(Ordering::Acquire) {
        return D3d11ReinitOutcome::Cancelled;
    }

    if let Some(new_ctx) = next_ctx.filter(|ctx| ctx.supports_zero_copy()) {
        if prepared.hwdec_mode.prefers_d3d12_zero_copy() {
            match open_d3d12_zero_copy_decoder(prepared.parameters.clone(), &new_ctx) {
                Ok((new_decoder, d3d12_state)) => {
                    let new_generation = new_ctx.device_generation();
                    *crate::sync::lock_or_recover(&prepared.zero_copy_device_lock) =
                        Some(Arc::clone(new_ctx.device_lock()));
                    prepared.decoder = Some(new_decoder);
                    prepared.zero_copy = Some(ZeroCopyState::D3d12(d3d12_state));
                    prepared.hardware_copy = true;
                    return D3d11ReinitOutcome::ReinitializedD3d12 { new_generation };
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "D3D12VA クロス API ゼロコピー再初期化に失敗したため d3d12va-copy/SW へフォールバックします"
                    );
                }
            }
        } else {
            match open_d3d11_zero_copy_decoder(prepared.parameters.clone(), &new_ctx) {
                Ok(new_decoder) => {
                    let new_generation = new_ctx.device_generation();
                    *crate::sync::lock_or_recover(&prepared.zero_copy_device_lock) =
                        Some(Arc::clone(new_ctx.device_lock()));
                    prepared.decoder = Some(new_decoder);
                    prepared.zero_copy =
                        Some(ZeroCopyState::D3d11(D3d11ZeroCopyState::new(new_ctx)));
                    prepared.hardware_copy = true;
                    return D3d11ReinitOutcome::ReinitializedD3d11 { new_generation };
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "D3D11VA 再初期化に失敗したためソフトウェアデコーダへフォールバックします"
                    );
                }
            }
        }
    }

    shared
        .queue_capacity_frames
        .store(cpu_video_queue_capacity(shared.params()), Ordering::Release);
    {
        let _queue_barrier = crate::sync::lock_or_recover(&shared.queue);
    }
    shared.wake_queue_waiters();

    let fallback_mode = if prepared.hwdec_mode.prefers_d3d12_zero_copy() {
        prepared.hwdec_mode
    } else {
        HwDecodeMode::No
    };
    match open_video_decoder(prepared.parameters.clone(), fallback_mode) {
        Ok((fallback_decoder, hardware_copy)) => {
            prepared.decoder = Some(fallback_decoder);
            prepared.hardware_copy = hardware_copy;
            if hardware_copy {
                D3d11ReinitOutcome::SwitchedToCopyFallback
            } else {
                D3d11ReinitOutcome::SwitchedToSoftware
            }
        }
        Err(fallback_error) => D3d11ReinitOutcome::Fatal(fallback_error),
    }
}

// SAFETY: decoder は生成スレッドから worker スレッドへ一度だけ所有権を移し、
// 以後は worker 単一スレッドだけが FFmpeg コンテキストへアクセスするため Send は安全。
unsafe impl Send for PreparedVideoDecoder {}

fn active_video_decoder_backend(prepared: &PreparedVideoDecoder) -> &'static str {
    #[cfg(windows)]
    if let Some(zc) = prepared.zero_copy.as_ref() {
        return zc.backend_name();
    }
    if prepared.hardware_copy {
        "hwdec-copy"
    } else {
        "software"
    }
}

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
                        }
                        D3d11ReinitOutcome::ReinitializedD3d12 { new_generation } => {
                            tracing::info!(
                                new_generation,
                                "D3D11 デバイスロスト復旧に伴い D3D12VA クロス API ゼロコピーデコーダを再初期化しました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                        }
                        D3d11ReinitOutcome::SwitchedToCopyFallback => {
                            tracing::warn!(
                                "D3D11 デバイスロスト後に D3D12VA ゼロコピー再初期化できないため d3d12va-copy へフォールバックしました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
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
                    decoder.flush();
                }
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
                        decoder.flush();
                    }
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
                    decoder.flush();
                }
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
                    let Some(decoder) = prepared.decoder.as_mut() else {
                        decode_failed = true;
                        continue;
                    };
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
                            break;
                        }
                        D3d11ReinitOutcome::SwitchedToCopyFallback => {
                            tracing::warn!(
                                "デコードエラー時の D3D11 デバイスロスト検知後に d3d12va-copy へフォールバックしました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
                            break;
                        }
                        D3d11ReinitOutcome::SwitchedToSoftware => {
                            tracing::warn!(
                                "デコードエラー時の D3D11 デバイスロスト検知後にソフトウェアデコーダへフォールバックしました"
                            );
                            awaiting_keyframe = true;
                            keyframe_skip_count = 0;
                            consecutive_invalid_data = 0;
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
                        decoder.flush();
                    }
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

pub(super) struct SkippedRawFrame {
    pts_seconds: f64,
    metadata: VideoColorMetadata,
    decoded: Video,
}

#[derive(Default)]
pub(super) struct SeekEdgeFrame {
    latest_skipped: Option<TimedYuv420Frame>,
    latest_skipped_raw: Option<SkippedRawFrame>,
    pushed_any: bool,
}

#[allow(clippy::too_many_arguments)]
fn convert_decoded_video_frame(
    decoded: &mut Video,
    decoder_sar: (u32, u32),
    shared: &VideoPlaybackShared,
    cancel: &AtomicBool,
    scaler_state: &mut Option<VideoScalerState>,
    plane_pool: &Arc<PlaneBufferPool>,
    hw_transfer_frame: &mut HwTransferScratch,
    #[cfg(windows)] zero_copy: &mut Option<ZeroCopyState>,
    force_cpu: bool,
) -> Result<Option<Yuv420Frame>, YtbError> {
    let convert_started = crate::model::perf_stages::start();
    #[cfg(windows)]
    if !force_cpu && !shared.frame_cache_enabled.load(Ordering::Acquire) {
        if let Some(zc) = zero_copy.as_mut() {
            if zc.matches_frame(decoded) {
                // ゼロコピーは AVFrame 所有権を DirectArraySlice 等または D3D12 コピー待機キューへ引き渡すため、
                // 再利用スクラッチから std::mem::replace で安全に切り出す。
                let owned_decoded = std::mem::replace(decoded, Video::empty());
                let res = zc.build_gpu_frame(owned_decoded, decoder_sar, cancel);
                if matches!(res, Ok(Some(_))) {
                    crate::model::perf_stages::record_decode_convert(convert_started, true);
                }
                return res;
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (shared, force_cpu);
    }
    {
        let decoded_ref: &Video = if is_hardware_video_frame(decoded) {
            transfer_hardware_frame_reused(decoded, hw_transfer_frame)?;
            hw_transfer_frame.frame()
        } else {
            &*decoded
        };
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        let res = convert_frame_to_yuv420(decoded_ref, scaler_state, decoder_sar, Some(plane_pool))
            .map(Some);
        if matches!(res, Ok(Some(_))) {
            crate::model::perf_stages::record_decode_convert(convert_started, false);
        }
        res
    }
}

pub(super) const LIVE_PTS_DISCONTINUITY_THRESHOLD_SECONDS: f64 = 5.0;
pub(super) const LIVE_PTS_DISCONTINUITY_STREAK_LIMIT: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum LivePtsDecision {
    Accept { pts_seconds: f64, flush_queue: bool },
    DropOutlier,
}

pub(super) struct LivePtsResyncTracker {
    anchor: Arc<LivePtsAnchor>,
    last_epoch: u64,
    discontinuity_streak: usize,
}

impl LivePtsResyncTracker {
    pub(super) fn new(anchor: Arc<LivePtsAnchor>) -> Self {
        let last_epoch = anchor.epoch();
        Self {
            anchor,
            last_epoch,
            discontinuity_streak: 0,
        }
    }

    /// インバンドのライブ `DemuxEvent::Reconnect` を受信した時点で共有アンカーのエポックを進め、
    /// 次フレームの raw PTS を現在の `master_seconds` へ再紐付けする。
    pub(super) fn begin_resync(&mut self) {
        self.last_epoch = self.anchor.begin_resync(None);
        self.discontinuity_streak = 0;
    }

    /// 明示的なライブ最新位置復帰（`DemuxEvent::LiveJump`）を受信した時点で、
    /// 同一 `jump_id` につき 1 回だけ共有アンカーを `target_master_seconds` 基準へ再同期する。
    pub(super) fn begin_resync_for_jump(&mut self, jump_id: u64, target_master_seconds: f64) {
        let (epoch, _) = self
            .anchor
            .begin_resync_for_jump(jump_id, Some(target_master_seconds));
        self.last_epoch = epoch;
        self.discontinuity_streak = 0;
    }

    /// ライブフレームの raw PTS（秒）を正規化し、採用・破棄・再同期フラッシュを判定する。
    /// - 非有限値は `DropOutlier` として破棄し、アンカーを汚染しない。
    /// - 正規化後 PTS と現在の `master_seconds` の乖離が許容閾値（5.0 秒）を超えた
    ///   1〜2 フレーム目の未確定スパイクは FIFO キュー先頭を塞がないよう `DropOutlier` で破棄する。
    /// - 連続 3 フレーム乖離が持続した場合は共有アンカーのエポックを進めて現在の `master_seconds`
    ///   基準へ再アンカーし、`Accept { pts_seconds, flush_queue: true }` を返す。
    pub(super) fn normalize_and_check_resync(&mut self, raw_pts_seconds: f64) -> LivePtsDecision {
        let Some((epoch, normalized)) = self.anchor.normalize(raw_pts_seconds) else {
            return LivePtsDecision::DropOutlier;
        };
        if epoch != self.last_epoch {
            self.last_epoch = epoch;
            self.discontinuity_streak = 0;
        }
        let master = self.anchor.master_seconds();
        if (normalized - master).abs() > LIVE_PTS_DISCONTINUITY_THRESHOLD_SECONDS {
            self.discontinuity_streak += 1;
            if self.discontinuity_streak >= LIVE_PTS_DISCONTINUITY_STREAK_LIMIT {
                let Some((next_epoch, resynced_pts, resynced)) =
                    self.anchor.resync_if_epoch(epoch, raw_pts_seconds)
                else {
                    return LivePtsDecision::DropOutlier;
                };
                self.last_epoch = next_epoch;
                self.discontinuity_streak = 0;
                return LivePtsDecision::Accept {
                    pts_seconds: resynced_pts,
                    flush_queue: resynced,
                };
            }
            return LivePtsDecision::DropOutlier;
        }
        self.discontinuity_streak = 0;
        LivePtsDecision::Accept {
            pts_seconds: normalized,
            flush_queue: false,
        }
    }
}

struct VideoDecodeTimeline {
    time_base: ffmpeg::Rational,
    pts_origin_seconds: f64,
    start_seconds: f64,
    live_resync: Option<LivePtsResyncTracker>,
}

/// `ffmpeg-next::format::Pixel` に未ラップの HW フォーマット（`AV_PIX_FMT_D3D12` 等）も
/// 取りこぼさないよう、生 `AVPixelFormat` 値と `AV_PIX_FMT_FLAG_HWACCEL` で判定する。
fn is_hardware_raw_pixel_format(raw_format: i32) -> bool {
    if raw_format < 0 {
        return false;
    }
    if raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11 as i32
        || raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D12 as i32
        || raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_CUDA as i32
        || raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VULKAN as i32
        || raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11VA_VLD as i32
        || raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as i32
    {
        return true;
    }
    static HWACCEL_FORMATS: OnceLock<Vec<i32>> = OnceLock::new();
    let hwaccel_formats = HWACCEL_FORMATS.get_or_init(|| {
        let mut ids = Vec::new();
        // SAFETY: `av_pix_fmt_desc_next` は NULL 開始で FFmpeg の静的ピクセルフォーマット記述子表を
        // 終端 NULL まで走査し、`av_pix_fmt_desc_get_id` は非 null の静的記述子から列挙値を返す。
        unsafe {
            let mut desc = std::ptr::null();
            loop {
                desc = ffmpeg::ffi::av_pix_fmt_desc_next(desc);
                if desc.is_null() {
                    break;
                }
                if ((*desc).flags & ffmpeg::ffi::AV_PIX_FMT_FLAG_HWACCEL as u64) != 0 {
                    ids.push(ffmpeg::ffi::av_pix_fmt_desc_get_id(desc) as i32);
                }
            }
        }
        ids
    });
    hwaccel_formats.contains(&raw_format)
}

pub(super) fn is_hardware_video_frame(frame: &Video) -> bool {
    // SAFETY: `frame.as_ptr()` は借用中の有効な `AVFrame*` を返し、`format` はスカラーフィールド。
    let raw_format = unsafe { (*frame.as_ptr()).format };
    is_hardware_raw_pixel_format(raw_format)
}

/// HW フレームの CPU 転送先バッファと確保時点の `AVHWFramesContext` 形状。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HwFrameShape {
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) sw_format: i32,
}

/// 再利用 HW 転送診断ログの重複抑制キー（初回および形式・寸法・ストライド変化時のみ出力する）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HwTransferLogKey {
    src_format: i32,
    sw_format: Option<i32>,
    dst_format: i32,
    width: i32,
    height: i32,
    dst_linesize: [i32; 3],
}

/// 再利用する HW 転送先 `Video` バッファと、その確保に用いた `AVHWFramesContext` 形状を束ねる。
pub(super) struct HwTransferScratch {
    frame: Video,
    allocated_hw_shape: Option<HwFrameShape>,
    last_logged_key: Option<HwTransferLogKey>,
}

impl HwTransferScratch {
    pub(super) fn empty() -> Self {
        Self {
            frame: Video::empty(),
            allocated_hw_shape: None,
            last_logged_key: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.frame = Video::empty();
        self.allocated_hw_shape = None;
        self.last_logged_key = None;
    }

    pub(super) fn frame(&self) -> &Video {
        &self.frame
    }

    #[cfg(test)]
    pub(super) fn frame_mut(&mut self) -> &mut Video {
        &mut self.frame
    }

    #[cfg(test)]
    pub(super) fn allocated_hw_shape(&self) -> Option<HwFrameShape> {
        self.allocated_hw_shape
    }

    #[cfg(test)]
    pub(super) fn set_allocated_hw_shape_for_test(&mut self, shape: Option<HwFrameShape>) {
        self.allocated_hw_shape = shape;
    }
}

/// 転送元 `AVFrame::hw_frames_ctx` から `AVHWFramesContext` の符号化寸法・`sw_format` を読む。
///
/// # Safety
///
/// `src_ptr` は有効かつ読み取り可能な `AVFrame*` であること。
unsafe fn source_hw_frame_shape(src_ptr: *const ffmpeg::ffi::AVFrame) -> Option<HwFrameShape> {
    // SAFETY: 呼び出し側が有効な `src_ptr` を保証する。`hw_frames_ctx` とその `data` が
    // 非 null の場合、FFmpeg 規約上 `AVHWFramesContext` を指す。
    unsafe {
        let frames_ctx_ref = (*src_ptr).hw_frames_ctx;
        if frames_ctx_ref.is_null() || (*frames_ctx_ref).data.is_null() {
            return None;
        }
        let frames_ctx = (*frames_ctx_ref).data as *const ffmpeg::ffi::AVHWFramesContext;
        Some(HwFrameShape {
            width: (*frames_ctx).width,
            height: (*frames_ctx).height,
            sw_format: (*frames_ctx).sw_format as i32,
        })
    }
}

/// `av_hwframe_transfer_get_formats(..., FROM)` の先頭候補フォーマットを取得する（診断ログ専用）。
///
/// # Safety
///
/// `src_ptr` は有効かつ読み取り可能な `AVFrame*` であること。
unsafe fn first_hw_transfer_from_format(src_ptr: *const ffmpeg::ffi::AVFrame) -> Option<i32> {
    // SAFETY: 呼び出し側が有効な `src_ptr` を保証する。`hw_frames_ctx` が非 null の場合のみ
    // `av_hwframe_transfer_get_formats` を呼び出し、確保された配列を必ず `av_free` で解放する。
    unsafe {
        let frames_ctx = (*src_ptr).hw_frames_ctx;
        if frames_ctx.is_null() || (*frames_ctx).data.is_null() {
            return None;
        }
        let mut formats: *mut ffmpeg::ffi::AVPixelFormat = std::ptr::null_mut();
        let ret = ffmpeg::ffi::av_hwframe_transfer_get_formats(
            frames_ctx,
            ffmpeg::ffi::AVHWFrameTransferDirection::AV_HWFRAME_TRANSFER_DIRECTION_FROM,
            &mut formats,
            0,
        );
        if ret < 0 || formats.is_null() {
            return None;
        }
        let first = *formats;
        ffmpeg::ffi::av_free(formats.cast());
        (first != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE).then_some(first as i32)
    }
}

/// 再利用バッファを `av_hwframe_transfer_data` 前に `av_frame_unref` で解放すべきか判定する。
/// D3D12VA 転送はクロップ後表示寸法ではなく `AVHWFramesContext` の符号化寸法をコピーするため、
/// 双方の形状が確定して一致する場合のみ再利用し、不明時・不一致時は解放側（fail-closed）に倒す。
pub(super) fn should_reset_reused_transfer_buffer(
    has_buffer: bool,
    display_dimensions_match: bool,
    is_writable: bool,
    allocated_hw_shape: Option<HwFrameShape>,
    source_hw_shape: Option<HwFrameShape>,
) -> bool {
    if !has_buffer {
        return false;
    }
    if !display_dimensions_match || !is_writable {
        return true;
    }
    match (allocated_hw_shape, source_hw_shape) {
        (Some(prev), Some(curr)) => prev != curr,
        _ => true,
    }
}

/// 転送前に再利用バッファの整合性を検査し、不一致または形状不明なら `av_frame_unref` する。
/// 返り値は `(呼出前バッファ有無, 事前解放済みか, 転送元 hw_frames_ctx 形状)`。
///
/// # Safety
///
/// `dst_ptr` は独占的に書き込み可能な有効な `AVFrame*`、`src_ptr` は読み取り可能な有効な
/// `AVFrame*` であること（互いに非エイリアス）。
pub(super) unsafe fn prepare_reused_transfer_buffer(
    dst: &mut HwTransferScratch,
    src_ptr: *const ffmpeg::ffi::AVFrame,
) -> (bool, bool, Option<HwFrameShape>) {
    // SAFETY: 呼び出し側が `dst` / `src_ptr` の有効性と非エイリアス性を保証する。
    unsafe {
        let dst_ptr = dst.frame.as_mut_ptr();
        let has_buffer = !(*dst_ptr).buf[0].is_null();
        let display_dimensions_match =
            (*dst_ptr).width == (*src_ptr).width && (*dst_ptr).height == (*src_ptr).height;
        let is_writable = has_buffer && ffmpeg::ffi::av_frame_is_writable(dst_ptr) != 0;
        let src_hw_shape = source_hw_frame_shape(src_ptr);
        let mut released_buffer = false;
        if should_reset_reused_transfer_buffer(
            has_buffer,
            display_dimensions_match,
            is_writable,
            dst.allocated_hw_shape,
            src_hw_shape,
        ) {
            ffmpeg::ffi::av_frame_unref(dst_ptr);
            dst.allocated_hw_shape = None;
            released_buffer = true;
        }
        (has_buffer, released_buffer, src_hw_shape)
    }
}

/// HW デコードフレームを既存の転記先 `HwTransferScratch` バッファへ再利用転送する。
/// 表示寸法だけでなく `AVHWFramesContext` の符号化寸法と `sw_format` が一致する定常フレームでのみ
/// バッファを再利用し、不一致時・形状不明時・非書込可能時は `av_frame_unref` 後に再確保する。
fn transfer_hardware_frame_reused(
    frame: &Video,
    dst: &mut HwTransferScratch,
) -> Result<(), YtbError> {
    // SAFETY: `frame.as_ptr()` は共有借用中の有効な HW `AVFrame*`、`dst.frame.as_mut_ptr()` は
    // 独占可変借用中の有効な `AVFrame*`（互いに非エイリアス）。`prepare_reused_transfer_buffer` で
    // 表示寸法・書込可否・`AVHWFramesContext` 形状（符号化寸法・`sw_format`）を検証して必要時に
    // `av_frame_unref` してから `av_hwframe_transfer_data` を実行し、成功後にスカラー属性のみを
    // `copy_reused_transfer_scalar_props` で転写する。
    unsafe {
        let src_ptr = frame.as_ptr();
        let (has_buffer, released_buffer, src_hw_shape) =
            prepare_reused_transfer_buffer(dst, src_ptr);
        let dst_ptr = dst.frame.as_mut_ptr();
        let mut result = ffmpeg::ffi::av_hwframe_transfer_data(dst_ptr, src_ptr, 0);
        if result < 0 && has_buffer && !released_buffer {
            // 形状が一致していても FFmpeg 側制約変化等で転記できなかった場合は解放して 1 回だけ再試行する。
            ffmpeg::ffi::av_frame_unref(dst_ptr);
            dst.allocated_hw_shape = None;
            result = ffmpeg::ffi::av_hwframe_transfer_data(dst_ptr, src_ptr, 0);
        }
        if result < 0 {
            dst.allocated_hw_shape = None;
            return Err(ffmpeg::Error::from(result).into());
        }
        dst.allocated_hw_shape = src_hw_shape;
        let log_key = HwTransferLogKey {
            src_format: (*src_ptr).format,
            sw_format: src_hw_shape.map(|shape| shape.sw_format),
            dst_format: (*dst_ptr).format,
            width: (*dst_ptr).width,
            height: (*dst_ptr).height,
            dst_linesize: [
                (*dst_ptr).linesize[0],
                (*dst_ptr).linesize[1],
                (*dst_ptr).linesize[2],
            ],
        };
        if dst.last_logged_key != Some(log_key) {
            let first_transfer_fmt = first_hw_transfer_from_format(src_ptr);
            tracing::info!(
                src_format = log_key.src_format,
                sw_format = ?log_key.sw_format,
                dst_format = log_key.dst_format,
                width = log_key.width,
                height = log_key.height,
                dst_linesize = ?log_key.dst_linesize,
                first_transfer_fmt = ?first_transfer_fmt,
                "HW フレーム転送の形式・寸法・ストライドを記録しました"
            );
            dst.last_logged_key = Some(log_key);
        }
        // av_frame_copy_props は既存 side_data を置換せず追記するため、再利用 dst では呼ばない。
        // 変換に必要なスカラー属性のみ転写元からコピーし、付随データの蓄積を防止する。
        copy_reused_transfer_scalar_props(dst_ptr, src_ptr);
    }
    Ok(())
}

/// HW 転送先の再利用 `AVFrame` から既存 side_data を除去し、色空間・SAR 等のスカラー属性のみを転写する。
///
/// # Safety
///
/// `dst_ptr` は有効かつ独占的に書き込み可能な `AVFrame*`、`src_ptr` は有効かつ読み取り可能な
/// `AVFrame*` であること（`dst_ptr` の既存 `side_data` は FFmpeg API 経由で解放される）。
pub(super) unsafe fn copy_reused_transfer_scalar_props(
    dst_ptr: *mut ffmpeg::ffi::AVFrame,
    src_ptr: *const ffmpeg::ffi::AVFrame,
) {
    // SAFETY: 本関数の `# Safety` 契約により、`dst_ptr` は有効かつ独占的に書き込み可能な `AVFrame*`、
    // `src_ptr` は有効かつ読み取り可能な `AVFrame*` である。既存 side_data を順次除去したうえで
    // スカラー色空間・SAR 属性のみをコピーする。
    unsafe {
        loop {
            if (*dst_ptr).nb_side_data <= 0 {
                break;
            }
            let sd_type = (*(*(*dst_ptr).side_data)).type_;
            ffmpeg::ffi::av_frame_remove_side_data(dst_ptr, sd_type);
        }
        (*dst_ptr).sample_aspect_ratio = (*src_ptr).sample_aspect_ratio;
        (*dst_ptr).color_range = (*src_ptr).color_range;
        (*dst_ptr).colorspace = (*src_ptr).colorspace;
        (*dst_ptr).color_primaries = (*src_ptr).color_primaries;
        (*dst_ptr).color_trc = (*src_ptr).color_trc;
        (*dst_ptr).chroma_location = (*src_ptr).chroma_location;
    }
}

pub(super) fn record_skipped_seek_frame(
    shared: &VideoPlaybackShared,
    seek_edge: &mut SeekEdgeFrame,
    prior_metadata: VideoColorMetadata,
    frame_metadata: VideoColorMetadata,
    pts_seconds: f64,
    decoded: Video,
    generation: u64,
) {
    if frame_metadata != prior_metadata {
        shared.update_color_metadata_for_generation(frame_metadata, generation);
    }
    seek_edge.latest_skipped = None;
    seek_edge.latest_skipped_raw = Some(SkippedRawFrame {
        pts_seconds,
        metadata: frame_metadata,
        decoded,
    });
}

/// 再利用する `decoded_scratch` の参照カウント済み内部バッファだけをスコープ終了時に確実に解放し、
/// `AVFrame` 本体アロケーションを再利用しつつ D3D11VA サーフェス等の残留保持を防ぐガード。
struct ScratchFrameUnrefGuard<'a>(&'a mut Video);

impl Drop for ScratchFrameUnrefGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.0.as_mut_ptr()` は独占借用中の有効な `AVFrame*` であり、
        // `av_frame_unref` は内部の参照カウント済みバッファだけを解放して `AVFrame` 本体は有効に保つ。
        unsafe {
            ffmpeg::ffi::av_frame_unref(self.0.as_mut_ptr());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_video_frames(
    decoder: &mut ffmpeg::decoder::Video,
    timeline: &mut VideoDecodeTimeline,
    shared: &Arc<VideoPlaybackShared>,
    cancel: &Arc<AtomicBool>,
    scaler_state: &mut Option<VideoScalerState>,
    plane_pool: &Arc<PlaneBufferPool>,
    decoded_scratch: &mut Video,
    hw_transfer_frame: &mut HwTransferScratch,
    #[cfg(windows)] zero_copy: &mut Option<ZeroCopyState>,
    seek_edge: &mut SeekEdgeFrame,
    cache_leading_frames: bool,
    generation: u64,
    reconnect_discard_before_seconds: Option<f64>,
    hardware_output_started: &mut bool,
) -> Result<bool, VideoDecodeError> {
    let mut produced_frame = false;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(produced_frame);
        }
        let decoded_guard = ScratchFrameUnrefGuard(decoded_scratch);
        let decoded = &mut *decoded_guard.0;
        let receive_started = crate::model::perf_stages::start();
        let receive_result = decoder.receive_frame(decoded);
        match receive_result {
            Ok(()) => {
                crate::model::perf_stages::record_decode_receive(receive_started);
                let Some(raw_pts) = decoded.timestamp().or_else(|| decoded.pts()) else {
                    continue;
                };
                let pts_seconds = if let Some(tracker) = &mut timeline.live_resync {
                    let raw_pts_seconds = raw_pts as f64 * f64::from(timeline.time_base);
                    match tracker.normalize_and_check_resync(raw_pts_seconds) {
                        LivePtsDecision::DropOutlier => continue,
                        LivePtsDecision::Accept {
                            pts_seconds: normalized,
                            flush_queue,
                        } => {
                            if flush_queue {
                                // 不連続再同期時は世代排他付きで古い待機フレームのみを破棄し、
                                // セッション側の error / last_presented を維持しつつ新フレームを即提示する。
                                // LivePtsAnchor のロックは既に解放済みのためロック順序違反は起きない。
                                shared.flush_pending_queue_for_generation(generation);
                                *seek_edge = SeekEdgeFrame::default();
                                timeline.start_seconds = normalized;
                            }
                            normalized
                        }
                    }
                } else {
                    normalized_pts_seconds(raw_pts, timeline.time_base, timeline.pts_origin_seconds)
                };
                if *hardware_output_started || !is_hardware_video_frame(decoded) {
                    produced_frame = true;
                }
                if reconnect_discard_before_seconds
                    .is_some_and(|threshold| pts_seconds <= threshold)
                {
                    continue;
                }
                let prior_metadata = shared.decode_color_metadata();
                let mut frame_metadata = color_metadata_from_frame(decoded, prior_metadata);
                let (mastering, max_cll, max_fall) = frame_hdr_side_data(decoded);
                frame_metadata.merge_side_data(mastering, max_cll, max_fall);
                let frame_duration = if decoded.duration() > 0 {
                    decoded.duration() as f64 * f64::from(timeline.time_base)
                } else {
                    shared.params().frame_interval()
                };
                let decoder_sar = (shared.params().sar_num, shared.params().sar_den);

                let will_skip_before_start = pts_seconds + frame_duration < timeline.start_seconds;
                // 通常シークのスキップ対象 GOP フレームでは GPU コピー・CPU 読み戻し・色変換を行わず、
                // EOF フォールバック用の未変換フレーム 1 枚だけを保持してシーク遅延とロック競合を防ぐ。
                // ただし先行フレームにのみ付随する HDR 輝度情報（MaxCLL 等）が後続表示フレームへ
                // 引き継がれるよう、色メタデータの更新だけは現行世代の共有状態へ反映する。
                if will_skip_before_start && !cache_leading_frames {
                    if !cancel.load(Ordering::Acquire) {
                        let owned_decoded = std::mem::replace(decoded, Video::empty());
                        record_skipped_seek_frame(
                            shared,
                            seek_edge,
                            prior_metadata,
                            frame_metadata,
                            pts_seconds,
                            owned_decoded,
                            generation,
                        );
                    }
                    continue;
                }
                let use_zero_copy_for_frame = {
                    #[cfg(windows)]
                    {
                        zero_copy
                            .as_ref()
                            .is_some_and(|zc| zc.matches_frame(decoded))
                            && !shared.frame_cache_enabled.load(Ordering::Acquire)
                            && !(will_skip_before_start && cache_leading_frames)
                    }
                    #[cfg(not(windows))]
                    {
                        false
                    }
                };
                if use_zero_copy_for_frame
                    && !will_skip_before_start
                    && !wait_for_queue_space(shared, cancel)
                {
                    return Ok(produced_frame);
                }
                let Some(yuv) = convert_decoded_video_frame(
                    decoded,
                    decoder_sar,
                    shared,
                    cancel,
                    scaler_state,
                    plane_pool,
                    hw_transfer_frame,
                    #[cfg(windows)]
                    zero_copy,
                    will_skip_before_start && cache_leading_frames,
                )
                .map_err(VideoDecodeError::from_ytb)?
                else {
                    return Ok(produced_frame);
                };
                // 変換完了時点で参照カウント済みバッファを解放してからキュー待機等へ進む。
                drop(decoded_guard);
                *hardware_output_started = true;
                produced_frame = true;
                if cancel.load(Ordering::Acquire) {
                    return Ok(produced_frame);
                }
                if will_skip_before_start {
                    if frame_metadata != prior_metadata {
                        shared.update_color_metadata_for_generation(frame_metadata, generation);
                    }
                    if cancel.load(Ordering::Acquire) {
                        return Ok(produced_frame);
                    }
                    let timed_frame = TimedYuv420Frame::new(pts_seconds, yuv)
                        .with_transfer_epoch(shared.transfer_epoch());
                    if cache_leading_frames {
                        let params = shared.params();
                        let frame_bytes =
                            usize::try_from(params.width * params.height).unwrap_or(0) * 3 / 2
                                * usize::from(timed_frame.frame.bytes_per_sample());
                        if frame_bytes > 0 {
                            let capacity_frames =
                                shared.cache_capacity_bytes() / frame_bytes.max(1);
                            let window_frames =
                                capacity_frames.saturating_sub(shared.queue_capacity_frames());
                            let window_seconds = window_frames as f64 * params.frame_interval();
                            if pts_seconds >= timeline.start_seconds - window_seconds {
                                if cancel.load(Ordering::Acquire) {
                                    return Ok(produced_frame);
                                }
                                shared.cache_only_frame_for_generation(
                                    timed_frame.clone(),
                                    generation,
                                );
                            }
                        }
                    }
                    seek_edge.latest_skipped = Some(timed_frame);
                    continue;
                }
                if !use_zero_copy_for_frame && !wait_for_queue_space(shared, cancel) {
                    return Ok(produced_frame);
                }
                if cancel.load(Ordering::Acquire) {
                    return Ok(produced_frame);
                }
                let Some(frame_epoch) =
                    shared.assign_decode_frame_metadata_for_generation(frame_metadata, generation)
                else {
                    return Ok(produced_frame);
                };
                let timed_frame =
                    TimedYuv420Frame::new(pts_seconds, yuv).with_transfer_epoch(frame_epoch);
                shared.push_frame_with_metadata_for_generation(
                    timed_frame,
                    frame_metadata,
                    generation,
                );
                seek_edge.pushed_any = true;
                // 最初の表示フレームを投入済みのため、シーク境界用の一時保持を即時解放する。
                seek_edge.latest_skipped = None;
                seek_edge.latest_skipped_raw = None;
            }
            Err(ffmpeg::Error::Eof) => return Ok(produced_frame),
            Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => {
                return Ok(produced_frame)
            }
            Err(error) => return Err(VideoDecodeError::from_ffmpeg(error)),
        }
    }
}

pub(super) fn normalized_pts_seconds(
    pts: i64,
    time_base: ffmpeg::Rational,
    pts_origin_seconds: f64,
) -> f64 {
    pts as f64 * f64::from(time_base) - pts_origin_seconds
}

fn wait_for_queue_space(shared: &Arc<VideoPlaybackShared>, cancel: &Arc<AtomicBool>) -> bool {
    let mut queue = crate::sync::lock_or_recover(&shared.queue);
    loop {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        if queue.frames.len() < shared.queue_capacity_frames() {
            return true;
        }
        queue = crate::sync::wait_or_recover(&shared.queue_space_available, queue);
    }
}
