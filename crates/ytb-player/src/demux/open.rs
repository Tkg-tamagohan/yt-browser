use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ffmpeg::format::context::Input;
use ffmpeg::media::Type;
use ffmpeg_next as ffmpeg;

use crate::error::YtbError;
use crate::model::{normalized_sample_aspect_ratio, MediaInput, StreamSource};

use super::AUDIO_SUB_CAPACITY_MAX_BYTES;

pub(super) const PREMATURE_EOF_MIN_DURATION_SECONDS: f64 = 5.0;
pub(super) const PREMATURE_EOF_MARGIN_SECONDS: f64 = 3.0;
pub(super) const PREMATURE_EOF_RECHECK_ADVANCE_SECONDS: f64 = 0.05;

pub(super) fn is_premature_remote_eof(
    is_remote: bool,
    is_live: bool,
    duration_seconds: f64,
    latest_position: f64,
) -> bool {
    is_remote
        && !is_live
        && duration_seconds.is_finite()
        && duration_seconds > PREMATURE_EOF_MIN_DURATION_SECONDS
        && latest_position.is_finite()
        && latest_position < (duration_seconds - PREMATURE_EOF_MARGIN_SECONDS).max(0.0)
}

/// 分離音声ストリームの既定メモリ上限を算出する。
pub(crate) fn audio_stream_sub_capacity(forward_capacity_bytes: usize) -> usize {
    AUDIO_SUB_CAPACITY_MAX_BYTES
        .min((forward_capacity_bytes / 8).max(64 * 1024))
        .min((forward_capacity_bytes / 2).max(1))
        .max(1)
}

/// `load-manifest` の直接ストリームが HLS かどうかを判定する。
pub(crate) fn is_hls_stream_source(source: &StreamSource) -> bool {
    let proto = source.protocol.to_ascii_lowercase();
    if proto.contains("m3u8") || proto.contains("hls") {
        return true;
    }
    if source.extension.eq_ignore_ascii_case("m3u8") {
        return true;
    }
    let path_without_query = source.url.split(['?', '#']).next().unwrap_or(&source.url);
    path_without_query.to_ascii_lowercase().ends_with(".m3u8")
}

/// `load-manifest` および分離 DASH の直接 HTTP/HTTPS ストリーム向けに低遅延プローブ設定を補完する。
/// 利用者や起動引数から `lavf_options` で明示指定済みのキーは上書きしない。
pub(crate) fn apply_direct_manifest_probe_options(
    lavf_options: &mut BTreeMap<String, String>,
    source: &StreamSource,
    want_video: bool,
    want_audio: bool,
    is_live: bool,
) {
    let is_remote = source.url.starts_with("https://") || source.url.starts_with("http://");
    if !is_remote || is_hls_stream_source(source) {
        return;
    }
    lavf_options
        .entry("tcp_nodelay".to_string())
        .or_insert_with(|| "1".to_string());
    match (want_video, want_audio) {
        (false, true) => {
            lavf_options
                .entry("fpsprobesize".to_string())
                .or_insert_with(|| "0".to_string());
            lavf_options
                .entry("probesize".to_string())
                .or_insert_with(|| "131072".to_string());
            lavf_options
                .entry("analyzeduration".to_string())
                .or_insert_with(|| "200000".to_string());
        }
        (true, false) => {
            lavf_options
                .entry("fpsprobesize".to_string())
                .or_insert_with(|| "0".to_string());
            let probesize = if source.height.is_some_and(|h| h > 0 && h <= 1080) {
                "262144"
            } else {
                "1048576"
            };
            lavf_options
                .entry("probesize".to_string())
                .or_insert_with(|| probesize.to_string());
            lavf_options
                .entry("analyzeduration".to_string())
                .or_insert_with(|| "200000".to_string());
        }
        (true, true) => {
            // 複合ストリームは fps ヒントが有効な場合のみ fpsprobesize=0 を適用し、
            // 4K 複合や解像度不明・ライブ時のトラック検出漏れを防ぐ安全上限を維持する。
            if source.fps.is_some_and(|fps| fps.is_finite() && fps > 0.0) {
                lavf_options
                    .entry("fpsprobesize".to_string())
                    .or_insert_with(|| "0".to_string());
            }
            let has_known_height = source.height.is_some_and(|h| h > 0);
            let probesize = if source.height.is_some_and(|h| h > 0 && h <= 1080) {
                "524288"
            } else {
                "1048576"
            };
            let analyzeduration = if is_live || !has_known_height {
                "1000000"
            } else {
                "500000"
            };
            lavf_options
                .entry("probesize".to_string())
                .or_insert_with(|| probesize.to_string());
            lavf_options
                .entry("analyzeduration".to_string())
                .or_insert_with(|| analyzeduration.to_string());
        }
        (false, false) => {}
    }
}

pub(super) fn is_remote_http_location(location: &str) -> bool {
    location
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || location
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

fn is_hls_location(location: &str) -> bool {
    let path_without_query = location.split(['?', '#']).next().unwrap_or(location);
    let bytes = path_without_query.as_bytes();
    bytes.len() >= 5 && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b".m3u8")
}

/// FFmpeg の入力オプションを構築する。
/// HTTP ヘッダは signed URL と cookie を保護するためログへ出さず、AVOption へだけ渡す。
pub fn ffmpeg_input_options(input: &MediaInput) -> ffmpeg::Dictionary<'_> {
    let mut options = ffmpeg::Dictionary::new();
    let is_remote = is_remote_http_location(&input.location);
    if is_remote {
        // 4K AV1/VP9 の avformat_find_stream_info 内部プローブによる一時メモリ膨張を抑える。
        if !input.lavf_options.iter().any(|(k, _)| k == "probesize") {
            options.set("probesize", "1048576");
        }
        if !input
            .lavf_options
            .iter()
            .any(|(k, _)| k == "analyzeduration")
        {
            options.set("analyzeduration", "1000000");
        }
        if !is_hls_location(&input.location) {
            // 非 HLS のリモート HTTP/HTTPS 入力へ有界なプロトコル層自動再接続を補完する。
            // `reconnect_streamed` と `reconnect_at_eof` は設定しない。
            for (key, value) in [
                ("reconnect", "1"),
                ("reconnect_on_network_error", "1"),
                ("reconnect_delay_max", "2"),
                ("reconnect_max_retries", "2"),
            ] {
                if !input.lavf_options.iter().any(|(k, _)| k == key) {
                    options.set(key, value);
                }
            }
        }
    }
    if let Some(headers) = input.ffmpeg_headers_payload() {
        options.set("headers", &headers);
    }
    for (name, value) in &input.lavf_options {
        options.set(name, value);
    }
    options
}

/// ローカルファイルまたは HTTP 入力をヘッダ付きで開く。
pub fn open_media_input(input: &MediaInput) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_dictionary(&path, options)?)
}

/// キャンセル可能な入力オープン。ネットワーク待ちの decode スレッド停止に使う。
pub fn open_media_input_with_cancel(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_interrupt_and_dictionary(
        &path,
        move || cancel.load(Ordering::Acquire),
        options,
    )?)
}

pub(super) fn open_media_input_with_interrupts_ffmpeg(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
) -> Result<Input, ffmpeg::Error> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    ffmpeg::format::input_with_interrupt_and_dictionary(
        &path,
        move || cancel.load(Ordering::Acquire) || interrupt.load(Ordering::Acquire),
        options,
    )
}

pub(super) fn open_media_input_with_interrupts(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
) -> Result<Input, YtbError> {
    open_media_input_with_interrupts_ffmpeg(input, cancel, interrupt).map_err(YtbError::from)
}

pub(super) fn open_media_input_with_interrupts_and_abort(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_interrupt_and_dictionary(
        &path,
        move || {
            cancel.load(Ordering::Acquire)
                || interrupt.load(Ordering::Acquire)
                || aborted.load(Ordering::Acquire)
        },
        options,
    )?)
}

/// 入力を開き、最適な音声ストリームの index を返す。
pub fn open_audio_input(input: &MediaInput) -> Result<(Input, usize), YtbError> {
    let ictx = open_media_input(input)?;
    let stream_index = ictx
        .streams()
        .best(Type::Audio)
        .ok_or(ffmpeg::Error::StreamNotFound)?
        .index();
    Ok((ictx, stream_index))
}

/// 単一ファイルに音声ストリームと映像ストリームがあるかを返す。
pub fn probe_stream_types(path: &Path) -> Result<(bool, bool), YtbError> {
    probe_stream_types_input(&MediaInput::local(path))
}

/// 入力に音声ストリームと映像ストリームがあるかを返す。
pub fn probe_stream_types_input(input: &MediaInput) -> Result<(bool, bool), YtbError> {
    probe_stream_types_input_with_cancel(input, None)
}

/// キャンセル可能な入力オープンで音声ストリームと映像ストリームの有無を返す。
pub fn probe_stream_types_input_with_cancel(
    input: &MediaInput,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<(bool, bool), YtbError> {
    let ictx = match cancel {
        Some(cancel) => open_media_input_with_cancel(input, cancel)?,
        None => open_media_input(input)?,
    };
    let has_audio = ictx.streams().best(Type::Audio).is_some();
    let has_video = ictx.streams().best(Type::Video).is_some();
    Ok((has_audio, has_video))
}

/// demux 対象ストリームの静的情報。Input 所有権移転後も decoder 構築に使う。
pub struct DemuxStreamInfo {
    pub index: usize,
    pub time_base: ffmpeg::Rational,
    pub start_time: i64,
    pub duration: i64,
    pub avg_frame_rate: ffmpeg::Rational,
    pub frame_rate: ffmpeg::Rational,
    pub fps_hint: Option<f64>,
    pub parameters: ffmpeg::codec::Parameters,
    pub sample_aspect_ratio: (u32, u32),
}

impl DemuxStreamInfo {
    pub(super) fn from_stream(stream: &ffmpeg::format::stream::Stream<'_>) -> Self {
        Self {
            index: stream.index(),
            time_base: stream.time_base(),
            start_time: stream.start_time(),
            duration: stream.duration(),
            avg_frame_rate: stream.avg_frame_rate(),
            frame_rate: stream.rate(),
            fps_hint: None,
            parameters: stream.parameters(),
            sample_aspect_ratio: {
                // SAFETY: `stream` は `ffmpeg-next` が借用保証する有効な `AVStream` 参照であり、
                // `as_ptr()` は非 null かつ初期化済み構造体を指す（読み取り専用フィールド参照のみ）。
                let stream_sar = unsafe { (*stream.as_ptr()).sample_aspect_ratio };
                let stream_sar = normalized_sample_aspect_ratio(
                    u32::try_from(stream_sar.num).unwrap_or(0),
                    u32::try_from(stream_sar.den).unwrap_or(0),
                );
                if stream_sar != (1, 1) {
                    stream_sar
                } else {
                    let parameters = stream.parameters();
                    // SAFETY: `parameters` は直前に取得した所有済みの有効な `AVCodecParameters` であり、
                    // `as_ptr()` は非 null かつ初期化済み構造体を指す（読み取り専用フィールド参照のみ）。
                    let codec_sar = unsafe { (*parameters.as_ptr()).sample_aspect_ratio };
                    normalized_sample_aspect_ratio(
                        u32::try_from(codec_sar.num).unwrap_or(0),
                        u32::try_from(codec_sar.den).unwrap_or(0),
                    )
                }
            },
        }
    }

    pub fn start_seconds(&self) -> f64 {
        timestamp_seconds(self.start_time, self.time_base)
    }
}

fn timestamp_seconds(timestamp: i64, time_base: ffmpeg::Rational) -> f64 {
    if timestamp == ffmpeg::ffi::AV_NOPTS_VALUE {
        0.0
    } else {
        timestamp as f64 * f64::from(time_base)
    }
}
