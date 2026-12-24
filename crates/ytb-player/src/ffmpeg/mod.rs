use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use ffmpeg::media::Type;
use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::demux::{open_media_input, open_media_input_with_cancel};
use crate::error::YtbError;
use crate::hdr::VideoColorMetadata;
use crate::model::{MediaInput, VideoParams, Yuv420Frame};

mod av_log;
mod decoder;
mod frame_cache;
mod handle;
mod hdr;
mod hwdec;

pub use av_log::{ffmpeg_log_level_from_env, install_av_log_bridge, AvLogGuard, FfmpegLogLevel};
pub use frame_cache::VideoPlaybackShared;
pub use handle::VideoPlaybackHandle;

use hdr::{color_metadata_from_decoder, frame_from_video, probed_sample_aspect_ratio};

#[cfg(test)]
use crate::hdr::{HdrTransfer, VideoColorRange, YuvColorSpace};
#[cfg(test)]
use crate::model::TimedYuv420Frame;
#[cfg(test)]
use decoder::{
    copy_reused_transfer_scalar_props, is_hardware_video_frame, normalized_pts_seconds,
    prepare_reused_transfer_buffer, record_skipped_seek_frame, should_reset_reused_transfer_buffer,
    HwFrameShape, HwTransferScratch, SeekEdgeFrame,
};
#[cfg(all(test, windows))]
use decoder::{
    d3d12_readback_format_from_sw_format, release_direct_display_buffer_if_needed,
    transfer_hardware_frame_reused, try_transfer_d3d12_direct, D3d12DirectOutcome,
};
#[cfg(test)]
use ffmpeg::format::Pixel;
#[cfg(test)]
use handle::{join_decode_task_with_timeout, DecodeTask, FinishNotifier};
#[cfg(test)]
use hdr::{
    color_metadata_from_frame, convert_frame_to_yuv420, copy_plane, copy_plane_pooled,
    frame_hdr_side_data,
};
#[cfg(test)]
use hwdec::{
    configure_software_decoder_threading, find_hardware_decoder, hardware_candidates,
    hardware_get_format, software_decoder_thread_count, HardwareCopyBackend,
};
#[cfg(test)]
use std::collections::VecDeque;
#[cfg(test)]
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc;
#[cfg(test)]
use std::thread;
#[cfg(test)]
use std::time::{Duration, Instant};

pub(crate) const VIDEO_QUEUE_CAPACITY_CPU: usize = 3;
const VIDEO_QUEUE_CAPACITY_TINY_CPU: usize = 8;
const TINY_VIDEO_PIXEL_THRESHOLD: u64 = 640 * 360;
#[cfg(windows)]
pub(crate) const VIDEO_QUEUE_CAPACITY_ZERO_COPY: usize = 2;

fn cpu_video_queue_capacity(params: VideoParams) -> usize {
    let pixels = u64::from(params.width) * u64::from(params.height);
    if pixels > 0 && pixels < TINY_VIDEO_PIXEL_THRESHOLD {
        VIDEO_QUEUE_CAPACITY_TINY_CPU
    } else {
        VIDEO_QUEUE_CAPACITY_CPU
    }
}
/// 逆コマ送りフレームキャッシュの既定総バイト数上限（16 MiB）。
/// `--demuxer-max-back-bytes` 未指定時は mpv 同様の既定値へ合わせる。
pub const FRAME_CACHE_CAPACITY_BYTES: usize = 16 * 1024 * 1024;
const AV_TIME_BASE_SECONDS: f64 = 1_000_000.0;

#[cfg(test)]
fn seek_timestamp_seconds(
    seconds: f64,
    time_base: ffmpeg::Rational,
    stream_start_time: i64,
) -> i64 {
    let start_seconds = if stream_start_time == ffmpeg::ffi::AV_NOPTS_VALUE {
        0.0
    } else {
        stream_start_time as f64 * f64::from(time_base)
    };
    ((seconds + start_seconds).max(0.0) * AV_TIME_BASE_SECONDS) as i64
}

/// 入力ファイルから最初の映像フレームを YUV420P として取り出す。
/// Phase 0 では生成テスト映像で使う 8bit YUV420P だけを対象にする。
pub fn decode_first_yuv420_frame(path: &Path) -> Result<Yuv420Frame, YtbError> {
    ffmpeg::init()?;
    let mut ictx = ffmpeg::format::input(path)?;
    let input = ictx
        .streams()
        .best(Type::Video)
        .ok_or(ffmpeg::Error::StreamNotFound)?;
    let video_stream_index = input.index();
    let context_decoder = ffmpeg::codec::context::Context::from_parameters(input.parameters())?;
    let mut decoder = context_decoder.decoder().video()?;
    let stream_sar = probed_sample_aspect_ratio(&input, &decoder);

    for (stream, packet) in ictx.packets() {
        if stream.index() != video_stream_index {
            continue;
        }
        decoder.send_packet(&packet)?;
        if let Some(frame) = receive_first_frame(&mut decoder)? {
            return frame_from_video(&frame, stream_sar);
        }
    }
    decoder.send_eof()?;
    if let Some(frame) = receive_first_frame(&mut decoder)? {
        return frame_from_video(&frame, stream_sar);
    }
    Err(YtbError::Ffmpeg(format!(
        "映像フレームを取得できませんでした: {}",
        path.display()
    )))
}

fn receive_first_frame(decoder: &mut ffmpeg::decoder::Video) -> Result<Option<Video>, YtbError> {
    let mut decoded = Video::empty();
    match decoder.receive_frame(&mut decoded) {
        Ok(()) => Ok(Some(decoded)),
        Err(ffmpeg::Error::Eof) => Ok(None),
        Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// 映像ストリームの基本情報。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoStreamProbe {
    pub params: VideoParams,
    pub duration_seconds: f64,
    pub color_metadata: VideoColorMetadata,
}

/// ローカル映像ファイルの寸法、fps、長さを調べる。
pub fn probe_video_file(path: &Path) -> Result<VideoStreamProbe, YtbError> {
    probe_video_input(&MediaInput::local(path))
}

/// 映像入力の寸法、fps、長さを調べる。
pub fn probe_video_input(input: &MediaInput) -> Result<VideoStreamProbe, YtbError> {
    probe_video_input_with_cancel(input, None)
}

pub fn probe_video_input_with_cancel(
    input: &MediaInput,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<VideoStreamProbe, YtbError> {
    ffmpeg::init()?;
    let ictx = match cancel {
        Some(cancel) => open_media_input_with_cancel(input, cancel)?,
        None => open_media_input(input)?,
    };
    let input = ictx
        .streams()
        .best(Type::Video)
        .ok_or(ffmpeg::Error::StreamNotFound)?;
    let stream_duration = input.duration();
    let time_base = input.time_base();
    let rate = input.avg_frame_rate();
    let fallback_rate = input.rate();
    let context_decoder = ffmpeg::codec::context::Context::from_parameters(input.parameters())?;
    let decoder = context_decoder.decoder().video()?;
    let fps = resolve_video_fps(rate, fallback_rate, time_base, None);
    let duration = if ictx.duration() > 0 {
        ictx.duration() as f64 / AV_TIME_BASE_SECONDS
    } else if stream_duration > 0 {
        stream_duration as f64 * f64::from(time_base)
    } else {
        0.0
    };
    let (sar_num, sar_den) = probed_sample_aspect_ratio(&input, &decoder);
    Ok(VideoStreamProbe {
        params: VideoParams {
            width: decoder.width(),
            height: decoder.height(),
            fps,
            sar_num,
            sar_den,
        },
        duration_seconds: duration,
        color_metadata: color_metadata_from_decoder(&decoder),
    })
}

const MAX_PLAUSIBLE_VIDEO_FPS: f64 = 240.0;

fn rational_seconds_per_frame(rate: ffmpeg::Rational) -> Option<f64> {
    if rate.denominator() == 0 || rate.numerator() <= 0 {
        return None;
    }
    let fps = f64::from(rate.numerator()) / f64::from(rate.denominator());
    (fps.is_finite() && fps > 0.0).then_some(fps)
}

fn plausible_video_fps(fps: f64) -> Option<f64> {
    (fps.is_finite() && fps > 0.0 && fps <= MAX_PLAUSIBLE_VIDEO_FPS).then_some(fps)
}

fn rational_is_inverse_time_base(rate: ffmpeg::Rational, time_base: ffmpeg::Rational) -> bool {
    if rate.numerator() <= 0
        || rate.denominator() <= 0
        || time_base.numerator() <= 0
        || time_base.denominator() <= 0
    {
        return false;
    }
    i64::from(rate.numerator()) * i64::from(time_base.numerator())
        == i64::from(rate.denominator()) * i64::from(time_base.denominator())
}

/// コンテナの `avg_frame_rate`、`r_frame_rate`（`frame_rate`）、およびマニフェスト由来の `fps_hint` から
/// 妥当なフレームレートを解決する。
/// `fpsprobesize=0` 下の `DefaultDuration` なし WebM 等では `r_frame_rate` に `1 / time_base`（`1000.0` 等）が
/// 残るため、上限 `MAX_PLAUSIBLE_VIDEO_FPS` 超過値および `fps_hint` 存在時の `1 / time_base` 仮値を除外する。
fn resolve_video_fps(
    avg_frame_rate: ffmpeg::Rational,
    frame_rate: ffmpeg::Rational,
    time_base: ffmpeg::Rational,
    fps_hint: Option<f64>,
) -> f64 {
    if let Some(avg) = rational_seconds_per_frame(avg_frame_rate).and_then(plausible_video_fps) {
        return avg;
    }
    let hint = fps_hint.and_then(plausible_video_fps);
    if let Some(r_fps) = rational_seconds_per_frame(frame_rate).and_then(plausible_video_fps) {
        if !rational_is_inverse_time_base(frame_rate, time_base) {
            return r_fps;
        }
        if let Some(h) = hint {
            return h;
        }
        return r_fps;
    }
    hint.unwrap_or(30.0)
}

#[cfg(test)]
mod tests;
