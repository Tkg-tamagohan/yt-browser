#[cfg(windows)]
use std::collections::VecDeque;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::Arc;

#[cfg(windows)]
use ffmpeg::util::frame::video::Video;
#[cfg(windows)]
use ffmpeg_next as ffmpeg;

#[cfg(windows)]
use crate::error::YtbError;
#[cfg(windows)]
use crate::model::HwDecodeMode;

#[cfg(windows)]
use super::super::cpu_video_queue_capacity;
#[cfg(windows)]
use super::super::frame_cache::VideoPlaybackShared;
#[cfg(windows)]
use super::super::hdr::VideoScalerState;
#[cfg(windows)]
use super::super::hwdec::{
    open_d3d11_zero_copy_decoder, open_d3d12_zero_copy_decoder, open_video_decoder,
    D3d11ZeroCopyState, ZeroCopyState,
};
use super::PreparedVideoDecoder;
#[cfg(windows)]
use super::{HwTransferScratch, SeekEdgeFrame};

#[cfg(windows)]
pub(super) enum D3d11ReinitOutcome {
    ReinitializedD3d11 { new_generation: u64 },
    ReinitializedD3d12 { new_generation: u64 },
    SwitchedToCopyFallback,
    SwitchedToSoftware,
    Cancelled,
    Fatal(YtbError),
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub(super) fn reinitialize_d3d11_zero_copy_or_fallback(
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

pub(super) fn active_video_decoder_backend(prepared: &PreparedVideoDecoder) -> &'static str {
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
