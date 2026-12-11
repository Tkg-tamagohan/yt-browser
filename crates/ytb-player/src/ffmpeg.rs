use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ffmpeg::format::Pixel;
use ffmpeg::media::Type;
use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::demux::{
    open_media_input, open_media_input_with_cancel, DemuxEvent, DemuxPacketStream, DemuxStreamInfo,
    SharedPacketDemuxer, DEFAULT_DEMUXER_MAX_BYTES,
};
use crate::error::YtbError;
use crate::hdr::{
    measure_peak_nits, HdrTransfer, VideoColorMetadata, VideoColorRange, YuvColorSpace,
};
use crate::model::{
    normalized_sample_aspect_ratio, select_due_frame, select_forward_step_frame,
    yuv420_pixel_format_name, FrameCache, HwDecodeMode, MediaInput, PlaneBuffer, PlaneBufferPool,
    TimedYuv420Frame, VideoParams, Yuv420Frame, Yuv420PlaneLayout,
};
#[cfg(windows)]
use crate::render::{
    D3d11SharedDeviceContext, D3d11ZeroCopyFrame, D3d11ZeroCopyRing, DirectArraySrvs,
    ReentrantDeviceLock,
};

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

fn frame_from_video(frame: &Video, fallback_sar: (u32, u32)) -> Result<Yuv420Frame, YtbError> {
    let mut scaler_state = None;
    convert_frame_to_yuv420(frame, &mut scaler_state, fallback_sar, None)
}

fn sample_aspect_ratio(value: ffmpeg::Rational) -> (u32, u32) {
    let numerator = u32::try_from(value.numerator()).unwrap_or(0);
    let denominator = u32::try_from(value.denominator()).unwrap_or(0);
    normalized_sample_aspect_ratio(numerator, denominator)
}

fn stream_sample_aspect_ratio(stream: &ffmpeg::format::stream::Stream<'_>) -> (u32, u32) {
    let value = unsafe { (*stream.as_ptr()).sample_aspect_ratio };
    let numerator = u32::try_from(value.num).unwrap_or(0);
    let denominator = u32::try_from(value.den).unwrap_or(0);
    normalized_sample_aspect_ratio(numerator, denominator)
}

fn codec_parameters_sample_aspect_ratio(parameters: &ffmpeg::codec::Parameters) -> (u32, u32) {
    // ffmpeg-next は codecpar の sample_aspect_ratio を公開しないため、
    // demuxer が保持する AVCodecParameters から直接読む。
    let value = unsafe { (*parameters.as_ptr()).sample_aspect_ratio };
    let numerator = u32::try_from(value.num).unwrap_or(0);
    let denominator = u32::try_from(value.den).unwrap_or(0);
    normalized_sample_aspect_ratio(numerator, denominator)
}

fn probed_sample_aspect_ratio(
    stream: &ffmpeg::format::stream::Stream<'_>,
    decoder: &ffmpeg::decoder::Video,
) -> (u32, u32) {
    match stream_sample_aspect_ratio(stream) {
        (1, 1) => match codec_parameters_sample_aspect_ratio(&stream.parameters()) {
            (1, 1) => sample_aspect_ratio(decoder.aspect_ratio()),
            sar => sar,
        },
        sar => sar,
    }
}

fn effective_frame_sample_aspect_ratio(frame: &Video, fallback_sar: (u32, u32)) -> (u32, u32) {
    let frame_sar = sample_aspect_ratio(frame.aspect_ratio());
    if fallback_sar == (1, 1) {
        frame_sar
    } else {
        fallback_sar
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Yuv420OutputFormat {
    pixel: Pixel,
    bit_depth: u8,
    plane_layout: Yuv420PlaneLayout,
    high_bit_upper_aligned: bool,
}

fn copy_yuv420_frame(
    frame: &Video,
    output: Yuv420OutputFormat,
    fallback_sar: (u32, u32),
    plane_pool: Option<&Arc<PlaneBufferPool>>,
) -> Result<Yuv420Frame, YtbError> {
    let width = frame.width();
    let height = frame.height();
    let (sar_num, sar_den) = effective_frame_sample_aspect_ratio(frame, fallback_sar);
    let y = copy_plane_pooled(frame, 0, width, height, output.bit_depth, 1, plane_pool);
    let result = match output.plane_layout {
        Yuv420PlaneLayout::Planar3 => Yuv420Frame::new_planar_buffers(
            width,
            height,
            output.bit_depth,
            sar_num,
            sar_den,
            output.high_bit_upper_aligned,
            y,
            copy_plane_pooled(
                frame,
                1,
                width.div_ceil(2),
                height.div_ceil(2),
                output.bit_depth,
                1,
                plane_pool,
            ),
            copy_plane_pooled(
                frame,
                2,
                width.div_ceil(2),
                height.div_ceil(2),
                output.bit_depth,
                1,
                plane_pool,
            ),
        ),
        Yuv420PlaneLayout::SemiPlanar2 => Yuv420Frame::new_semi_planar_buffers(
            width,
            height,
            output.bit_depth,
            sar_num,
            sar_den,
            output.high_bit_upper_aligned,
            y,
            copy_plane_pooled(
                frame,
                1,
                width.div_ceil(2),
                height.div_ceil(2),
                output.bit_depth,
                2,
                plane_pool,
            ),
        ),
    };
    result.validate()?;
    Ok(result)
}

fn copy_plane_pooled(
    frame: &Video,
    plane: usize,
    width: u32,
    height: u32,
    bit_depth: u8,
    components: usize,
    plane_pool: Option<&Arc<PlaneBufferPool>>,
) -> PlaneBuffer {
    let stride = frame.stride(plane);
    let bytes_per_sample = if bit_depth > 8 { 2 } else { 1 };
    let row_len = width as usize * bytes_per_sample * components;
    let total_len = row_len * height as usize;
    let mut output = match plane_pool {
        Some(pool) => pool.acquire(total_len),
        None => Vec::with_capacity(total_len),
    };
    let data = frame.data(plane);
    if stride == row_len {
        output.extend_from_slice(&data[..total_len]);
    } else {
        for row in 0..height as usize {
            let start = row * stride;
            output.extend_from_slice(&data[start..start + row_len]);
        }
    }
    match plane_pool {
        Some(pool) => PlaneBuffer::from_pooled(output, Arc::clone(pool)),
        None => PlaneBuffer::from_vec(output),
    }
}

#[cfg(test)]
fn copy_plane(
    frame: &Video,
    plane: usize,
    width: u32,
    height: u32,
    bit_depth: u8,
    components: usize,
) -> Vec<u8> {
    copy_plane_pooled(frame, plane, width, height, bit_depth, components, None)
        .as_slice()
        .to_vec()
}

fn yuv420_output_format(source: Pixel) -> Yuv420OutputFormat {
    let planar = |pixel, bit_depth| Yuv420OutputFormat {
        pixel,
        bit_depth,
        plane_layout: Yuv420PlaneLayout::Planar3,
        high_bit_upper_aligned: false,
    };
    match source {
        Pixel::NV12 => Yuv420OutputFormat {
            pixel: Pixel::NV12,
            bit_depth: 8,
            plane_layout: Yuv420PlaneLayout::SemiPlanar2,
            high_bit_upper_aligned: false,
        },
        Pixel::P010LE | Pixel::P010BE => Yuv420OutputFormat {
            pixel: Pixel::P010LE,
            bit_depth: 10,
            plane_layout: Yuv420PlaneLayout::SemiPlanar2,
            high_bit_upper_aligned: true,
        },
        Pixel::YUV420P9LE | Pixel::YUV420P9BE => planar(Pixel::YUV420P9LE, 9),
        Pixel::YUV420P10LE | Pixel::YUV420P10BE => planar(Pixel::YUV420P10LE, 10),
        Pixel::YUV420P12LE | Pixel::YUV420P12BE => planar(Pixel::YUV420P12LE, 12),
        Pixel::YUV420P14LE | Pixel::YUV420P14BE => planar(Pixel::YUV420P14LE, 14),
        Pixel::YUV420P16LE | Pixel::YUV420P16BE => planar(Pixel::YUV420P16LE, 16),
        _ => planar(Pixel::YUV420P, 8),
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

fn color_metadata_from_decoder(decoder: &ffmpeg::decoder::Video) -> VideoColorMetadata {
    color_metadata_from_parts(
        decoder.color_space(),
        decoder.color_range(),
        decoder.color_primaries(),
        decoder.color_transfer_characteristic(),
    )
}

fn color_metadata_from_frame(frame: &Video, base: VideoColorMetadata) -> VideoColorMetadata {
    use ffmpeg::util::color::{Primaries, Range, Space, TransferCharacteristic};
    let mut metadata = base;
    match frame.color_space() {
        Space::Unspecified => {}
        Space::BT709 => metadata.color_space = YuvColorSpace::Bt709,
        Space::BT2020NCL | Space::BT2020CL => metadata.color_space = YuvColorSpace::Bt2020,
        _ => metadata.color_space = YuvColorSpace::Bt601,
    }
    match frame.color_range() {
        Range::Unspecified => {}
        Range::JPEG => metadata.range = VideoColorRange::Full,
        _ => metadata.range = VideoColorRange::Limited,
    }
    match frame.color_primaries() {
        Primaries::Unspecified => {}
        Primaries::BT2020 => metadata.bt2020_primaries = true,
        _ => metadata.bt2020_primaries = false,
    }
    match frame.color_transfer_characteristic() {
        TransferCharacteristic::Unspecified => {}
        TransferCharacteristic::SMPTE2084 => metadata.transfer = HdrTransfer::Pq,
        TransferCharacteristic::ARIB_STD_B67 => metadata.transfer = HdrTransfer::Hlg,
        _ => metadata.transfer = HdrTransfer::Sdr,
    }
    metadata
}

fn color_metadata_from_parts(
    color_space: ffmpeg::util::color::Space,
    color_range: ffmpeg::util::color::Range,
    primaries: ffmpeg::util::color::Primaries,
    transfer: ffmpeg::util::color::TransferCharacteristic,
) -> VideoColorMetadata {
    use ffmpeg::util::color::{Primaries, Range, Space, TransferCharacteristic};
    VideoColorMetadata {
        color_space: match color_space {
            Space::BT709 => YuvColorSpace::Bt709,
            Space::BT2020NCL | Space::BT2020CL => YuvColorSpace::Bt2020,
            _ => YuvColorSpace::Bt601,
        },
        range: match color_range {
            Range::JPEG => VideoColorRange::Full,
            _ => VideoColorRange::Limited,
        },
        transfer: match transfer {
            TransferCharacteristic::SMPTE2084 => HdrTransfer::Pq,
            TransferCharacteristic::ARIB_STD_B67 => HdrTransfer::Hlg,
            _ => HdrTransfer::Sdr,
        },
        bt2020_primaries: primaries == Primaries::BT2020,
        mastering_max_luminance: None,
        max_cll: None,
        max_fall: None,
    }
}

fn read_ne_i32(data: &[u8], offset: usize) -> Option<i32> {
    data.get(offset..offset + 4)
        .map(|bytes| i32::from_ne_bytes(bytes.try_into().expect("4 bytes")))
}

fn read_ne_u32(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_ne_bytes(bytes.try_into().expect("4 bytes")))
}

fn read_rational_f64(data: &[u8], offset: usize) -> Option<f64> {
    let numerator = read_ne_i32(data, offset)?;
    let denominator = read_ne_i32(data, offset + 4)?;
    (denominator != 0).then_some(f64::from(numerator) / f64::from(denominator))
}

fn frame_hdr_side_data(frame: &Video) -> (Option<f64>, Option<u32>, Option<u32>) {
    use ffmpeg::util::frame::side_data::Type;
    let mastering = frame
        .side_data(Type::MasteringDisplayMetadata)
        .and_then(|side_data| {
            let data = side_data.data();
            let has_luminance = read_ne_i32(data, 84)? != 0;
            has_luminance.then(|| read_rational_f64(data, 72)).flatten()
        });
    let mut max_cll = None;
    let mut max_fall = None;
    if let Some(side_data) = frame.side_data(Type::ContentLightLevel) {
        max_cll = read_ne_u32(side_data.data(), 0);
        max_fall = read_ne_u32(side_data.data(), 4);
    }
    (mastering, max_cll, max_fall)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HardwareCopyBackend {
    D3d11va,
    Nvdec,
    Vulkan,
    Vaapi,
}

impl HardwareCopyBackend {
    fn device_type(self) -> ffmpeg::ffi::AVHWDeviceType {
        match self {
            Self::D3d11va => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            Self::Nvdec => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            Self::Vulkan => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
            Self::Vaapi => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::D3d11va => "d3d11va-copy",
            Self::Nvdec => "nvdec-copy",
            Self::Vulkan => "vulkan-copy",
            Self::Vaapi => "vaapi-copy",
        }
    }
}

fn hardware_candidates(mode: HwDecodeMode) -> Vec<HardwareCopyBackend> {
    match mode {
        HwDecodeMode::Auto | HwDecodeMode::AutoCopy | HwDecodeMode::AutoSafe => {
            #[cfg(target_os = "linux")]
            {
                vec![
                    HardwareCopyBackend::Vaapi,
                    HardwareCopyBackend::Vulkan,
                    HardwareCopyBackend::Nvdec,
                ]
            }
            #[cfg(not(target_os = "linux"))]
            {
                vec![
                    HardwareCopyBackend::D3d11va,
                    HardwareCopyBackend::Nvdec,
                    HardwareCopyBackend::Vulkan,
                ]
            }
        }
        HwDecodeMode::D3d11va | HwDecodeMode::D3d11vaCopy => vec![HardwareCopyBackend::D3d11va],
        HwDecodeMode::NvdecCopy => vec![HardwareCopyBackend::Nvdec],
        HwDecodeMode::VulkanCopy => vec![HardwareCopyBackend::Vulkan],
        HwDecodeMode::VaapiCopy => vec![HardwareCopyBackend::Vaapi],
        HwDecodeMode::No | HwDecodeMode::ZeroCopyExperimental => vec![],
    }
}

fn software_decoder_thread_count() -> usize {
    thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(2)
        .clamp(2, 8)
}

fn configure_software_decoder_threading(context: &mut ffmpeg::codec::context::Context) {
    context.set_threading(ffmpeg::codec::threading::Config {
        kind: ffmpeg::codec::threading::Type::Frame,
        count: software_decoder_thread_count(),
    });
    unsafe {
        // ffmpeg-next の threading::Type は単一種別だけを表現できるため、
        // Frame 並列を設定した後に Slice 並列ビットを直接追加する。
        (*context.as_mut_ptr()).thread_type =
            ffmpeg::ffi::FF_THREAD_FRAME | ffmpeg::ffi::FF_THREAD_SLICE;
    }
}

unsafe extern "C" fn hardware_get_format(
    context: *mut ffmpeg::ffi::AVCodecContext,
    formats: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    unsafe {
        if context.is_null() || formats.is_null() {
            return ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        }
        let opaque = (*context).opaque;
        if opaque.is_null() {
            return ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        }
        // opaque には実ポインタではなく pixel format 値 + 1 を格納する。
        // FFmpeg は opaque を透過的にコールバックへ返すだけで dereference しない。
        let desired_value = opaque as usize - 1;
        let mut current = formats;
        while *current != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *current as i32 as usize == desired_value {
                return *current;
            }
            current = current.add(1);
        }
        // hwaccel 側がプロファイルや解像度を拒否した再交渉では、desired が
        // 候補から外れる。NONE を返すと decode 全体が失敗するため、FFmpeg の
        // 既定選択へ委ねて同じ decoder context のソフトウェア経路へ退避する。
        ffmpeg::ffi::avcodec_default_get_format(context, formats)
    }
}

fn hardware_pixel_format(
    codec: ffmpeg::Codec,
    device_type: ffmpeg::ffi::AVHWDeviceType,
) -> Option<ffmpeg::ffi::AVPixelFormat> {
    unsafe {
        let mut index = 0;
        loop {
            let config = ffmpeg::ffi::avcodec_get_hw_config(codec.as_ptr(), index);
            if config.is_null() {
                return None;
            }
            let config = &*config;
            if config.device_type == device_type
                && config.methods & ffmpeg::ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0
            {
                return Some(config.pix_fmt);
            }
            index += 1;
        }
    }
}

fn find_hardware_decoder(
    codec_id: ffmpeg::codec::Id,
    device_type: ffmpeg::ffi::AVHWDeviceType,
) -> Option<(ffmpeg::Codec, ffmpeg::ffi::AVPixelFormat)> {
    unsafe {
        let wanted_id: ffmpeg::ffi::AVCodecID = codec_id.into();
        let mut opaque = std::ptr::null_mut();
        loop {
            let codec_ptr = ffmpeg::ffi::av_codec_iterate(&mut opaque);
            if codec_ptr.is_null() {
                return None;
            }
            if ffmpeg::ffi::av_codec_is_decoder(codec_ptr) == 0 || (*codec_ptr).id != wanted_id {
                continue;
            }
            let codec = ffmpeg::Codec::wrap(codec_ptr);
            if let Some(pixel_format) = hardware_pixel_format(codec, device_type) {
                return Some((codec, pixel_format));
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn vaapi_runtime_libraries_present() -> bool {
    const LIB_DIRS: &[&str] = &[
        "/lib",
        "/usr/lib",
        "/lib64",
        "/usr/lib64",
        "/lib/x86_64-linux-gnu",
        "/usr/lib/x86_64-linux-gnu",
        "/lib/aarch64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
    ];
    let has_library = |name: &str| {
        LIB_DIRS
            .iter()
            .any(|dir| std::path::Path::new(dir).join(name).exists())
    };
    has_library("libva.so.2") && has_library("libva-drm.so.2")
}

#[cfg(not(target_os = "linux"))]
fn vaapi_runtime_libraries_present() -> bool {
    true
}

fn open_hardware_decoder(
    parameters: ffmpeg::codec::Parameters,
    backend: HardwareCopyBackend,
) -> Result<ffmpeg::decoder::Video, YtbError> {
    if matches!(backend, HardwareCopyBackend::Vaapi) && !vaapi_runtime_libraries_present() {
        return Err(YtbError::Ffmpeg(
            "vaapi-copy に必要な libva/libva-drm が見つかりません".to_string(),
        ));
    }
    let mut context = ffmpeg::codec::context::Context::from_parameters(parameters)?;
    let Some((codec, pixel_format)) = find_hardware_decoder(context.id(), backend.device_type())
    else {
        return Err(YtbError::Ffmpeg(format!(
            "{} に対応する decoder hwaccel が見つかりません",
            backend.name()
        )));
    };
    unsafe {
        let context_ptr = context.as_mut_ptr();
        let mut device_context = std::ptr::null_mut();
        let result = ffmpeg::ffi::av_hwdevice_ctx_create(
            &mut device_context,
            backend.device_type(),
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        );
        if result < 0 || device_context.is_null() {
            return Err(ffmpeg::Error::from(result).into());
        }
        (*context_ptr).hw_device_ctx = device_context;
        // codec open 後も FFmpeg 側が参照するコールバック状態。FFmpeg は opaque を
        // dereference せず get_format へ返すだけなので、小さな列挙値を +1 した整数として
        // 格納し、decoder 再オープンごとのヒープリークを避ける。
        (*context_ptr).opaque = (pixel_format as i32 as usize + 1) as *mut std::ffi::c_void;
        (*context_ptr).get_format = Some(hardware_get_format);
    }
    context
        .decoder()
        .open_as(codec)?
        .video()
        .map_err(Into::into)
}

impl Yuv420OutputFormat {
    fn pixel_format_name(self) -> &'static str {
        yuv420_pixel_format_name(self.plane_layout, self.bit_depth)
    }
}

#[cfg(windows)]
unsafe extern "C" fn d3d11_ffmpeg_lock(lock_ctx: *mut std::ffi::c_void) {
    if !lock_ctx.is_null() {
        let lock = &*(lock_ctx as *const ReentrantDeviceLock);
        lock.lock_raw();
    }
}

#[cfg(windows)]
unsafe extern "C" fn d3d11_ffmpeg_unlock(lock_ctx: *mut std::ffi::c_void) {
    if !lock_ctx.is_null() {
        let lock = &*(lock_ctx as *const ReentrantDeviceLock);
        lock.unlock_raw();
    }
}

#[cfg(windows)]
unsafe extern "C" fn d3d11_ffmpeg_free_lock(ctx: *mut ffmpeg::ffi::AVHWDeviceContext) {
    if !ctx.is_null() && !(*ctx).user_opaque.is_null() {
        let _ = Arc::from_raw((*ctx).user_opaque as *const ReentrantDeviceLock);
        (*ctx).user_opaque = std::ptr::null_mut();
    }
}

/// B-2 直接 SRV 経路で FFmpeg `AVFrame` の参照カウントを保持するスレッド安全ラッパ。
#[cfg(windows)]
struct OwnedVideoFrame(#[allow(dead_code)] Video);

// SAFETY: `AVFrame` の内部 `AVBufferRef` は原子参照カウントでスレッド安全に解放できる。
// 所有後は一切書き換えず `Drop` 時の `av_frame_free` のみを行う。
#[cfg(windows)]
unsafe impl Send for OwnedVideoFrame {}
#[cfg(windows)]
unsafe impl Sync for OwnedVideoFrame {}

#[cfg(windows)]
struct CachedDirectArraySrvs {
    tex_ptr: usize,
    array_size: u32,
    is_10bit: bool,
    slots: Vec<Option<Arc<DirectArraySrvs>>>,
}

#[cfg(windows)]
struct D3d11ZeroCopyState {
    shared: D3d11SharedDeviceContext,
    ring: D3d11ZeroCopyRing,
    use_ring_fallback: bool,
    /// デコーダの `Texture2DArray` スライス単位で共有する直接 SRV キャッシュ。
    /// `FirstArraySlice = slice, ArraySize = 1` で生成し、デコーダ破棄時に同時解放されるため
    /// VRAM 残留・ポインタ再利用 ABA・AMD RDNA3 の配列 UV ストライド不整合をすべて回避する。
    cached_direct_srvs: Option<CachedDirectArraySrvs>,
}

#[cfg(windows)]
impl D3d11ZeroCopyState {
    fn new(shared: D3d11SharedDeviceContext) -> Self {
        let ring = D3d11ZeroCopyRing::new(shared.clone());
        Self {
            shared,
            ring,
            use_ring_fallback: false,
            cached_direct_srvs: None,
        }
    }

    fn build_gpu_frame(
        &mut self,
        decoded: Video,
        fallback_sar: (u32, u32),
        cancel: &AtomicBool,
    ) -> Result<Option<Yuv420Frame>, YtbError> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};

        let width = decoded.width();
        let height = decoded.height();
        let (sar_num, sar_den) = effective_frame_sample_aspect_ratio(&decoded, fallback_sar);
        let (raw_tex, array_slice, is_10bit) = unsafe {
            let ptr = decoded.as_ptr();
            let raw_tex = (*ptr).data[0] as *mut std::ffi::c_void;
            let array_slice = (*ptr).data[1] as usize as u32;
            let is_10bit = if !(*ptr).hw_frames_ctx.is_null() {
                let frames_ctx =
                    (*(*ptr).hw_frames_ctx).data as *const ffmpeg::ffi::AVHWFramesContext;
                !frames_ctx.is_null()
                    && matches!(
                        (*frames_ctx).sw_format,
                        ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010LE
                            | ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010BE
                    )
            } else {
                false
            };
            (raw_tex, array_slice, is_10bit)
        };
        if raw_tex.is_null() {
            return Err(YtbError::Ffmpeg(
                "D3D11VA フレームの ID3D11Texture2D ポインタが null です".into(),
            ));
        }
        let texture = unsafe {
            ID3D11Texture2D::from_raw_borrowed(&raw_tex)
                .ok_or_else(|| YtbError::Ffmpeg("ID3D11Texture2D の借用に失敗しました".into()))?
                .clone()
        };
        let bit_depth = if is_10bit { 10 } else { 8 };
        let high_bit_upper_aligned = is_10bit;

        // 一次経路 (B-2): デコーダ Texture2DArray スライスを GPU コピー 0 回で直接 SRV サンプル。
        if !self.use_ring_fallback {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut desc) };
            let tex_key = raw_tex as usize;
            let array_size = desc.ArraySize.max(1);
            let slice_idx = array_slice as usize;
            let needs_reset = self.cached_direct_srvs.as_ref().is_none_or(|cached| {
                cached.tex_ptr != tex_key
                    || cached.array_size != array_size
                    || cached.is_10bit != is_10bit
            });
            if needs_reset {
                self.cached_direct_srvs = Some(CachedDirectArraySrvs {
                    tex_ptr: tex_key,
                    array_size,
                    is_10bit,
                    slots: vec![None; array_size as usize],
                });
            }
            let cached_slot = self
                .cached_direct_srvs
                .as_mut()
                .and_then(|cached| cached.slots.get_mut(slice_idx));
            let srvs = if let Some(slot) = cached_slot {
                if let Some(existing) = slot.as_ref() {
                    Some(Arc::clone(existing))
                } else {
                    match self
                        .shared
                        .create_direct_array_srvs(&texture, array_slice, is_10bit)
                    {
                        Ok(created) => {
                            *slot = Some(Arc::clone(&created));
                            Some(created)
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "D3D11VA 直接 SRV 作成不可のため同一デバイス内 K=4 リング経路 (B-1) へ自動退避します"
                            );
                            self.cached_direct_srvs = None;
                            self.use_ring_fallback = true;
                            None
                        }
                    }
                }
            } else {
                self.cached_direct_srvs = None;
                self.use_ring_fallback = true;
                None
            };
            if let Some(srvs) = srvs {
                let owner: Arc<dyn std::any::Any + Send + Sync> =
                    Arc::new(OwnedVideoFrame(decoded));
                let gpu_frame = Arc::new(D3d11ZeroCopyFrame::from_direct_array_slice(
                    &texture, srvs, is_10bit, owner,
                ));
                let frame = Yuv420Frame::new_gpu(
                    width,
                    height,
                    bit_depth,
                    sar_num,
                    sar_den,
                    high_bit_upper_aligned,
                    gpu_frame,
                );
                frame.validate()?;
                return Ok(Some(frame));
            }
        }

        // 自動退避経路 (B-1): 同一 ID3D11Device 上の独立 K=4 リングへ可視 D3D11_BOX のみ GPU コピー。
        let Some(gpu_frame) = self.ring.copy_from_array_slice(
            &texture,
            array_slice,
            width,
            height,
            is_10bit,
            cancel,
        )?
        else {
            return Ok(None);
        };
        drop(decoded);
        let frame = Yuv420Frame::new_gpu(
            width,
            height,
            bit_depth,
            sar_num,
            sar_den,
            high_bit_upper_aligned,
            gpu_frame,
        );
        frame.validate()?;
        Ok(Some(frame))
    }
}

/// 描画器と同一の `ID3D11Device` / `ID3D11DeviceContext` / 再入可能ロックを注入して
/// FFmpeg D3D11VA ゼロコピーデコーダを開く。
#[cfg(windows)]
fn open_d3d11_zero_copy_decoder(
    parameters: ffmpeg::codec::Parameters,
    shared: &D3d11SharedDeviceContext,
) -> Result<ffmpeg::decoder::Video, YtbError> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_DECODER, D3D11_BIND_SHADER_RESOURCE};

    if !shared.supports_zero_copy() {
        return Err(YtbError::Ffmpeg(
            "WARP デバイスのため D3D11VA ゼロコピーを無効化します".into(),
        ));
    }
    let mut context = ffmpeg::codec::context::Context::from_parameters(parameters)?;
    let Some((codec, pixel_format)) = find_hardware_decoder(
        context.id(),
        ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
    ) else {
        return Err(YtbError::Ffmpeg(
            "d3d11va ゼロコピーに対応する decoder hwaccel が見つかりません".into(),
        ));
    };
    unsafe {
        let mut device_ctx_buf = ffmpeg::ffi::av_hwdevice_ctx_alloc(
            ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
        );
        if device_ctx_buf.is_null() {
            return Err(YtbError::Ffmpeg(
                "av_hwdevice_ctx_alloc(D3D11VA) に失敗しました".into(),
            ));
        }
        let hwdev_ctx = (*device_ctx_buf).data as *mut ffmpeg::ffi::AVHWDeviceContext;
        let d3d11_ctx = (*hwdev_ctx).hwctx as *mut ffmpeg::ffi::AVD3D11VADeviceContext;
        let lock_ptr = Arc::into_raw(Arc::clone(shared.device_lock())) as *mut std::ffi::c_void;
        (*hwdev_ctx).user_opaque = lock_ptr;
        (*hwdev_ctx).free = Some(d3d11_ffmpeg_free_lock);
        (*d3d11_ctx).device = shared.device().clone().into_raw().cast();
        (*d3d11_ctx).device_context = shared.context().clone().into_raw().cast();
        (*d3d11_ctx).lock = Some(d3d11_ffmpeg_lock);
        (*d3d11_ctx).unlock = Some(d3d11_ffmpeg_unlock);
        (*d3d11_ctx).lock_ctx = lock_ptr;
        (*d3d11_ctx).BindFlags = (D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE).0 as u32;

        let init_res = ffmpeg::ffi::av_hwdevice_ctx_init(device_ctx_buf);
        if init_res < 0 {
            ffmpeg::ffi::av_buffer_unref(&mut device_ctx_buf);
            return Err(ffmpeg::Error::from(init_res).into());
        }
        let context_ptr = context.as_mut_ptr();
        (*context_ptr).hw_device_ctx = device_ctx_buf;
        (*context_ptr).extra_hw_frames = 5;
        (*context_ptr).opaque = (pixel_format as i32 as usize + 1) as *mut std::ffi::c_void;
        (*context_ptr).get_format = Some(hardware_get_format);
    }
    context
        .decoder()
        .open_as(codec)?
        .video()
        .map_err(Into::into)
}

fn open_video_decoder(
    parameters: ffmpeg::codec::Parameters,
    mode: HwDecodeMode,
) -> Result<(ffmpeg::decoder::Video, bool), YtbError> {
    for backend in hardware_candidates(mode) {
        match open_hardware_decoder(parameters.clone(), backend) {
            Ok(decoder) => {
                tracing::info!(backend = backend.name(), "hwdec-copy backend enabled");
                eprintln!("hwdec-copy backend enabled: {}", backend.name());
                return Ok((decoder, true));
            }
            Err(error) => {
                tracing::warn!(
                    backend = backend.name(),
                    error = %error,
                    "hwdec-copy backend disabled after initialization failure; falling back"
                );
                eprintln!(
                    "hwdec-copy backend disabled after initialization failure: {}: {}",
                    backend.name(),
                    error
                );
            }
        }
    }
    if mode == HwDecodeMode::ZeroCopyExperimental {
        tracing::warn!("zero-copy hwdec is a separate experiment; using software decode");
        eprintln!("zero-copy hwdec is a separate experiment; using software decode");
    } else if mode == HwDecodeMode::No {
        tracing::info!("hwdec disabled by configuration; using software decode");
    } else {
        tracing::warn!(
            mode = mode.as_mpv_name(),
            "all hwdec candidates failed; falling back to software decode"
        );
    }
    let mut context = ffmpeg::codec::context::Context::from_parameters(parameters)?;
    configure_software_decoder_threading(&mut context);
    let decoder = context.decoder().video()?;
    Ok((decoder, false))
}

type FrameArrivalNotify = Arc<dyn Fn() + Send + Sync>;

/// decode 済み映像フレームの有界キューと EOF 状態。
struct VideoQueueState {
    frames: VecDeque<TimedYuv420Frame>,
    frame_metadata: std::collections::HashMap<u64, VideoColorMetadata>,
}

impl VideoQueueState {
    fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            frame_metadata: std::collections::HashMap::new(),
        }
    }

    fn clear_and_shrink(&mut self) {
        self.frames.clear();
        self.frame_metadata.clear();
        if self.frames.capacity() > 8 {
            self.frames.shrink_to(8);
        }
    }

    fn take_metadata_for(&mut self, frame_id: u64, dropped: usize) -> Option<VideoColorMetadata> {
        let meta = self.frame_metadata.remove(&frame_id);
        if dropped > 0 && !self.frame_metadata.is_empty() {
            self.frame_metadata
                .retain(|id, _| self.frames.iter().any(|f| f.frame_id() == *id));
        }
        meta
    }
}

pub struct VideoPlaybackShared {
    queue: Mutex<VideoQueueState>,
    queue_space_available: Condvar,
    queue_bytes: AtomicU64,
    queue_capacity_frames: AtomicUsize,
    params: VideoParams,
    eof_reached: AtomicBool,
    dropped_frames: AtomicU64,
    error: Mutex<Option<String>>,
    frame_cache: Mutex<FrameCache>,
    frame_cache_enabled: AtomicBool,
    step_frame: Mutex<Option<TimedYuv420Frame>>,
    last_presented: Mutex<Option<TimedYuv420Frame>>,
    color_metadata: Mutex<VideoColorMetadata>,
    decode_color_metadata: Mutex<VideoColorMetadata>,
    pixel_format: Mutex<&'static str>,
    decode_write: Mutex<u64>,
    transfer_epoch: AtomicU64,
    decode_transfer_epoch: AtomicU64,
    hdr_compute_peak: AtomicBool,
    last_gpu_async_peak_nits: Mutex<Option<(u64, u64, f64)>>,
    frame_arrival_notify: Mutex<Option<FrameArrivalNotify>>,
}

impl VideoPlaybackShared {
    #[cfg(test)]
    fn new(params: VideoParams, color_metadata: VideoColorMetadata) -> Self {
        Self::with_cache_capacity(params, color_metadata, FRAME_CACHE_CAPACITY_BYTES)
    }

    #[cfg(test)]
    pub(crate) fn with_cache_capacity(
        params: VideoParams,
        color_metadata: VideoColorMetadata,
        cache_capacity_bytes: usize,
    ) -> Self {
        Self::with_frame_capacities(
            params,
            color_metadata,
            cache_capacity_bytes,
            VIDEO_QUEUE_CAPACITY_CPU,
        )
    }

    fn with_frame_capacities(
        params: VideoParams,
        color_metadata: VideoColorMetadata,
        cache_capacity_bytes: usize,
        queue_capacity_frames: usize,
    ) -> Self {
        Self {
            queue: Mutex::new(VideoQueueState::new()),
            queue_space_available: Condvar::new(),
            queue_bytes: AtomicU64::new(0),
            queue_capacity_frames: AtomicUsize::new(queue_capacity_frames.max(1)),
            params,
            eof_reached: AtomicBool::new(false),
            dropped_frames: AtomicU64::new(0),
            error: Mutex::new(None),
            frame_cache: Mutex::new(FrameCache::new(cache_capacity_bytes)),
            frame_cache_enabled: AtomicBool::new(true),
            step_frame: Mutex::new(None),
            last_presented: Mutex::new(None),
            color_metadata: Mutex::new(color_metadata),
            decode_color_metadata: Mutex::new(color_metadata),
            pixel_format: Mutex::new("yuv420p"),
            decode_write: Mutex::new(0),
            transfer_epoch: AtomicU64::new(0),
            decode_transfer_epoch: AtomicU64::new(0),
            hdr_compute_peak: AtomicBool::new(false),
            last_gpu_async_peak_nits: Mutex::new(None),
            frame_arrival_notify: Mutex::new(None),
        }
    }

    /// 逆コマ送り用フレームキャッシュへの常時蓄積を有効・無効化する。
    /// 通常再生時は無効にして 16 MiB 相当の未圧縮フレーム常駐を防ぎ、
    /// コマ送り開始時だけオンデマンドで有効化する。
    pub fn set_frame_cache_enabled(&self, enabled: bool) {
        self.frame_cache_enabled.store(enabled, Ordering::Release);
    }

    /// 逆コマ送り用フレームキャッシュを破棄し、内部バッファ容量も解放する。
    pub fn clear_frame_cache(&self) {
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .clear();
    }

    /// 未圧縮映像キューの上限枚数を返す。
    pub fn queue_capacity_frames(&self) -> usize {
        self.queue_capacity_frames.load(Ordering::Acquire).max(1)
    }

    /// 未圧縮映像キューの待機スレッドを起床させる。
    pub fn wake_queue_waiters(&self) {
        self.queue_space_available.notify_all();
    }

    pub fn color_metadata(&self) -> VideoColorMetadata {
        *self
            .color_metadata
            .lock()
            .expect("video color metadata poisoned")
    }

    pub fn ensure_measured_peak_nits(&self, frame: &TimedYuv420Frame) -> Option<f64> {
        if self.hdr_compute_peak() && !frame.frame.is_gpu_zero_copy() {
            let metadata = self.color_metadata();
            return frame
                .measured_peak_nits_or_compute(|| measure_peak_nits(&frame.frame, &metadata));
        }
        frame.measured_peak_nits()
    }

    /// 伝達特性（`HdrTransfer`）が変化するたびに単調増加するエポックを返す。
    pub fn transfer_epoch(&self) -> u64 {
        self.transfer_epoch.load(Ordering::Acquire)
    }

    /// 連続再生中の GPU ゼロコピー非同期ピーク計測値（`display_peak_nits`）を
    /// 現行デコード世代および伝達特性エポックと紐付けて記録する。
    /// フレーム個別キャッシュ（`exact_for_frame` 専用）とは分離して保持し、
    /// `video-params.measured-peak-nits` 参照時のフォールバックのみに使用する。
    pub fn record_gpu_async_peak_nits(
        &self,
        decode_generation: u64,
        transfer_epoch: u64,
        nits: f64,
    ) {
        if !self.hdr_compute_peak() {
            return;
        }
        let Some(_guard) = self.decode_write_guard(decode_generation) else {
            return;
        };
        if !self.color_metadata().is_hdr() || transfer_epoch != self.transfer_epoch() {
            return;
        }
        *self
            .last_gpu_async_peak_nits
            .lock()
            .expect("last gpu async peak nits poisoned") =
            Some((decode_generation, transfer_epoch, nits));
    }

    pub fn measured_peak_nits(&self) -> Option<f64> {
        // step_frame / last_presented は短いロック区間で clone して即解放し、
        // decode_write や color_metadata との逆順ロック（AB-BA デッドロック）を防ぐ。
        let step_frame = self.step_frame.lock().expect("step frame poisoned").clone();
        if let Some(frame) = step_frame {
            return self.ensure_measured_peak_nits(&frame);
        }
        let last_presented = self
            .last_presented
            .lock()
            .expect("last presented poisoned")
            .clone();
        if let Some(frame) = last_presented {
            if let Some(peak) = self.ensure_measured_peak_nits(&frame) {
                return Some(peak);
            }
            if self.hdr_compute_peak()
                && frame.frame.is_gpu_zero_copy()
                && self.color_metadata().is_hdr()
            {
                let current_gen = self.decode_generation();
                let current_epoch = self.transfer_epoch();
                if let Some((recorded_gen, recorded_epoch, nits)) = *self
                    .last_gpu_async_peak_nits
                    .lock()
                    .expect("last gpu async peak nits poisoned")
                {
                    if recorded_gen == current_gen
                        && recorded_epoch == current_epoch
                        && recorded_epoch == frame.transfer_epoch()
                    {
                        return Some(nits);
                    }
                }
            }
            return None;
        }
        None
    }

    pub fn set_hdr_compute_peak(&self, enabled: bool) {
        self.hdr_compute_peak.store(enabled, Ordering::Release);
        if !enabled {
            *self
                .last_gpu_async_peak_nits
                .lock()
                .expect("last gpu async peak nits poisoned") = None;
        }
    }

    pub fn hdr_compute_peak(&self) -> bool {
        self.hdr_compute_peak.load(Ordering::Acquire)
    }

    pub fn set_frame_arrival_notify(&self, callback: Option<FrameArrivalNotify>) {
        *self
            .frame_arrival_notify
            .lock()
            .expect("frame arrival notify poisoned") = callback;
    }

    fn notify_frame_arrival(&self) {
        let callback = self
            .frame_arrival_notify
            .lock()
            .expect("frame arrival notify poisoned")
            .clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    /// 表示対象になったフレームだけ HDR ピークを遅延計測し、clone 間キャッシュへ保存する。
    /// GPU ゼロコピーフレームは CPU 平面が空のため、ここでは計測せず窓描画側の `cs_5_0` 計測へ委ねる。
    fn prepare_display_frame(&self, frame: TimedYuv420Frame) -> TimedYuv420Frame {
        if self.hdr_compute_peak() && !frame.frame.is_gpu_zero_copy() {
            let metadata = self.color_metadata();
            frame.measured_peak_nits_or_compute(|| measure_peak_nits(&frame.frame, &metadata));
        }
        frame
    }

    fn decode_color_metadata(&self) -> VideoColorMetadata {
        *self
            .decode_color_metadata
            .lock()
            .expect("decode video color metadata poisoned")
    }

    fn update_color_metadata(&self, metadata: VideoColorMetadata) {
        let decode_transfer_changed = {
            let mut decode_current = self
                .decode_color_metadata
                .lock()
                .expect("decode video color metadata poisoned");
            let changed = decode_current.transfer != metadata.transfer;
            *decode_current = metadata;
            changed
        };
        let next_epoch = if decode_transfer_changed {
            self.decode_transfer_epoch.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.decode_transfer_epoch.load(Ordering::Acquire)
        };
        self.apply_presented_frame_metadata(metadata, next_epoch);
    }

    fn apply_presented_frame_metadata(&self, metadata: VideoColorMetadata, frame_epoch: u64) {
        let transfer_changed = {
            let mut current = self
                .color_metadata
                .lock()
                .expect("video color metadata poisoned");
            let changed = current.transfer != metadata.transfer;
            *current = metadata;
            changed
        };
        let prev_epoch = self.transfer_epoch.swap(frame_epoch, Ordering::AcqRel);
        if transfer_changed || prev_epoch != frame_epoch {
            *self
                .last_gpu_async_peak_nits
                .lock()
                .expect("last gpu async peak nits poisoned") = None;
        }
    }

    /// デコード先行フレーム用の色メタデータと伝達特性エポックを確定する。
    /// キューに残っている旧区間の表示フレームへ先走りしないよう、ここでは表示側
    /// `color_metadata` / `transfer_epoch` を上書きせず、デコード側状態だけを進める。
    fn assign_decode_frame_metadata_for_generation(
        &self,
        metadata: VideoColorMetadata,
        generation: u64,
    ) -> Option<u64> {
        let _guard = self.decode_write_guard(generation)?;
        let transfer_changed = {
            let mut decode_current = self
                .decode_color_metadata
                .lock()
                .expect("decode video color metadata poisoned");
            let changed = decode_current.transfer != metadata.transfer;
            *decode_current = metadata;
            changed
        };
        let epoch = if transfer_changed {
            self.decode_transfer_epoch.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.decode_transfer_epoch.load(Ordering::Acquire)
        };
        Some(epoch)
    }

    pub(crate) fn decode_generation(&self) -> u64 {
        *self
            .decode_write
            .lock()
            .expect("decode write generation poisoned")
    }

    fn block_decode_generation(&self) {
        *self
            .decode_write
            .lock()
            .expect("decode write generation poisoned") = u64::MAX;
    }

    fn set_decode_generation(&self, generation: u64) {
        *self
            .decode_write
            .lock()
            .expect("decode write generation poisoned") = generation;
    }

    fn decode_write_guard(&self, generation: u64) -> Option<std::sync::MutexGuard<'_, u64>> {
        let guard = self
            .decode_write
            .lock()
            .expect("decode write generation poisoned");
        (*guard == generation).then_some(guard)
    }

    fn update_color_metadata_for_generation(&self, metadata: VideoColorMetadata, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.update_color_metadata(metadata);
    }

    fn cache_only_frame_for_generation(&self, frame: TimedYuv420Frame, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.cache_only_frame(frame);
    }

    fn push_frame_for_generation(&self, frame: TimedYuv420Frame, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.push_frame(frame);
    }

    fn push_frame_with_metadata_for_generation(
        &self,
        frame: TimedYuv420Frame,
        metadata: VideoColorMetadata,
        generation: u64,
    ) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.push_frame_with_metadata(frame, Some(metadata));
    }

    fn set_eof_for_generation(&self, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.set_eof();
    }

    fn set_error_for_generation(&self, error: String, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.set_error(error);
    }

    /// 逆コマ送り用キャッシュから目標時刻以前で最も近いフレームを返す。
    pub fn cache_lookup(&self, target: f64, tolerance: f64) -> Option<TimedYuv420Frame> {
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .lookup(target, tolerance)
            .cloned()
    }

    /// キャッシュ内フレーム数。逆コマ送りの検証と診断に使う。
    pub fn cache_len(&self) -> usize {
        self.frame_cache.lock().expect("frame cache poisoned").len()
    }

    /// キャッシュの総バイト数。メモリ上限の検証と診断に使う。
    pub fn cache_total_bytes(&self) -> usize {
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .total_bytes()
    }

    /// 指定時刻に表示されるフレームを返す。
    /// シーク直後の初回デコードだけ上限付きで待ち、容量 eviction 時は提示済みフレームへ退避する。
    pub fn frame_for_screenshot(&self, position_seconds: f64) -> Option<TimedYuv420Frame> {
        let tolerance = self.params.frame_interval() * 0.5;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(frame) = self.frame_at_position(position_seconds, tolerance) {
                return Some(frame);
            }
            if self.error().is_some() || self.is_eof() || Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn frame_at_position(&self, target: f64, tolerance: f64) -> Option<TimedYuv420Frame> {
        let step_frame = self.step_frame.lock().expect("step frame poisoned").clone();
        if let Some(frame) = step_frame {
            return Some(self.prepare_display_frame(frame));
        }
        let cache_frame = self
            .frame_cache
            .lock()
            .expect("frame cache poisoned")
            .lookup(target, tolerance)
            .cloned();
        let (queue_frame, has_future_frame) = {
            let queue = self.queue.lock().expect("video queue poisoned");
            (
                queue
                    .frames
                    .iter()
                    .filter(|frame| frame.pts_seconds <= target + tolerance)
                    .max_by(|a, b| {
                        a.pts_seconds
                            .partial_cmp(&b.pts_seconds)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .cloned(),
                queue
                    .frames
                    .iter()
                    .any(|frame| frame.pts_seconds > target + tolerance),
            )
        };
        let candidate = match (cache_frame, queue_frame) {
            (Some(cache), Some(queue)) => {
                if cache.pts_seconds >= queue.pts_seconds {
                    Some(cache)
                } else {
                    Some(queue)
                }
            }
            (Some(frame), None) | (None, Some(frame)) => Some(frame),
            (None, None) => None,
        };
        if let Some(frame) = candidate {
            let reached = (frame.pts_seconds - target).abs() <= tolerance
                || self.is_eof()
                || has_future_frame;
            if reached {
                return Some(self.prepare_display_frame(frame));
            }
        }
        let last_presented = self
            .last_presented
            .lock()
            .expect("last presented poisoned")
            .clone();
        last_presented.map(|frame| self.prepare_display_frame(frame))
    }

    /// コマ送りで提示するフレームを差し込む。次の take_due_frame で最優先される。
    pub fn present_step_frame(&self, frame: TimedYuv420Frame) {
        *self.pixel_format.lock().expect("pixel format poisoned") = frame.frame.pixel_format_name();
        *self.step_frame.lock().expect("step frame poisoned") = Some(frame);
        self.notify_frame_arrival();
    }

    pub fn has_step_frame(&self) -> bool {
        self.step_frame
            .lock()
            .expect("step frame poisoned")
            .is_some()
    }

    /// 現在画面へ提示中（または差し込み済み `step_frame`）のフレーム PTS を返す。
    /// 複数ロックを同時に保持しないリーフロック規律を守る。
    pub fn presented_pts_seconds(&self) -> Option<f64> {
        if let Some(pts) = self
            .step_frame
            .lock()
            .expect("step frame poisoned")
            .as_ref()
            .map(|frame| frame.pts_seconds)
        {
            return Some(pts);
        }
        self.last_presented
            .lock()
            .expect("last presented poisoned")
            .as_ref()
            .map(|frame| frame.pts_seconds)
    }

    /// `target + tolerance` 以下で最も現在位置に近いフレーム PTS を返す。
    /// `frame_cache` が無効な通常再生中でも `step_frame`・`queue`・`last_presented` から
    /// 表示中フレームの PTS を取得できる。
    pub fn latest_pts_at_or_before(&self, target: f64, tolerance: f64) -> Option<f64> {
        let limit = target + tolerance;
        let mut best: Option<f64> = None;
        let mut consider = |pts: f64| {
            if pts <= limit && best.is_none_or(|current| pts > current) {
                best = Some(pts);
            }
        };
        if let Some(frame) = self
            .step_frame
            .lock()
            .expect("step frame poisoned")
            .as_ref()
        {
            consider(frame.pts_seconds);
        }
        if let Some(frame) = self
            .frame_cache
            .lock()
            .expect("frame cache poisoned")
            .lookup(target, tolerance)
        {
            consider(frame.pts_seconds);
        }
        {
            let queue = self.queue.lock().expect("video queue poisoned");
            for frame in queue.frames.iter() {
                consider(frame.pts_seconds);
            }
        }
        if let Some(frame) = self
            .last_presented
            .lock()
            .expect("last presented poisoned")
            .as_ref()
        {
            consider(frame.pts_seconds);
        }
        best
    }

    pub fn front_pts_seconds(&self) -> Option<f64> {
        self.queue
            .lock()
            .expect("video queue poisoned")
            .frames
            .front()
            .map(|frame| frame.pts_seconds)
    }

    fn release_queue_bytes(&self, bytes: usize) {
        self.queue_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                Some(used.saturating_sub(bytes as u64))
            })
            .ok();
    }

    #[allow(dead_code)]
    fn queue_bytes(&self) -> usize {
        usize::try_from(self.queue_bytes.load(Ordering::Acquire)).unwrap_or(usize::MAX)
    }

    pub fn params(&self) -> VideoParams {
        self.params
    }

    pub fn queue_len(&self) -> usize {
        self.queue
            .lock()
            .expect("video queue poisoned")
            .frames
            .len()
    }

    pub fn is_eof(&self) -> bool {
        self.eof_reached.load(Ordering::Acquire)
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Acquire)
    }

    pub fn pixel_format(&self) -> &'static str {
        *self.pixel_format.lock().expect("pixel format poisoned")
    }

    fn set_pixel_format(&self, pixel_format: &'static str) {
        *self.pixel_format.lock().expect("pixel format poisoned") = pixel_format;
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().expect("video error poisoned").clone()
    }

    /// 非表示窓では redraw が走らないため、保留されたコマ送り枠と
    /// 期限到来した通常キューを続けて消費し、復帰時へ残す最新表示だけを返す。
    pub fn take_latest_due_frame(&self, master_seconds: f64) -> Option<TimedYuv420Frame> {
        let first = self.take_due_frame(master_seconds)?;
        Some(self.take_due_frame(master_seconds).unwrap_or(first))
    }

    /// 音声マスタークロックに追いついた最新フレームを取り出す。
    /// 表示できなかった古いフレーム数を dropped_frames へ加算する。
    /// コマ送りで差し込まれたフレームはマスタークロックより優先される。
    pub fn take_due_frame(&self, master_seconds: f64) -> Option<TimedYuv420Frame> {
        let step_frame = self.step_frame.lock().expect("step frame poisoned").take();
        if let Some(frame) = step_frame {
            let frame = self.prepare_display_frame(frame);
            *self.last_presented.lock().expect("last presented poisoned") = Some(frame.clone());
            return Some(frame);
        }
        let (selection, popped_meta) = {
            let mut queue = self.queue.lock().expect("video queue poisoned");
            let selection = select_due_frame(
                &mut queue.frames,
                master_seconds,
                self.params.frame_interval(),
            )?;
            let meta = queue
                .take_metadata_for(selection.frame.frame_id(), selection.dropped_before_present);
            (selection, meta)
        };
        if selection.dropped_before_present > 0 {
            self.dropped_frames
                .fetch_add(selection.dropped_before_present as u64, Ordering::AcqRel);
        }
        let frame_bytes = selection.frame.frame.plane_bytes();
        self.release_queue_bytes(frame_bytes * (selection.dropped_before_present + 1));
        self.queue_space_available.notify_all();
        if let Some(meta) = popped_meta {
            self.apply_presented_frame_metadata(meta, selection.frame.transfer_epoch());
        }
        let frame = self.prepare_display_frame(selection.frame);
        *self.last_presented.lock().expect("last presented poisoned") = Some(frame.clone());
        Some(frame)
    }

    pub fn cache_capacity_bytes(&self) -> usize {
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .capacity_bytes()
    }

    /// 前進コマ送り用に、既にデコード済みの次フレームを queue から取り出す。
    /// 取得できた場合は demux/decoder へ一切制御を送らない。
    pub fn take_forward_step_frame(&self, target_seconds: f64) -> Option<TimedYuv420Frame> {
        let (selection, popped_meta) = {
            let mut queue = self.queue.lock().expect("video queue poisoned");
            let selection = select_forward_step_frame(
                &mut queue.frames,
                target_seconds,
                self.params.frame_interval(),
            );
            let meta = selection.as_ref().and_then(|sel| {
                queue.take_metadata_for(sel.frame.frame_id(), sel.dropped_before_present)
            });
            (selection, meta)
        };
        if let Some(selection) = &selection {
            let frame_bytes = selection.frame.frame.plane_bytes();
            self.release_queue_bytes(frame_bytes * (selection.dropped_before_present + 1));
            self.queue_space_available.notify_all();
            if let Some(meta) = popped_meta {
                self.apply_presented_frame_metadata(meta, selection.frame.transfer_epoch());
            }
        }
        selection.map(|selection| selection.frame)
    }

    /// 表示キューを通さずキャッシュへだけ積む。シーク目標より前の
    /// GOP 先行フレームを逆コマ送り用に保持するために使う。
    pub fn cache_only_frame(&self, frame: TimedYuv420Frame) {
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .push(frame);
    }

    /// 表示キューと step フレームだけをクリアし、フレームキャッシュは保持する。
    /// コマ送りのパイプライン再整列用。通常のシークでは使わない。
    pub fn clear_queue_keep_cache(&self) {
        {
            let mut queue = self.queue.lock().expect("video queue poisoned");
            queue.clear_and_shrink();
        }
        self.queue_bytes.store(0, Ordering::Release);
        self.queue_space_available.notify_all();
        *self.step_frame.lock().expect("step frame poisoned") = None;
        *self.last_presented.lock().expect("last presented poisoned") = None;
        *self
            .last_gpu_async_peak_nits
            .lock()
            .expect("last gpu async peak nits poisoned") = None;
        let presented_meta = self.color_metadata();
        *self
            .decode_color_metadata
            .lock()
            .expect("decode video color metadata poisoned") = presented_meta;
        self.decode_transfer_epoch
            .store(self.transfer_epoch(), Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);
        *self.error.lock().expect("video error poisoned") = None;
    }

    #[cfg(test)]
    pub(crate) fn push_test_frame_for_pacing(&self, frame: TimedYuv420Frame) {
        self.push_frame(frame);
    }

    fn push_frame(&self, frame: TimedYuv420Frame) {
        self.push_frame_with_metadata(frame, None);
    }

    fn push_frame_with_metadata(
        &self,
        frame: TimedYuv420Frame,
        metadata: Option<VideoColorMetadata>,
    ) {
        self.set_pixel_format(frame.frame.pixel_format_name());
        self.queue_bytes
            .fetch_add(frame.frame.plane_bytes() as u64, Ordering::AcqRel);
        if self.frame_cache_enabled.load(Ordering::Acquire) {
            self.frame_cache
                .lock()
                .expect("frame cache poisoned")
                .push(frame.clone());
        }
        let frame_id = frame.frame_id();
        let frame_epoch = frame.transfer_epoch();
        let woke_empty_queue = {
            let mut queue = self.queue.lock().expect("video queue poisoned");
            let was_empty = queue.frames.is_empty();
            if let Some(meta) = metadata {
                queue.frame_metadata.insert(frame_id, meta);
            }
            queue.frames.push_back(frame);
            was_empty
        };
        if woke_empty_queue {
            if let Some(meta) = metadata {
                let not_presented_yet = self
                    .last_presented
                    .lock()
                    .expect("last presented poisoned")
                    .is_none();
                if not_presented_yet {
                    self.apply_presented_frame_metadata(meta, frame_epoch);
                }
            }
            self.notify_frame_arrival();
        }
    }

    fn clear(&self) {
        {
            let mut queue = self.queue.lock().expect("video queue poisoned");
            queue.clear_and_shrink();
        }
        self.queue_bytes.store(0, Ordering::Release);
        self.queue_space_available.notify_all();
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .clear();
        *self.step_frame.lock().expect("step frame poisoned") = None;
        *self.last_presented.lock().expect("last presented poisoned") = None;
        *self
            .last_gpu_async_peak_nits
            .lock()
            .expect("last gpu async peak nits poisoned") = None;
        let presented_meta = self.color_metadata();
        *self
            .decode_color_metadata
            .lock()
            .expect("decode video color metadata poisoned") = presented_meta;
        self.decode_transfer_epoch
            .store(self.transfer_epoch(), Ordering::Release);
        self.eof_reached.store(false, Ordering::Release);
        *self.error.lock().expect("video error poisoned") = None;
    }

    fn set_eof(&self) {
        self.eof_reached.store(true, Ordering::Release);
    }

    fn set_error(&self, error: String) {
        *self.error.lock().expect("video error poisoned") = Some(error);
    }
}

struct DecodeTask {
    cancel: Arc<AtomicBool>,
    join: JoinHandle<()>,
    finished: mpsc::Receiver<()>,
    hardware_copy: bool,
}

struct FinishNotifier(mpsc::SyncSender<()>);

impl Drop for FinishNotifier {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

struct PreparedVideoDecoder {
    decoder: ffmpeg::decoder::Video,
    hardware_copy: bool,
    hwdec_mode: HwDecodeMode,
    #[cfg(windows)]
    zero_copy: Option<D3d11ZeroCopyState>,
    parameters: ffmpeg::codec::Parameters,
    time_base: ffmpeg::Rational,
    pts_origin_seconds: f64,
}

// decoder は生成スレッドから worker へ一度だけ移し、以後は worker だけが触れる。
unsafe impl Send for PreparedVideoDecoder {}

/// シークに対応する映像 decode スレッドのハンドル。
/// Phase 2 ではシーク時に decode を停止し、目標位置から decode を再開する。
pub struct VideoPlaybackHandle {
    demuxer: Arc<SharedPacketDemuxer>,
    packet_stream: Arc<DemuxPacketStream>,
    shared: Arc<VideoPlaybackShared>,
    task: Mutex<Option<DecodeTask>>,
    operation: Mutex<()>,
    stopped: AtomicBool,
    hardware_copy: bool,
}

impl VideoPlaybackHandle {
    pub fn start(path: &Path, start_seconds: f64) -> Result<Self, YtbError> {
        Self::start_input(MediaInput::local(path), start_seconds, HwDecodeMode::No)
    }

    pub fn start_input(
        input: MediaInput,
        start_seconds: f64,
        hwdec: HwDecodeMode,
    ) -> Result<Self, YtbError> {
        Self::start_input_with_cancel(input, start_seconds, None, hwdec)
    }

    pub fn start_input_with_cancel(
        input: MediaInput,
        start_seconds: f64,
        cancel: Option<Arc<AtomicBool>>,
        hwdec: HwDecodeMode,
    ) -> Result<Self, YtbError> {
        Self::start_input_with_cancel_and_cache_capacity(
            input,
            start_seconds,
            cancel,
            hwdec,
            FRAME_CACHE_CAPACITY_BYTES,
        )
    }

    pub fn start_input_with_cancel_and_cache_capacity(
        input: MediaInput,
        start_seconds: f64,
        cancel: Option<Arc<AtomicBool>>,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
    ) -> Result<Self, YtbError> {
        Self::start_input_with_cancel_and_capacities(
            input,
            start_seconds,
            cancel,
            hwdec,
            cache_capacity_bytes,
            DEFAULT_DEMUXER_MAX_BYTES,
        )
    }

    pub fn start_input_with_cancel_and_capacities(
        input: MediaInput,
        start_seconds: f64,
        cancel: Option<Arc<AtomicBool>>,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
    ) -> Result<Self, YtbError> {
        let opened = SharedPacketDemuxer::open_with_selection(
            input,
            cancel,
            forward_capacity_bytes,
            true,
            false,
        )?;
        let stream = opened.video.ok_or(ffmpeg::Error::StreamNotFound)?;
        if start_seconds > 0.0 {
            opened.demuxer.seek(start_seconds)?;
        }
        Self::start_shared(
            opened.demuxer,
            stream,
            start_seconds,
            hwdec,
            cache_capacity_bytes,
            forward_capacity_bytes,
            None,
        )
    }

    /// 既存 demuxer の映像ストリームへ decoder worker を接続する。
    /// Input は demuxer が一本だけ保持し、seek でも破棄しない。
    pub fn start_shared(
        demuxer: Arc<SharedPacketDemuxer>,
        stream: DemuxStreamInfo,
        start_seconds: f64,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
        pts_origin_seconds: Option<f64>,
    ) -> Result<Self, YtbError> {
        #[cfg(windows)]
        {
            Self::start_shared_with_d3d11(
                demuxer,
                stream,
                start_seconds,
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                pts_origin_seconds,
                None,
            )
        }
        #[cfg(not(windows))]
        {
            Self::start_shared_inner(
                demuxer,
                stream,
                start_seconds,
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                pts_origin_seconds,
            )
        }
    }

    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    pub fn start_shared_with_d3d11(
        demuxer: Arc<SharedPacketDemuxer>,
        stream: DemuxStreamInfo,
        start_seconds: f64,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
        pts_origin_seconds: Option<f64>,
        shared_d3d11: Option<D3d11SharedDeviceContext>,
    ) -> Result<Self, YtbError> {
        let packet_stream = demuxer
            .video_stream()
            .ok_or(ffmpeg::Error::StreamNotFound)?;
        let mut zero_copy_state = None;
        let (decoder, hardware_copy) = if hwdec.prefers_d3d11_zero_copy() {
            if let Some(d3d11) = shared_d3d11.filter(|ctx| ctx.supports_zero_copy()) {
                match open_d3d11_zero_copy_decoder(stream.parameters.clone(), &d3d11) {
                    Ok(decoder) => {
                        tracing::info!("d3d11va single-device zero-copy backend enabled");
                        zero_copy_state = Some(D3d11ZeroCopyState::new(d3d11));
                        (decoder, true)
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "d3d11va zero-copy init failed; falling back to hwdec-copy/software"
                        );
                        open_video_decoder(stream.parameters.clone(), hwdec)?
                    }
                }
            } else {
                open_video_decoder(stream.parameters.clone(), hwdec)?
            }
        } else {
            open_video_decoder(stream.parameters.clone(), hwdec)?
        };
        let fps = resolve_video_fps(
            stream.avg_frame_rate,
            stream.frame_rate,
            stream.time_base,
            stream.fps_hint,
        );
        let (sar_num, sar_den) = stream.sample_aspect_ratio;
        let params = VideoParams {
            width: decoder.width(),
            height: decoder.height(),
            fps,
            sar_num,
            sar_den,
        };
        let color_metadata = color_metadata_from_decoder(&decoder);
        let initial_pixel_format = yuv420_output_format(decoder.format()).pixel_format_name();
        let queue_capacity = if zero_copy_state.is_some() {
            VIDEO_QUEUE_CAPACITY_ZERO_COPY
        } else {
            cpu_video_queue_capacity(params)
        };
        let prepared = PreparedVideoDecoder {
            decoder,
            hardware_copy,
            hwdec_mode: hwdec,
            zero_copy: zero_copy_state,
            parameters: stream.parameters.clone(),
            time_base: stream.time_base,
            pts_origin_seconds: pts_origin_seconds.unwrap_or_else(|| demuxer.origin_seconds()),
        };
        let _ = forward_capacity_bytes;
        let shared = Arc::new(VideoPlaybackShared::with_frame_capacities(
            params,
            color_metadata,
            cache_capacity_bytes,
            queue_capacity,
        ));
        shared.set_pixel_format(initial_pixel_format);
        // ゼロコピー有効時はデコーダ起動前から逆コマ送りキャッシュを無効化し、
        // 起動直後の先頭フレーム群が CPU 転記経路へ迂回する競合窓を防ぐ。
        if prepared.zero_copy.is_some() {
            shared.set_frame_cache_enabled(false);
        }
        let handle = Self {
            demuxer,
            packet_stream,
            shared,
            task: Mutex::new(None),
            operation: Mutex::new(()),
            stopped: AtomicBool::new(false),
            hardware_copy,
        };
        handle.spawn_decoder(prepared, start_seconds);
        Ok(handle)
    }

    #[cfg(not(windows))]
    #[allow(clippy::too_many_arguments)]
    fn start_shared_inner(
        demuxer: Arc<SharedPacketDemuxer>,
        stream: DemuxStreamInfo,
        start_seconds: f64,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
        pts_origin_seconds: Option<f64>,
    ) -> Result<Self, YtbError> {
        let packet_stream = demuxer
            .video_stream()
            .ok_or(ffmpeg::Error::StreamNotFound)?;
        let (decoder, hardware_copy) = open_video_decoder(stream.parameters.clone(), hwdec)?;
        let fps = resolve_video_fps(
            stream.avg_frame_rate,
            stream.frame_rate,
            stream.time_base,
            stream.fps_hint,
        );
        let (sar_num, sar_den) = stream.sample_aspect_ratio;
        let params = VideoParams {
            width: decoder.width(),
            height: decoder.height(),
            fps,
            sar_num,
            sar_den,
        };
        let color_metadata = color_metadata_from_decoder(&decoder);
        let initial_pixel_format = yuv420_output_format(decoder.format()).pixel_format_name();
        let prepared = PreparedVideoDecoder {
            decoder,
            hardware_copy,
            hwdec_mode: hwdec,
            parameters: stream.parameters.clone(),
            time_base: stream.time_base,
            pts_origin_seconds: pts_origin_seconds.unwrap_or_else(|| demuxer.origin_seconds()),
        };
        let _ = forward_capacity_bytes;
        let shared = Arc::new(VideoPlaybackShared::with_frame_capacities(
            params,
            color_metadata,
            cache_capacity_bytes,
            cpu_video_queue_capacity(params),
        ));
        shared.set_pixel_format(initial_pixel_format);
        let handle = Self {
            demuxer,
            packet_stream,
            shared,
            task: Mutex::new(None),
            operation: Mutex::new(()),
            stopped: AtomicBool::new(false),
            hardware_copy,
        };
        handle.spawn_decoder(prepared, start_seconds);
        Ok(handle)
    }

    pub fn shared(&self) -> Arc<VideoPlaybackShared> {
        Arc::clone(&self.shared)
    }

    pub(crate) fn demuxer_ptr(&self) -> *const SharedPacketDemuxer {
        Arc::as_ptr(&self.demuxer)
    }

    pub fn seek(&self, seconds: f64) {
        self.seek_with_cache_mode(seconds, false);
    }

    /// コマ送り用のパイプライン再整列。同一動画・同一接続なので
    /// フレームキャッシュを保持したまま demux 位置だけ巻き戻す。
    pub fn seek_keep_cache(&self, seconds: f64) {
        self.seek_with_cache_mode(seconds, true);
    }

    fn seek_with_cache_mode(&self, seconds: f64, keep_cache: bool) {
        let _operation = self.operation.lock().expect("video operation poisoned");
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        self.shared.block_decode_generation();
        if keep_cache {
            self.shared.clear_queue_keep_cache();
        } else {
            self.shared.clear();
        }
        match self.demuxer.seek_with_cache_mode(seconds, keep_cache) {
            Ok(generation) => self.shared.set_decode_generation(generation),
            Err(error) => self.shared.set_error(error.to_string()),
        }
    }

    /// ブロッキング `join()` を行わずにデコード・デマクサへ停止シグナルだけを送出する。
    pub fn request_stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.shared.block_decode_generation();
        if let Some(task) = self.task.lock().expect("video task poisoned").as_ref() {
            task.cancel.store(true, Ordering::Release);
        }
        self.shared.wake_queue_waiters();
        self.packet_stream.close();
        self.demuxer.request_stop();
    }

    pub fn stop(&self) {
        let _operation = self.operation.lock().expect("video operation poisoned");
        self.stopped.store(true, Ordering::Release);
        self.stop_task();
    }

    fn spawn_decoder(&self, prepared: PreparedVideoDecoder, start_seconds: f64) {
        let cancel = Arc::new(AtomicBool::new(false));
        let generation = self.shared.decode_generation();
        let (finish_sender, finished) = mpsc::sync_channel(1);
        let join = thread::spawn({
            let shared = Arc::clone(&self.shared);
            let cancel = Arc::clone(&cancel);
            let packet_stream = Arc::clone(&self.packet_stream);
            move || {
                let _finish_notifier = FinishNotifier(finish_sender);
                run_video_decoder(
                    prepared,
                    start_seconds,
                    packet_stream,
                    shared,
                    cancel,
                    generation,
                )
            }
        });
        *self.task.lock().expect("video task poisoned") = Some(DecodeTask {
            cancel,
            join,
            finished,
            hardware_copy: self.hardware_copy,
        });
    }

    fn stop_task(&self) {
        let task = self.task.lock().expect("video task poisoned").take();
        if let Some(task) = task {
            self.shared.block_decode_generation();
            task.cancel.store(true, Ordering::Release);
            self.shared.wake_queue_waiters();
            self.packet_stream.close();
            join_decode_task(task);
        }
    }
}

impl Drop for VideoPlaybackHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn join_decode_task(task: DecodeTask) {
    let timeout = if task.hardware_copy {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(5)
    };
    join_decode_task_with_timeout(task, timeout);
}

fn join_decode_task_with_timeout(task: DecodeTask, timeout: Duration) {
    if task.finished.recv_timeout(timeout).is_ok() {
        let _ = task.join.join();
    } else {
        eprintln!(
            "video decoder thread did not stop within {:?}; detaching worker thread",
            timeout
        );
    }
}

fn run_video_decoder(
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
    };
    let mut scaler_state: Option<(Pixel, u32, u32, ffmpeg::software::scaling::Context)> = None;
    let plane_pool = Arc::new(PlaneBufferPool::new());
    let mut hw_transfer_frame = Video::empty();
    let mut seek_edge = SeekEdgeFrame::default();
    let mut hardware_output_started = false;
    // HW decoder が初期化には成功しても最初の packet で decode 不可を返す環境では、
    // 既読 packet を software decoder へ replay しないと映像先頭の keyframe を失う。
    // 最初の HW 出力が得られるまでの短期間だけ保持し、8 MiB で複製メモリを抑える。
    let mut pending_hardware_packets = VecDeque::new();
    let mut pending_hardware_bytes = 0usize;
    let mut generation = initial_generation;
    let mut decoder_eof = false;
    let mut cache_leading_frames = false;
    let mut reconnect_discard_before_seconds = None;
    loop {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let Some(event) = packet_stream.pop() else {
            return;
        };
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let result = match event {
            DemuxEvent::Packet(packet) => {
                if decoder_eof {
                    continue;
                }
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
                let decode_result = prepared
                    .decoder
                    .send_packet(&packet)
                    .map_err(YtbError::from)
                    .and_then(|()| {
                        drain_video_frames(
                            &mut prepared.decoder,
                            &timeline,
                            &shared,
                            &cancel,
                            &mut scaler_state,
                            &plane_pool,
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
                if hardware_output_started {
                    pending_hardware_packets.clear();
                    pending_hardware_bytes = 0;
                }
                decode_result
            }
            DemuxEvent::Seek {
                target_seconds,
                generation: next_generation,
                cache_leading_frames: next_cache_leading_frames,
            } => {
                prepared.decoder.flush();
                timeline.start_seconds = target_seconds;
                seek_edge = SeekEdgeFrame::default();
                generation = next_generation;
                {
                    let mut write = shared
                        .decode_write
                        .lock()
                        .expect("video decode generation poisoned");
                    if *write != u64::MAX && next_generation > *write {
                        *write = next_generation;
                    }
                }
                decoder_eof = false;
                cache_leading_frames = next_cache_leading_frames;
                reconnect_discard_before_seconds = None;
                pending_hardware_packets.clear();
                pending_hardware_bytes = 0;
                Ok(())
            }
            DemuxEvent::Reconnect {
                discard_before_seconds,
            } => {
                prepared.decoder.flush();
                decoder_eof = false;
                reconnect_discard_before_seconds = Some(discard_before_seconds);
                pending_hardware_packets.clear();
                pending_hardware_bytes = 0;
                Ok(())
            }
            DemuxEvent::Eof => {
                if decoder_eof {
                    Ok(())
                } else {
                    decoder_eof = true;
                    prepared
                        .decoder
                        .send_eof()
                        .map_err(YtbError::from)
                        .and_then(|()| {
                            drain_video_frames(
                                &mut prepared.decoder,
                                &timeline,
                                &shared,
                                &cancel,
                                &mut scaler_state,
                                &plane_pool,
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
                        .and_then(|()| {
                            if !cancel.load(Ordering::Acquire) {
                                if !seek_edge.pushed_any {
                                    if let Some(raw) = seek_edge.latest_skipped_raw.take() {
                                        if wait_for_queue_space(&shared, &cancel) {
                                            let decoder_sar =
                                                (shared.params().sar_num, shared.params().sar_den);
                                            if let Some(yuv) = convert_decoded_video_frame(
                                                raw.decoded,
                                                decoder_sar,
                                                &shared,
                                                &cancel,
                                                &mut scaler_state,
                                                &plane_pool,
                                                &mut hw_transfer_frame,
                                                #[cfg(windows)]
                                                &mut prepared.zero_copy,
                                                false,
                                            )? {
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
        if let Err(mut error) = result {
            while !cancel.load(Ordering::Acquire) {
                if !prepared.hardware_copy || hardware_output_started {
                    shared.set_error_for_generation(error.to_string(), generation);
                    break;
                }
                #[cfg(windows)]
                let was_zero_copy = prepared.zero_copy.take().is_some();
                #[cfg(not(windows))]
                let was_zero_copy = false;
                let next_mode = if was_zero_copy {
                    shared
                        .queue_capacity_frames
                        .store(cpu_video_queue_capacity(shared.params()), Ordering::Release);
                    shared.wake_queue_waiters();
                    tracing::warn!(
                        error = %error,
                        "d3d11va zero-copy failed before first output; retrying with hwdec-copy/software"
                    );
                    prepared.hwdec_mode
                } else {
                    tracing::warn!(
                        error = %error,
                        "hwdec-copy decode failed before first output; retrying with software decoder"
                    );
                    eprintln!(
                        "hwdec-copy decode failed before first output; retrying with software decoder: {}",
                        error
                    );
                    HwDecodeMode::No
                };
                match open_video_decoder(prepared.parameters.clone(), next_mode) {
                    Ok((decoder, hardware_copy)) => {
                        prepared.decoder = decoder;
                        prepared.hardware_copy = hardware_copy;
                        scaler_state = None;
                        hardware_output_started = false;
                        // hwdec-copy がさらに失敗した場合に software へ再リプレイできるよう、
                        // hardware_copy=true の間は pending_hardware_packets を保持して参照再生する。
                        let mut replay_failed: Option<YtbError> = None;
                        for (packet, _) in &pending_hardware_packets {
                            if cancel.load(Ordering::Acquire) {
                                break;
                            }
                            let replay_result = prepared
                                .decoder
                                .send_packet(packet)
                                .map_err(YtbError::from)
                                .and_then(|()| {
                                    drain_video_frames(
                                        &mut prepared.decoder,
                                        &timeline,
                                        &shared,
                                        &cancel,
                                        &mut scaler_state,
                                        &plane_pool,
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
                            if let Err(replay_error) = replay_result {
                                replay_failed = Some(replay_error);
                                break;
                            }
                        }
                        if let Some(replay_error) = replay_failed {
                            error = replay_error;
                            continue;
                        }
                        if !prepared.hardware_copy || hardware_output_started {
                            pending_hardware_packets.clear();
                            pending_hardware_bytes = 0;
                        }
                        if decoder_eof {
                            let eof_result = prepared
                                .decoder
                                .send_eof()
                                .map_err(YtbError::from)
                                .and_then(|()| {
                                    drain_video_frames(
                                        &mut prepared.decoder,
                                        &timeline,
                                        &shared,
                                        &cancel,
                                        &mut scaler_state,
                                        &plane_pool,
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
                                Ok(()) => {
                                    shared.set_eof_for_generation(generation);
                                    break;
                                }
                                Err(eof_error) => {
                                    error = eof_error;
                                    continue;
                                }
                            }
                        }
                        break;
                    }
                    Err(fallback_error) => {
                        if next_mode != HwDecodeMode::No {
                            prepared.hardware_copy = true;
                            error = fallback_error;
                            continue;
                        }
                        shared.set_error_for_generation(fallback_error.to_string(), generation);
                        break;
                    }
                }
            }
        }
    }
}

struct SkippedRawFrame {
    pts_seconds: f64,
    metadata: VideoColorMetadata,
    decoded: Video,
}

#[derive(Default)]
struct SeekEdgeFrame {
    latest_skipped: Option<TimedYuv420Frame>,
    latest_skipped_raw: Option<SkippedRawFrame>,
    pushed_any: bool,
}

#[allow(clippy::too_many_arguments)]
fn convert_decoded_video_frame(
    decoded: Video,
    decoder_sar: (u32, u32),
    shared: &VideoPlaybackShared,
    cancel: &AtomicBool,
    scaler_state: &mut Option<(Pixel, u32, u32, ffmpeg::software::scaling::Context)>,
    plane_pool: &Arc<PlaneBufferPool>,
    hw_transfer_frame: &mut Video,
    #[cfg(windows)] zero_copy: &mut Option<D3d11ZeroCopyState>,
    force_cpu: bool,
) -> Result<Option<Yuv420Frame>, YtbError> {
    let use_zero_copy = {
        #[cfg(windows)]
        {
            !force_cpu
                && zero_copy.is_some()
                && decoded.format() == Pixel::D3D11
                && !shared.frame_cache_enabled.load(Ordering::Acquire)
        }
        #[cfg(not(windows))]
        {
            let _ = (shared, force_cpu);
            false
        }
    };
    if use_zero_copy {
        #[cfg(windows)]
        {
            let zc = zero_copy.as_mut().expect("zero_copy checked above");
            zc.build_gpu_frame(decoded, decoder_sar, cancel)
        }
        #[cfg(not(windows))]
        {
            unreachable!()
        }
    } else {
        let decoded_ref: &Video = if is_hardware_frame_format(decoded.format()) {
            transfer_hardware_frame_reused(&decoded, hw_transfer_frame)?;
            hw_transfer_frame
        } else {
            &decoded
        };
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        convert_frame_to_yuv420(decoded_ref, scaler_state, decoder_sar, Some(plane_pool)).map(Some)
    }
}

struct VideoDecodeTimeline {
    time_base: ffmpeg::Rational,
    pts_origin_seconds: f64,
    start_seconds: f64,
}

fn is_hardware_frame_format(format: Pixel) -> bool {
    matches!(
        format,
        Pixel::D3D11 | Pixel::CUDA | Pixel::VULKAN | Pixel::D3D11VA_VLD | Pixel::VAAPI
    )
}

/// HW デコードフレームを既存の転記先 `Video` バッファへ再利用転送する。
/// 寸法やフォーマットが一致する定常フレームでは `av_frame_get_buffer`（大規模 `VirtualAlloc`）
/// を回避し、不一致時または初回のみ `av_frame_unref` 後に再確保する。
fn transfer_hardware_frame_reused(frame: &Video, dst: &mut Video) -> Result<(), YtbError> {
    unsafe {
        let dst_ptr = dst.as_mut_ptr();
        let src_ptr = frame.as_ptr();
        let has_buffer = !(*dst_ptr).buf[0].is_null();
        let dimensions_match =
            (*dst_ptr).width == (*src_ptr).width && (*dst_ptr).height == (*src_ptr).height;
        if has_buffer && (!dimensions_match || ffmpeg::ffi::av_frame_is_writable(dst_ptr) == 0) {
            ffmpeg::ffi::av_frame_unref(dst_ptr);
        }
        let mut result = ffmpeg::ffi::av_hwframe_transfer_data(dst_ptr, src_ptr, 0);
        if result < 0 && has_buffer {
            // sw_format 変化等で既存バッファへ転記できなかった場合は解放して 1 回だけ再試行する。
            ffmpeg::ffi::av_frame_unref(dst_ptr);
            result = ffmpeg::ffi::av_hwframe_transfer_data(dst_ptr, src_ptr, 0);
        }
        if result < 0 {
            return Err(ffmpeg::Error::from(result).into());
        }
        // av_frame_copy_props は既存 side_data を置換せず追記するため、再利用 dst では呼ばない。
        // 変換に必要なスカラー属性のみ転写元からコピーし、付随データの蓄積を防止する。
        copy_reused_transfer_scalar_props(dst_ptr, src_ptr);
    }
    Ok(())
}

unsafe fn copy_reused_transfer_scalar_props(
    dst_ptr: *mut ffmpeg::ffi::AVFrame,
    src_ptr: *const ffmpeg::ffi::AVFrame,
) {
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

fn record_skipped_seek_frame(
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

#[allow(clippy::too_many_arguments)]
fn drain_video_frames(
    decoder: &mut ffmpeg::decoder::Video,
    timeline: &VideoDecodeTimeline,
    shared: &Arc<VideoPlaybackShared>,
    cancel: &Arc<AtomicBool>,
    scaler_state: &mut Option<(Pixel, u32, u32, ffmpeg::software::scaling::Context)>,
    plane_pool: &Arc<PlaneBufferPool>,
    hw_transfer_frame: &mut Video,
    #[cfg(windows)] zero_copy: &mut Option<D3d11ZeroCopyState>,
    seek_edge: &mut SeekEdgeFrame,
    cache_leading_frames: bool,
    generation: u64,
    reconnect_discard_before_seconds: Option<f64>,
    hardware_output_started: &mut bool,
) -> Result<(), YtbError> {
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut decoded = Video::empty();
        match decoder.receive_frame(&mut decoded) {
            Ok(()) => {
                let pts_seconds = decoded.timestamp().or_else(|| decoded.pts()).map(|pts| {
                    normalized_pts_seconds(pts, timeline.time_base, timeline.pts_origin_seconds)
                });
                let Some(pts_seconds) = pts_seconds else {
                    continue;
                };
                if reconnect_discard_before_seconds
                    .is_some_and(|threshold| pts_seconds <= threshold)
                {
                    continue;
                }
                let prior_metadata = shared.decode_color_metadata();
                let mut frame_metadata = color_metadata_from_frame(&decoded, prior_metadata);
                let (mastering, max_cll, max_fall) = frame_hdr_side_data(&decoded);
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
                        record_skipped_seek_frame(
                            shared,
                            seek_edge,
                            prior_metadata,
                            frame_metadata,
                            pts_seconds,
                            decoded,
                            generation,
                        );
                    }
                    continue;
                }
                let use_zero_copy_for_frame = {
                    #[cfg(windows)]
                    {
                        zero_copy.is_some()
                            && decoded.format() == Pixel::D3D11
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
                    return Ok(());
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
                )?
                else {
                    return Ok(());
                };
                *hardware_output_started = true;
                if cancel.load(Ordering::Acquire) {
                    return Ok(());
                }
                if will_skip_before_start {
                    if frame_metadata != prior_metadata {
                        shared.update_color_metadata_for_generation(frame_metadata, generation);
                    }
                    if cancel.load(Ordering::Acquire) {
                        return Ok(());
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
                                    return Ok(());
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
                    return Ok(());
                }
                if cancel.load(Ordering::Acquire) {
                    return Ok(());
                }
                let Some(frame_epoch) =
                    shared.assign_decode_frame_metadata_for_generation(frame_metadata, generation)
                else {
                    return Ok(());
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
            Err(ffmpeg::Error::Eof) => return Ok(()),
            Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => {
                return Ok(())
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn normalized_pts_seconds(pts: i64, time_base: ffmpeg::Rational, pts_origin_seconds: f64) -> f64 {
    pts as f64 * f64::from(time_base) - pts_origin_seconds
}

fn convert_frame_to_yuv420(
    frame: &Video,
    scaler_state: &mut Option<(Pixel, u32, u32, ffmpeg::software::scaling::Context)>,
    fallback_sar: (u32, u32),
    plane_pool: Option<&Arc<PlaneBufferPool>>,
) -> Result<Yuv420Frame, YtbError> {
    let output = yuv420_output_format(frame.format());
    if frame.format() == output.pixel {
        return copy_yuv420_frame(frame, output, fallback_sar, plane_pool);
    }
    let key = (frame.format(), frame.width(), frame.height());
    if scaler_state
        .as_ref()
        .is_none_or(|(format, width, height, _)| (*format, *width, *height) != key)
    {
        let scaler = ffmpeg::software::converter(
            (frame.width(), frame.height()),
            frame.format(),
            output.pixel,
        )?;
        *scaler_state = Some((frame.format(), frame.width(), frame.height(), scaler));
    }
    let (_, _, _, scaler) = scaler_state
        .as_mut()
        .expect("scaler は直前に初期化されていること");
    let effective_sar = effective_frame_sample_aspect_ratio(frame, fallback_sar);
    let mut converted = Video::empty();
    scaler.run(frame, &mut converted)?;
    copy_yuv420_frame(&converted, output, effective_sar, plane_pool)
}

fn wait_for_queue_space(shared: &Arc<VideoPlaybackShared>, cancel: &Arc<AtomicBool>) -> bool {
    let mut queue = shared.queue.lock().expect("video queue poisoned");
    loop {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        if queue.frames.len() < shared.queue_capacity_frames() {
            return true;
        }
        let (next_guard, _) = shared
            .queue_space_available
            .wait_timeout(queue, Duration::from_millis(50))
            .expect("video queue poisoned");
        queue = next_guard;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::select_due_frame;

    fn test_yuv_frame() -> Yuv420Frame {
        Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![0; 4], vec![128; 1], vec![128; 1])
    }

    fn test_timed_frame(pts_seconds: f64) -> TimedYuv420Frame {
        TimedYuv420Frame::new(pts_seconds, test_yuv_frame())
    }

    #[test]
    fn copy_plane_removes_stride_padding() {
        let mut frame = Video::new(Pixel::YUV420P, 4, 2);
        assert!(frame.stride(0) >= 4);
        let stride = frame.stride(0);
        let mut padded = vec![0_u8; stride * 2];
        padded[..4].copy_from_slice(&[1, 2, 3, 4]);
        padded[stride..stride + 4].copy_from_slice(&[5, 6, 7, 8]);
        frame.data_mut(0)[..padded.len()].copy_from_slice(&padded);
        assert_eq!(
            copy_plane(&frame, 0, 4, 2, 8, 1),
            vec![1, 2, 3, 4, 5, 6, 7, 8]
        );
    }

    #[test]
    fn p9d_hidden_001_latest_due_frame_collapses_step_and_queue() {
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            1024,
        );
        shared.present_step_frame(test_timed_frame(0.05));
        shared.push_frame(test_timed_frame(0.0));
        shared.push_frame(test_timed_frame(0.1));

        let frame = shared
            .take_latest_due_frame(0.2)
            .expect("step と期限到来 queue から最新フレームを取得できる");
        assert_eq!(frame.pts_seconds, 0.1);
        assert!(!shared.has_step_frame());
        assert_eq!(shared.queue_len(), 0);
    }

    #[test]
    fn p9d_hidden_002_latest_due_frame_keeps_step_when_queue_is_not_due() {
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            1024,
        );
        shared.present_step_frame(test_timed_frame(0.05));
        shared.push_frame(test_timed_frame(1.0));

        let frame = shared
            .take_latest_due_frame(0.2)
            .expect("期限未到達 queue だけのときは step フレームを取得できる");
        assert_eq!(frame.pts_seconds, 0.05);
        assert_eq!(shared.queue_len(), 1);
    }

    #[test]
    fn due_frame_selection_drops_only_undisplayed_old_frames() {
        let make = test_timed_frame;
        let mut queue = VecDeque::from([make(0.0), make(0.1), make(0.2), make(1.0)]);
        let selected = select_due_frame(&mut queue, 0.21, 0.1).expect("due frame");
        assert_eq!(selected.frame.pts_seconds, 0.2);
        assert_eq!(selected.dropped_before_present, 2);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.front().unwrap().pts_seconds, 1.0);
    }

    #[test]
    fn separated_stream_pts_offsets_align_to_virtual_clock() {
        let time_base = ffmpeg::Rational(1, 1000);
        let video_pts = normalized_pts_seconds(12_340, time_base, 12.0);
        let audio_clock_seconds = 0.34;
        assert!((video_pts - audio_clock_seconds).abs() < 0.000_001);
    }

    #[test]
    fn due_frame_selection_keeps_future_frame() {
        let make = test_timed_frame;
        let mut queue = VecDeque::from([make(1.0)]);
        assert!(select_due_frame(&mut queue, 0.2, 0.1).is_none());
        assert_eq!(queue.len(), 1);
    }
    #[test]
    fn p5_shot_001_evicted_current_frame_is_recovered_from_last_presented() {
        let make = test_timed_frame;
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            30,
        );
        let first = make(0.0);
        shared.present_step_frame(first.clone());
        assert_eq!(shared.take_due_frame(0.0).unwrap().pts_seconds, 0.0);
        for index in 1..=8 {
            shared.push_frame(make(index as f64 / 10.0));
        }
        assert!(shared.cache_len() <= 5);
        assert_eq!(shared.frame_for_screenshot(0.0).unwrap().pts_seconds, 0.0);
    }

    #[test]
    fn p5_shot_002_end_of_stream_and_long_frame_interval_remain_visible() {
        let make = test_timed_frame;
        let params = VideoParams {
            width: 2,
            height: 2,
            fps: 10.0,
            sar_num: 1,
            sar_den: 1,
        };
        let eof_video = VideoPlaybackShared::new(params, VideoColorMetadata::default());
        eof_video.push_frame(make(1.1));
        eof_video.set_eof();
        assert_eq!(
            eof_video.frame_for_screenshot(1.2).unwrap().pts_seconds,
            1.1
        );

        let long_frame_video = VideoPlaybackShared::new(params, VideoColorMetadata::default());
        long_frame_video.push_frame(make(10.0));
        long_frame_video.push_frame(make(12.0));
        assert_eq!(
            long_frame_video
                .frame_for_screenshot(10.5)
                .unwrap()
                .pts_seconds,
            10.0
        );
    }

    #[test]
    fn measured_peak_stays_attached_to_each_frame() {
        let make = |pts_seconds, measured_peak_nits| {
            TimedYuv420Frame::with_measured_peak(pts_seconds, test_yuv_frame(), measured_peak_nits)
        };
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            1024,
        );
        shared.push_frame(make(0.0, 100.0));
        shared.push_frame(make(0.1, 4000.0));

        assert_eq!(
            shared
                .frame_for_screenshot(0.0)
                .unwrap()
                .measured_peak_nits(),
            Some(100.0)
        );
        assert_eq!(
            shared
                .frame_for_screenshot(0.1)
                .unwrap()
                .measured_peak_nits(),
            Some(4000.0)
        );
        assert_eq!(
            shared.take_due_frame(0.1).unwrap().measured_peak_nits(),
            Some(4000.0)
        );
        assert_eq!(shared.measured_peak_nits(), Some(4000.0));
    }

    #[test]
    fn p8_hw_009_stale_decode_generation_cannot_write_shared_state() {
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            1024,
        );
        let frame = test_timed_frame(0.0);
        let stale_generation = shared.decode_generation();
        shared.block_decode_generation();

        shared.push_frame_for_generation(frame.clone(), stale_generation);
        shared.cache_only_frame_for_generation(frame.clone(), stale_generation);
        shared.update_color_metadata_for_generation(
            VideoColorMetadata {
                color_space: YuvColorSpace::Bt2020,
                ..VideoColorMetadata::default()
            },
            stale_generation,
        );
        shared.set_eof_for_generation(stale_generation);
        shared.set_error_for_generation("stale decoder error".into(), stale_generation);

        assert_eq!(shared.queue_len(), 0);
        assert_eq!(shared.cache_len(), 0);
        assert_eq!(shared.color_metadata().color_space, YuvColorSpace::Bt601);
        assert!(!shared.is_eof());
        assert_eq!(shared.error(), None);

        let current_generation = shared.decode_generation();
        shared.push_frame_for_generation(frame, current_generation);
        assert_eq!(shared.queue_len(), 1);
    }

    #[test]
    fn p8_hw_006_format_negotiation_falls_back_to_software_format() {
        ffmpeg::init().expect("ffmpeg を初期化できること");
        unsafe {
            let codec = ffmpeg::ffi::avcodec_find_decoder(ffmpeg::ffi::AVCodecID::AV_CODEC_ID_H264);
            assert!(!codec.is_null());
            let mut context = ffmpeg::ffi::avcodec_alloc_context3(codec);
            assert!(!context.is_null());
            let desired = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
            (*context).opaque = (desired as i32 as usize + 1) as *mut std::ffi::c_void;
            let formats = [
                ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12,
                ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE,
            ];
            let selected = hardware_get_format(context, formats.as_ptr());
            ffmpeg::ffi::avcodec_free_context(&mut context);
            assert_ne!(selected, ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE);
            assert!(
                formats[..2].contains(&selected),
                "候補内のソフトウェア format へ退避すること: {selected:?}"
            );
        }
    }

    #[test]
    fn p8_hw_007_av1_decoder_search_finds_hw_configured_implementation() {
        ffmpeg::init().expect("ffmpeg を初期化できること");
        let implementations = [
            HardwareCopyBackend::D3d11va,
            HardwareCopyBackend::Nvdec,
            HardwareCopyBackend::Vulkan,
        ]
        .into_iter()
        .filter_map(|backend| {
            find_hardware_decoder(ffmpeg::codec::Id::AV1, backend.device_type())
                .map(|(codec, _)| format!("{}:{}", backend.name(), codec.name()))
        })
        .collect::<Vec<_>>();
        assert!(
            !implementations.is_empty(),
            "AV1 decoder 列挙から hwaccel 対応実装を見つけられること"
        );
    }

    #[test]
    fn p8_hw_003_decoder_join_is_bounded_for_driver_hang() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (release_sender, release_receiver) = mpsc::channel();
        let (finish_sender, finished) = mpsc::sync_channel(1);
        let join = thread::spawn(move || {
            let _finish_notifier = FinishNotifier(finish_sender);
            let _ = release_receiver.recv();
        });
        let started = Instant::now();
        join_decode_task_with_timeout(
            DecodeTask {
                cancel,
                join,
                finished,
                hardware_copy: true,
            },
            Duration::from_millis(50),
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "ドライバ内で停止した decode thread を待ち続けないこと"
        );
        release_sender
            .send(())
            .expect("疑似停止 thread を解放できること");
        thread::sleep(Duration::from_millis(200));
    }

    #[test]
    fn p3_seek_002_stream_start_time_offsets_avformat_seek_timestamp() {
        let timestamp = seek_timestamp_seconds(5.0, ffmpeg::Rational(1, 1000), 2_000);
        assert_eq!(timestamp, 7_000_000);
        assert_eq!(
            seek_timestamp_seconds(0.0, ffmpeg::Rational(1, 1000), ffmpeg::ffi::AV_NOPTS_VALUE),
            0
        );
    }

    #[test]
    fn p9d_hdr_001_enabling_compute_peak_measures_currently_presented_frame() {
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata {
                color_space: YuvColorSpace::Bt2020,
                transfer: HdrTransfer::Pq,
                ..VideoColorMetadata::default()
            },
            1024,
        );
        shared.push_frame(test_timed_frame(0.0));
        assert!(shared.take_due_frame(0.0).is_some());
        assert_eq!(shared.measured_peak_nits(), None);
        shared.set_hdr_compute_peak(true);
        assert!(shared.measured_peak_nits().is_some());
    }

    #[test]
    fn p9f_thread_001_software_decoder_threading_uses_frame_and_slice_bits() {
        let expected = std::thread::available_parallelism()
            .map(|parallelism| parallelism.get())
            .unwrap_or(2)
            .clamp(2, 8);
        assert_eq!(software_decoder_thread_count(), expected);
        let mut context = ffmpeg::codec::context::Context::new();
        configure_software_decoder_threading(&mut context);
        unsafe {
            assert_eq!((*context.as_ptr()).thread_count as usize, expected);
            assert_eq!(
                (*context.as_ptr()).thread_type,
                ffmpeg::ffi::FF_THREAD_FRAME | ffmpeg::ffi::FF_THREAD_SLICE
            );
        }
    }

    #[derive(Debug)]
    struct DummyGpuZeroCopyHandle;

    impl crate::model::GpuVideoFrameHandle for DummyGpuZeroCopyHandle {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn is_10bit(&self) -> bool {
            true
        }
    }

    #[test]
    fn v42_zc_006_gpu_zero_copy_frame_does_not_cache_none_before_gpu_peak_measurement() {
        let shared = VideoPlaybackShared::new(
            VideoParams {
                width: 1920,
                height: 1080,
                fps: 60.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata {
                color_space: YuvColorSpace::Bt2020,
                transfer: HdrTransfer::Pq,
                ..VideoColorMetadata::default()
            },
        );
        shared.set_hdr_compute_peak(true);
        let gpu_frame =
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle));
        shared.push_frame(TimedYuv420Frame::new(0.0, gpu_frame));
        let due = shared
            .take_due_frame(0.0)
            .expect("GPU ゼロコピーフレームを取得できること");
        // prepare_display_frame / ensure_measured_peak_nits は CPU 計測で None をキャッシュしないこと
        assert_eq!(shared.measured_peak_nits(), None);
        // 窓描画側の GPU cs_5_0 計測がキャッシュを埋められること
        let computed = due.measured_peak_nits_or_compute(|| Some(777.5));
        assert_eq!(computed, Some(777.5));
        assert_eq!(shared.measured_peak_nits(), Some(777.5));
    }

    #[test]
    fn v42_zc_007_reused_transfer_scalar_props_does_not_accumulate_side_data() {
        ffmpeg::init().expect("ffmpeg init");
        let mut src = Video::new(Pixel::NV12, 16, 16);
        let mut dst = Video::new(Pixel::NV12, 16, 16);
        unsafe {
            let src_ptr = src.as_mut_ptr();
            let dst_ptr = dst.as_mut_ptr();
            (*src_ptr).sample_aspect_ratio = ffmpeg::ffi::AVRational { num: 4, den: 3 };
            ffmpeg::ffi::av_frame_new_side_data(
                src_ptr,
                ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
                16,
            );
            // 既に dst に古い side_data が残っていたとしても除去され、蓄積しないこと
            ffmpeg::ffi::av_frame_new_side_data(
                dst_ptr,
                ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
                16,
            );
            for _ in 0..8 {
                copy_reused_transfer_scalar_props(dst_ptr, src_ptr);
                assert_eq!((*dst_ptr).nb_side_data, 0);
                assert_eq!((*dst_ptr).sample_aspect_ratio.num, 4);
                assert_eq!((*dst_ptr).sample_aspect_ratio.den, 3);
            }
        }
    }

    #[test]
    fn v42_zc_008_frame_cache_rejects_gpu_zero_copy_frames() {
        let mut cache = crate::model::FrameCache::new(1024 * 1024);
        let handle = Arc::new(DummyGpuZeroCopyHandle);
        for i in 0..8 {
            let gpu_frame = Yuv420Frame::new_gpu(
                64,
                64,
                8,
                1,
                1,
                false,
                Arc::clone(&handle) as Arc<dyn crate::model::GpuVideoFrameHandle>,
            );
            cache.push(TimedYuv420Frame::new(f64::from(i) * 0.016, gpu_frame));
        }
        assert!(cache.is_empty());
        assert_eq!(Arc::strong_count(&handle), 1);
    }

    #[test]
    fn v42_zc_010_skipped_seek_frame_propagates_hdr_metadata_to_shared() {
        ffmpeg::init().expect("ffmpeg init");
        let initial_meta = VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Pq,
            bt2020_primaries: true,
            ..VideoColorMetadata::default()
        };
        let shared = VideoPlaybackShared::new(
            VideoParams {
                width: 64,
                height: 64,
                fps: 30.0,
                sar_num: 1,
                sar_den: 1,
            },
            initial_meta,
        );
        let current_gen = shared.decode_generation();

        // シーク先行フレーム（表示時刻より前）のみに MaxCLL=4000 / MaxFALL=1000 が付いている場合
        let mut leading = Video::new(Pixel::YUV420P, 64, 64);
        unsafe {
            let sd = ffmpeg::ffi::av_frame_new_side_data(
                leading.as_mut_ptr(),
                ffmpeg::ffi::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
                8,
            );
            assert!(!sd.is_null());
            let bytes = std::slice::from_raw_parts_mut((*sd).data, 8);
            bytes[0..4].copy_from_slice(&4000_u32.to_ne_bytes());
            bytes[4..8].copy_from_slice(&1000_u32.to_ne_bytes());
        }
        let prior_meta = shared.color_metadata();
        let mut leading_meta = color_metadata_from_frame(&leading, prior_meta);
        let (mastering, max_cll, max_fall) = frame_hdr_side_data(&leading);
        leading_meta.merge_side_data(mastering, max_cll, max_fall);
        assert_eq!(leading_meta.max_cll, Some(4000));
        assert_eq!(leading_meta.max_fall, Some(1000));

        // 旧世代からのスキップフレームは共有状態を上書きしないこと
        let mut stale_edge = SeekEdgeFrame::default();
        let stale_frame = Video::new(Pixel::YUV420P, 64, 64);
        record_skipped_seek_frame(
            &shared,
            &mut stale_edge,
            prior_meta,
            leading_meta,
            0.1,
            stale_frame,
            current_gen.wrapping_add(1),
        );
        assert_eq!(shared.color_metadata().max_cll, None);

        // 現行世代のスキップフレームは共有状態へ HDR メタデータを反映すること
        let mut seek_edge = SeekEdgeFrame::default();
        record_skipped_seek_frame(
            &shared,
            &mut seek_edge,
            prior_meta,
            leading_meta,
            0.2,
            leading,
            current_gen,
        );
        assert_eq!(shared.color_metadata().max_cll, Some(4000));
        assert_eq!(shared.color_metadata().max_fall, Some(1000));

        // 後続の表示フレームに MaxCLL が無くても先行フレームの 4000 nit を引き継ぐこと
        let display_frame = Video::new(Pixel::YUV420P, 64, 64);
        let mut display_meta = color_metadata_from_frame(&display_frame, shared.color_metadata());
        let (m2, cll2, fall2) = frame_hdr_side_data(&display_frame);
        display_meta.merge_side_data(m2, cll2, fall2);
        assert_eq!(display_meta.max_cll, Some(4000));
        assert_eq!(display_meta.max_fall, Some(1000));
    }

    #[test]
    fn v42_zc_011_continuous_gpu_zero_copy_playback_reports_async_peak_and_clears_on_seek() {
        let shared = VideoPlaybackShared::new(
            VideoParams {
                width: 1920,
                height: 1080,
                fps: 60.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata {
                color_space: YuvColorSpace::Bt2020,
                transfer: HdrTransfer::Pq,
                ..VideoColorMetadata::default()
            },
        );
        shared.set_hdr_compute_peak(true);
        let gen0 = shared.decode_generation();
        let epoch0 = shared.transfer_epoch();

        // 毎フレーム frame_id が進む連続再生を模擬（exact_for_frame が None のまま推移）
        let frame1 = TimedYuv420Frame::new(
            0.0,
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
        );
        let frame2 = TimedYuv420Frame::new(
            0.016,
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
        );
        assert_ne!(frame1.frame_id(), frame2.frame_id());
        shared.push_frame(frame1);
        let due1 = shared.take_due_frame(0.0).expect("frame1");
        // 未計測時は None
        assert_eq!(shared.measured_peak_nits(), None);

        // 旧世代の非同期計測値は無視されること
        shared.record_gpu_async_peak_nits(gen0.wrapping_add(99), epoch0, 999.0);
        assert_eq!(shared.measured_peak_nits(), None);

        // 現行世代の非同期計測値（display_peak_nits）を記録すると IPC 参照で返り、
        // かつフレーム個別キャッシュは汚染されないこと（PRG-004 維持）
        shared.record_gpu_async_peak_nits(gen0, epoch0, 712.5);
        assert_eq!(due1.measured_peak_nits(), None);
        assert_eq!(shared.measured_peak_nits(), Some(712.5));

        // 次フレームへ進んでも個別キャッシュ未確定のまま連続再生ピークが返ること
        shared.push_frame(frame2);
        let due2 = shared.take_due_frame(0.016).expect("frame2");
        assert_eq!(due2.measured_peak_nits(), None);
        assert_eq!(shared.measured_peak_nits(), Some(712.5));

        // フレーム自身に exact_for_frame が確定すれば個別値が優先されること
        due2.set_measured_peak_nits(Some(888.0));
        assert_eq!(shared.measured_peak_nits(), Some(888.0));

        // clear() / シーク世代更新で旧シーンの非同期ピーク値が消去されること
        let next_gen = gen0 + 1;
        shared.clear();
        shared.set_decode_generation(next_gen);
        let frame3 = TimedYuv420Frame::new(
            10.0,
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
        );
        shared.push_frame(frame3);
        let _due3 = shared.take_due_frame(10.0).expect("frame3");
        assert_eq!(shared.measured_peak_nits(), None);

        // clear_queue_keep_cache() でも非同期ピーク値が消去されること
        shared.record_gpu_async_peak_nits(next_gen, epoch0, 450.0);
        assert_eq!(shared.measured_peak_nits(), Some(450.0));
        shared.clear_queue_keep_cache();
        let frame4 = TimedYuv420Frame::new(
            10.016,
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
        );
        shared.push_frame(frame4);
        let _due4 = shared.take_due_frame(10.016).expect("frame4");
        assert_eq!(shared.measured_peak_nits(), None);
    }

    #[test]
    fn v42_zc_012_transfer_switch_hdr_to_sdr_to_hdr_invalidates_async_gpu_peak() {
        let hdr_meta = VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Pq,
            ..VideoColorMetadata::default()
        };
        let hlg_meta = VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Hlg,
            ..VideoColorMetadata::default()
        };
        let sdr_meta = VideoColorMetadata {
            color_space: YuvColorSpace::Bt709,
            transfer: HdrTransfer::Sdr,
            ..VideoColorMetadata::default()
        };
        let shared = VideoPlaybackShared::new(
            VideoParams {
                width: 1920,
                height: 1080,
                fps: 60.0,
                sar_num: 1,
                sar_den: 1,
            },
            hdr_meta,
        );
        shared.set_hdr_compute_peak(true);
        let gen0 = shared.decode_generation();
        let epoch0 = shared.transfer_epoch();

        // PQ 区間で非同期ピーク 700.0 nit を記録
        shared.push_frame(TimedYuv420Frame::new(
            0.0,
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
        ));
        let _due1 = shared.take_due_frame(0.0).expect("hdr frame");
        shared.record_gpu_async_peak_nits(gen0, epoch0, 700.0);
        assert_eq!(shared.measured_peak_nits(), Some(700.0));

        // シークなし（同一デコード世代）で SDR 区間へ切り替わると transfer_epoch が進みピーク値が失効すること
        shared.update_color_metadata_for_generation(sdr_meta, gen0);
        let epoch_sdr = shared.transfer_epoch();
        assert_eq!(epoch_sdr, epoch0 + 1);
        assert_eq!(shared.measured_peak_nits(), None);
        // SDR 区間中に遅延到着した記録も無視されること
        shared.record_gpu_async_peak_nits(gen0, epoch0, 700.0);
        shared.record_gpu_async_peak_nits(gen0, epoch_sdr, 700.0);
        assert_eq!(shared.measured_peak_nits(), None);

        // 再度 HDR 区間へ戻っても旧 HDR 区間の 700.0 nit が復活しないこと（旧エポック記録も拒否）
        shared.update_color_metadata_for_generation(hdr_meta, gen0);
        let epoch_hdr2 = shared.transfer_epoch();
        assert_eq!(epoch_hdr2, epoch_sdr + 1);
        assert_eq!(shared.measured_peak_nits(), None);
        shared.record_gpu_async_peak_nits(gen0, epoch0, 700.0);
        assert_eq!(shared.measured_peak_nits(), None);

        // 新しい HDR 区間で再計測された値のみが返ること
        shared.push_frame(
            TimedYuv420Frame::new(
                1.0,
                Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
            )
            .with_transfer_epoch(epoch_hdr2),
        );
        let _due2 = shared.take_due_frame(1.0).expect("hdr2 frame");
        shared.record_gpu_async_peak_nits(gen0, epoch_hdr2, 420.0);
        assert_eq!(shared.measured_peak_nits(), Some(420.0));

        // PQ -> HLG 直接切替でも transfer_epoch が進み旧 PQ ピーク値が失効すること
        shared.update_color_metadata_for_generation(hlg_meta, gen0);
        assert_eq!(shared.transfer_epoch(), epoch_hdr2 + 1);
        assert_eq!(shared.measured_peak_nits(), None);
    }

    #[test]
    fn v42_zc_013_queued_pq_frame_keeps_epoch_and_peak_when_decoder_advances_to_hlg() {
        let pq_meta = VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Pq,
            ..VideoColorMetadata::default()
        };
        let hlg_meta = VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Hlg,
            ..VideoColorMetadata::default()
        };
        let shared = VideoPlaybackShared::new(
            VideoParams {
                width: 1920,
                height: 1080,
                fps: 60.0,
                sar_num: 1,
                sar_den: 1,
            },
            pq_meta,
        );
        shared.set_hdr_compute_peak(true);
        let gen0 = shared.decode_generation();

        // デコーダが PQ フレーム 1・2 を先行投入
        let ep_pq1 = shared
            .assign_decode_frame_metadata_for_generation(pq_meta, gen0)
            .expect("pq1 epoch");
        let pq1 = TimedYuv420Frame::new(
            0.0,
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
        )
        .with_transfer_epoch(ep_pq1);
        shared.push_frame_with_metadata_for_generation(pq1, pq_meta, gen0);

        let ep_pq2 = shared
            .assign_decode_frame_metadata_for_generation(pq_meta, gen0)
            .expect("pq2 epoch");
        assert_eq!(ep_pq1, ep_pq2);
        let pq2 = TimedYuv420Frame::new(
            0.016,
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
        )
        .with_transfer_epoch(ep_pq2);
        shared.push_frame_with_metadata_for_generation(pq2, pq_meta, gen0);

        // 表示側が PQ1 を提示し、PQ 区間のピーク 700.0 nit を記録
        let due_pq1 = shared.take_due_frame(0.0).expect("due pq1");
        assert_eq!(due_pq1.transfer_epoch(), ep_pq1);
        assert_eq!(shared.color_metadata().transfer, HdrTransfer::Pq);
        shared.record_gpu_async_peak_nits(gen0, due_pq1.transfer_epoch(), 700.0);
        assert_eq!(shared.measured_peak_nits(), Some(700.0));

        // デコーダが先行して HLG フレーム 3 をデコード・投入しても、
        // キューに PQ2 が残っている間は表示側のメタデータ・エポック・PQ ピークが維持されること
        let ep_hlg = shared
            .assign_decode_frame_metadata_for_generation(hlg_meta, gen0)
            .expect("hlg epoch");
        assert_eq!(ep_hlg, ep_pq1 + 1);
        let hlg3 = TimedYuv420Frame::new(
            0.033,
            Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
        )
        .with_transfer_epoch(ep_hlg);
        shared.push_frame_with_metadata_for_generation(hlg3, hlg_meta, gen0);

        // 最後の PQ フレーム（PQ2）の描画までは PQ メタデータ・PQ エポック・700.0 nit が維持されること
        let due_pq2 = shared.take_due_frame(0.016).expect("due pq2");
        assert_eq!(due_pq2.transfer_epoch(), ep_pq1);
        assert_eq!(shared.color_metadata().transfer, HdrTransfer::Pq);
        assert_eq!(shared.transfer_epoch(), ep_pq1);
        assert_eq!(shared.measured_peak_nits(), Some(700.0));

        // 最初の HLG フレーム（HLG3）の描画に切り替わった時点で初めて HLG メタデータ・新エポックへ移行し、
        // PQ 区間の 700.0 nit が引き継がれず、PQ エポックからの遅延記録も拒否されること
        let due_hlg3 = shared.take_due_frame(0.033).expect("due hlg3");
        assert_eq!(due_hlg3.transfer_epoch(), ep_hlg);
        assert_eq!(shared.color_metadata().transfer, HdrTransfer::Hlg);
        assert_eq!(shared.transfer_epoch(), ep_hlg);
        assert_eq!(shared.measured_peak_nits(), None);
        shared.record_gpu_async_peak_nits(gen0, due_pq2.transfer_epoch(), 700.0);
        assert_eq!(shared.measured_peak_nits(), None);

        // HLG エポック自身の計測値のみが受理されること
        shared.record_gpu_async_peak_nits(gen0, due_hlg3.transfer_epoch(), 180.0);
        assert_eq!(shared.measured_peak_nits(), Some(180.0));
    }

    #[test]
    fn v42_zc_014_concurrent_measured_peak_nits_and_empty_queue_push_never_deadlocks() {
        let pq_meta = VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Pq,
            ..VideoColorMetadata::default()
        };
        let shared = Arc::new(VideoPlaybackShared::new(
            VideoParams {
                width: 1920,
                height: 1080,
                fps: 60.0,
                sar_num: 1,
                sar_den: 1,
            },
            pq_meta,
        ));
        shared.set_hdr_compute_peak(true);
        let gen0 = shared.decode_generation();
        let epoch0 = shared.transfer_epoch();
        // last_presented に未計測の GPU ゼロコピーフレームを 1 枚提示し、
        // measured_peak_nits() が decode_generation() を呼ぶ経路を活性化させる。
        shared.push_frame_with_metadata_for_generation(
            TimedYuv420Frame::new(
                0.0,
                Yuv420Frame::new_gpu(1920, 1080, 10, 1, 1, true, Arc::new(DummyGpuZeroCopyHandle)),
            )
            .with_transfer_epoch(epoch0),
            pq_meta,
            gen0,
        );
        let _initial = shared.take_due_frame(0.0).expect("initial frame");
        shared.record_gpu_async_peak_nits(gen0, epoch0, 600.0);

        let done = Arc::new(AtomicBool::new(false));
        let reader_shared = Arc::clone(&shared);
        let reader_done = Arc::clone(&done);
        let reader = std::thread::spawn(move || {
            for _ in 0..2000 {
                let peak = reader_shared.measured_peak_nits();
                assert_eq!(peak, Some(600.0));
            }
            reader_done.store(true, Ordering::Release);
        });

        let writer_shared = Arc::clone(&shared);
        let writer = std::thread::spawn(move || {
            for i in 1_u32..=2000 {
                let pts = f64::from(i) * 0.016;
                // 空キューへの補充（decode_write 保持中に last_presented 参照）と
                // 消費を反復し、reader との AB-BA デッドロックが起きないことを検証する。
                writer_shared.push_frame_with_metadata_for_generation(
                    TimedYuv420Frame::new(
                        pts,
                        Yuv420Frame::new_gpu(
                            1920,
                            1080,
                            10,
                            1,
                            1,
                            true,
                            Arc::new(DummyGpuZeroCopyHandle),
                        ),
                    )
                    .with_transfer_epoch(epoch0),
                    pq_meta,
                    gen0,
                );
                let _ = writer_shared.take_due_frame(pts);
            }
        });

        reader
            .join()
            .expect("reader thread should finish without deadlock");
        writer
            .join()
            .expect("writer thread should finish without deadlock");
        assert!(done.load(Ordering::Acquire));
    }

    #[test]
    fn resolve_video_fps_prefers_fps_hint_over_time_base_fallback_under_fpsprobesize_zero() {
        // DefaultDuration なし WebM (time_base = 1/1000) + fpsprobesize=0:
        // avg_frame_rate = 0/0, r_frame_rate = 1000/1
        let fps_webm = resolve_video_fps(
            ffmpeg::Rational::new(0, 1),
            ffmpeg::Rational::new(1000, 1),
            ffmpeg::Rational::new(1, 1000),
            Some(60.0),
        );
        assert_eq!(fps_webm, 60.0);

        // fps_hint なしでも 1000.0 の異常値は採用せず 30.0 へフォールバックする
        let fps_webm_no_hint = resolve_video_fps(
            ffmpeg::Rational::new(0, 1),
            ffmpeg::Rational::new(1000, 1),
            ffmpeg::Rational::new(1, 1000),
            None,
        );
        assert_eq!(fps_webm_no_hint, 30.0);

        // fMP4 (time_base = 1/15360) で r_frame_rate = 15360/1 が残る場合
        let fps_fmp4 = resolve_video_fps(
            ffmpeg::Rational::new(0, 0),
            ffmpeg::Rational::new(15360, 1),
            ffmpeg::Rational::new(1, 15360),
            Some(29.97),
        );
        assert!((fps_fmp4 - 29.97).abs() < 1e-6);

        // time_base = 1/120 で r_frame_rate = 120/1 (1/time_base 仮値) かつ fps_hint = 60.0 なら fps_hint を優先する
        let fps_tb_120 = resolve_video_fps(
            ffmpeg::Rational::new(0, 1),
            ffmpeg::Rational::new(120, 1),
            ffmpeg::Rational::new(1, 120),
            Some(60.0),
        );
        assert_eq!(fps_tb_120, 60.0);

        // 正常な avg_frame_rate がある場合はコンテナの avg_frame_rate を最優先する
        let fps_avg = resolve_video_fps(
            ffmpeg::Rational::new(24000, 1001),
            ffmpeg::Rational::new(1000, 1),
            ffmpeg::Rational::new(1, 1000),
            Some(60.0),
        );
        assert!((fps_avg - (24000.0 / 1001.0)).abs() < 1e-6);
    }
}
