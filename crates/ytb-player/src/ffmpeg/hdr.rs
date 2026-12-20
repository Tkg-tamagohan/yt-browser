use std::sync::Arc;

use ffmpeg::format::Pixel;
use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::error::YtbError;
use crate::hdr::{HdrTransfer, VideoColorMetadata, VideoColorRange, YuvColorSpace};
use crate::model::{
    normalized_sample_aspect_ratio, yuv420_pixel_format_name, PlaneBuffer, PlaneBufferPool,
    Yuv420Frame, Yuv420PlaneLayout,
};

pub(super) fn frame_from_video(
    frame: &Video,
    fallback_sar: (u32, u32),
) -> Result<Yuv420Frame, YtbError> {
    let mut scaler_state = None;
    convert_frame_to_yuv420(frame, &mut scaler_state, fallback_sar, None)
}

pub(super) fn sample_aspect_ratio(value: ffmpeg::Rational) -> (u32, u32) {
    let numerator = u32::try_from(value.numerator()).unwrap_or(0);
    let denominator = u32::try_from(value.denominator()).unwrap_or(0);
    normalized_sample_aspect_ratio(numerator, denominator)
}

pub(super) fn stream_sample_aspect_ratio(
    stream: &ffmpeg::format::stream::Stream<'_>,
) -> (u32, u32) {
    // SAFETY: `stream` は `ffmpeg-next` が借用保証する有効な `AVStream` 参照であり、
    // `as_ptr()` は非 null かつ初期化済み構造体を指す（読み取り専用フィールド参照のみ）。
    let value = unsafe { (*stream.as_ptr()).sample_aspect_ratio };
    let numerator = u32::try_from(value.num).unwrap_or(0);
    let denominator = u32::try_from(value.den).unwrap_or(0);
    normalized_sample_aspect_ratio(numerator, denominator)
}

pub(super) fn codec_parameters_sample_aspect_ratio(
    parameters: &ffmpeg::codec::Parameters,
) -> (u32, u32) {
    // ffmpeg-next は codecpar の sample_aspect_ratio を公開しないため、
    // demuxer が保持する AVCodecParameters から直接読む。
    // SAFETY: `parameters` は有効な借用参照であり、`as_ptr()` は非 null かつ初期化済みの
    // `AVCodecParameters` 構造体を指す（読み取り専用フィールド参照のみ）。
    let value = unsafe { (*parameters.as_ptr()).sample_aspect_ratio };
    let numerator = u32::try_from(value.num).unwrap_or(0);
    let denominator = u32::try_from(value.den).unwrap_or(0);
    normalized_sample_aspect_ratio(numerator, denominator)
}

pub(super) fn probed_sample_aspect_ratio(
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

pub(super) fn effective_frame_sample_aspect_ratio(
    frame: &Video,
    fallback_sar: (u32, u32),
) -> (u32, u32) {
    let frame_sar = sample_aspect_ratio(frame.aspect_ratio());
    if fallback_sar == (1, 1) {
        frame_sar
    } else {
        fallback_sar
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Yuv420OutputFormat {
    pub(super) pixel: Pixel,
    bit_depth: u8,
    pub(super) plane_layout: Yuv420PlaneLayout,
    high_bit_upper_aligned: bool,
}

pub(super) fn copy_yuv420_frame(
    frame: &Video,
    output: Yuv420OutputFormat,
    fallback_sar: (u32, u32),
    plane_pool: Option<&Arc<PlaneBufferPool>>,
) -> Result<Yuv420Frame, YtbError> {
    let width = frame.width();
    let height = frame.height();
    let (sar_num, sar_den) = effective_frame_sample_aspect_ratio(frame, fallback_sar);
    let y = copy_plane_pooled(frame, 0, width, height, output.bit_depth, 1, plane_pool)?;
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
            )?,
            copy_plane_pooled(
                frame,
                2,
                width.div_ceil(2),
                height.div_ceil(2),
                output.bit_depth,
                1,
                plane_pool,
            )?,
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
            )?,
        ),
    };
    result.validate()?;
    Ok(result)
}

pub(super) fn copy_plane_pooled(
    frame: &Video,
    plane: usize,
    width: u32,
    height: u32,
    bit_depth: u8,
    components: usize,
    plane_pool: Option<&Arc<PlaneBufferPool>>,
) -> Result<PlaneBuffer, YtbError> {
    if plane >= ffmpeg::ffi::AV_NUM_DATA_POINTERS as usize {
        return Err(YtbError::Ffmpeg(format!(
            "無効なプレーン番号です: plane={plane}"
        )));
    }
    // SAFETY: `frame.as_ptr()` は借用中の有効な `AVFrame*` を返し、
    // `plane < AV_NUM_DATA_POINTERS` を直前で検証済み。`linesize` / `data` は読み取りのみ。
    let (raw_linesize, data_ptr_is_null, has_zero_preceding_linesize) = unsafe {
        let ptr = frame.as_ptr();
        let zero_before = (0..=plane).any(|i| (*ptr).linesize[i] == 0);
        (
            (*ptr).linesize[plane],
            (*ptr).data[plane].is_null(),
            zero_before,
        )
    };
    if raw_linesize < 0 {
        return Err(YtbError::Ffmpeg(format!(
            "負の linesize は未対応です: plane={plane}, linesize={raw_linesize}"
        )));
    }
    let stride = raw_linesize as usize;
    let bytes_per_sample = if bit_depth > 8 { 2 } else { 1 };
    let row_len = (width as usize)
        .checked_mul(bytes_per_sample)
        .and_then(|v| v.checked_mul(components))
        .ok_or_else(|| YtbError::Ffmpeg(format!("row_len オーバーフロー: plane={plane}")))?;
    let h = height as usize;
    let total_len = row_len
        .checked_mul(h)
        .ok_or_else(|| YtbError::Ffmpeg(format!("total_len オーバーフロー: plane={plane}")))?;
    if stride < row_len {
        return Err(YtbError::Ffmpeg(format!(
            "linesize が行バイト幅を下回っています: plane={plane}, stride={stride}, row_len={row_len}"
        )));
    }
    if total_len == 0 {
        let empty = match plane_pool {
            Some(pool) => pool.acquire(0),
            None => Vec::new(),
        };
        return Ok(match plane_pool {
            Some(pool) => PlaneBuffer::from_pooled(empty, Arc::clone(pool)),
            None => PlaneBuffer::from_vec(empty),
        });
    }
    // ffmpeg-next の Video::data(plane) は linesize[i] == 0 が先行するとパニックするため事前拒否する。
    if has_zero_preceding_linesize {
        return Err(YtbError::Ffmpeg(format!(
            "先行プレーンの linesize が 0 のためアクセスできません: plane={plane}"
        )));
    }
    if data_ptr_is_null {
        return Err(YtbError::Ffmpeg(format!(
            "プレーンデータポインタが null です: plane={plane}"
        )));
    }
    let required_len = if stride == row_len {
        total_len
    } else {
        (h - 1)
            .checked_mul(stride)
            .and_then(|offset| offset.checked_add(row_len))
            .ok_or_else(|| {
                YtbError::Ffmpeg(format!("required_len オーバーフロー: plane={plane}"))
            })?
    };
    let data = frame.data(plane);
    if data.len() < required_len {
        return Err(YtbError::Ffmpeg(format!(
            "プレーンデータが不足しています: plane={plane}, actual={}, required={required_len}",
            data.len()
        )));
    }
    let mut output = match plane_pool {
        Some(pool) => pool.acquire(total_len),
        None => Vec::with_capacity(total_len),
    };
    if stride == row_len {
        output.extend_from_slice(&data[..total_len]);
    } else {
        for row in 0..h {
            let start = row * stride;
            output.extend_from_slice(&data[start..start + row_len]);
        }
    }
    Ok(match plane_pool {
        Some(pool) => PlaneBuffer::from_pooled(output, Arc::clone(pool)),
        None => PlaneBuffer::from_vec(output),
    })
}

#[cfg(test)]
pub(super) fn copy_plane(
    frame: &Video,
    plane: usize,
    width: u32,
    height: u32,
    bit_depth: u8,
    components: usize,
) -> Vec<u8> {
    copy_plane_pooled(frame, plane, width, height, bit_depth, components, None)
        .expect("copy_plane_pooled は正常フレームで成功すること")
        .as_slice()
        .to_vec()
}

pub(super) fn yuv420_output_format(source: Pixel) -> Yuv420OutputFormat {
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

impl Yuv420OutputFormat {
    pub(super) fn pixel_format_name(self) -> &'static str {
        yuv420_pixel_format_name(self.plane_layout, self.bit_depth)
    }
}

pub(super) struct VideoScalerState {
    src_format: Pixel,
    width: u32,
    height: u32,
    scaler: ffmpeg::software::scaling::Context,
    converted: Video,
}

pub(super) fn color_metadata_from_decoder(decoder: &ffmpeg::decoder::Video) -> VideoColorMetadata {
    let mut metadata = color_metadata_from_parts(
        decoder.color_space(),
        decoder.color_range(),
        decoder.color_primaries(),
        decoder.color_transfer_characteristic(),
    );
    if decoder.format() == Pixel::YUVJ420P
        && matches!(
            decoder.color_range(),
            ffmpeg::util::color::Range::Unspecified | ffmpeg::util::color::Range::JPEG
        )
    {
        metadata.range = VideoColorRange::Full;
    }
    metadata
}

pub(super) fn color_metadata_from_frame(
    frame: &Video,
    base: VideoColorMetadata,
) -> VideoColorMetadata {
    use ffmpeg::util::color::{Primaries, Range, Space, TransferCharacteristic};
    let mut metadata = base;
    match frame.color_space() {
        Space::Unspecified => {}
        Space::BT709 => metadata.color_space = YuvColorSpace::Bt709,
        Space::BT2020NCL | Space::BT2020CL => metadata.color_space = YuvColorSpace::Bt2020,
        _ => metadata.color_space = YuvColorSpace::Bt601,
    }
    match (frame.format(), frame.color_range()) {
        // YUVJ420P を swscale バイパスで直接転送するため、レンジ未指定または JPEG は必ず Full を強制し、
        // Limited 誤判定による黒潰れ・白飛びを防ぐ（P9C-COLOR-001）。
        (Pixel::YUVJ420P, Range::Unspecified | Range::JPEG) => {
            metadata.range = VideoColorRange::Full;
        }
        (_, Range::Unspecified) => {}
        (_, Range::JPEG) => metadata.range = VideoColorRange::Full,
        (_, _) => metadata.range = VideoColorRange::Limited,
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

pub(super) fn color_metadata_from_parts(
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
        .and_then(|bytes| bytes.try_into().ok())
        .map(i32::from_ne_bytes)
}

fn read_ne_u32(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_ne_bytes)
}

fn read_rational_f64(data: &[u8], offset: usize) -> Option<f64> {
    let numerator = read_ne_i32(data, offset)?;
    let denominator = read_ne_i32(data, offset + 4)?;
    (denominator != 0).then_some(f64::from(numerator) / f64::from(denominator))
}

pub(super) fn frame_hdr_side_data(frame: &Video) -> (Option<f64>, Option<u32>, Option<u32>) {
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

pub(super) fn convert_frame_to_yuv420(
    frame: &Video,
    scaler_state: &mut Option<VideoScalerState>,
    fallback_sar: (u32, u32),
    plane_pool: Option<&Arc<PlaneBufferPool>>,
) -> Result<Yuv420Frame, YtbError> {
    let output = yuv420_output_format(frame.format());
    // YUVJ420P は YUV420P と同一の 3 平面 4:2:0 レイアウトであり、Full レンジはシェーダ側へ
    // VideoColorRange::Full で渡すため swscale をバイパスして直接コピーする。
    if frame.format() == output.pixel || frame.format() == Pixel::YUVJ420P {
        return copy_yuv420_frame(frame, output, fallback_sar, plane_pool);
    }
    let key = (frame.format(), frame.width(), frame.height());
    let state = match scaler_state.as_mut() {
        Some(state) if (state.src_format, state.width, state.height) == key => state,
        _ => {
            tracing::info!(
                src_format = ?frame.format(),
                dst_format = ?output.pixel,
                width = frame.width(),
                height = frame.height(),
                "swscale 非バイパス色変換コンテキストを初期化します"
            );
            let scaler = ffmpeg::software::converter(
                (frame.width(), frame.height()),
                frame.format(),
                output.pixel,
            )?;
            scaler_state.insert(VideoScalerState {
                src_format: frame.format(),
                width: frame.width(),
                height: frame.height(),
                scaler,
                converted: Video::empty(),
            })
        }
    };
    let effective_sar = effective_frame_sample_aspect_ratio(frame, fallback_sar);
    state.scaler.run(frame, &mut state.converted)?;
    copy_yuv420_frame(&state.converted, output, effective_sar, plane_pool)
}
