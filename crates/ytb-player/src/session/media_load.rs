use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::decode::StreamingAudioDecodeHandle;
use crate::demux::{
    apply_direct_manifest_probe_options, audio_stream_sub_capacity, DemuxLiveConfig,
    DemuxStreamInfo, LivePtsAnchor, SharedPacketDemuxer, SharedPacketMemory, StreamCapacityLimits,
};
use crate::ffmpeg::VideoPlaybackHandle;
use crate::model::{AudioTrack, HwDecodeMode, StreamManifest, StreamSource};
use crate::subtitle::subtitle_tracks_from_streams;
use crate::window::WindowPlaybackLink;
use crate::ytdl::{StreamResolver, YtdlDiagnostic, YtdlOptions, YtdlResolver};

use super::LoadedMedia;

#[cfg(windows)]
pub(super) type SharedZeroCopyDevice = Option<crate::render::D3d11SharedDeviceContext>;
#[cfg(not(windows))]
#[derive(Clone, Default)]
pub(super) struct SharedZeroCopyDevice;

pub(super) fn wait_shared_zero_copy_device(
    window_link: &WindowPlaybackLink,
    cancel: &AtomicBool,
) -> SharedZeroCopyDevice {
    #[cfg(windows)]
    {
        window_link
            .wait_for_renderer(std::time::Duration::from_secs(2), Some(cancel))
            .map(|renderer| renderer.shared_device_context())
    }
    #[cfg(not(windows))]
    {
        let _ = (window_link, cancel);
        SharedZeroCopyDevice
    }
}

#[allow(clippy::too_many_arguments)]
fn start_video_handle_shared(
    demuxer: Arc<SharedPacketDemuxer>,
    stream: DemuxStreamInfo,
    start: f64,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    pts_origin_seconds: Option<f64>,
    shared_device: SharedZeroCopyDevice,
) -> Result<VideoPlaybackHandle, crate::error::YtbError> {
    #[cfg(windows)]
    {
        VideoPlaybackHandle::start_shared_with_d3d11(
            demuxer,
            stream,
            start,
            hwdec,
            cache_capacity_bytes,
            forward_capacity_bytes,
            pts_origin_seconds,
            shared_device,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = shared_device;
        VideoPlaybackHandle::start_shared(
            demuxer,
            stream,
            start,
            hwdec,
            cache_capacity_bytes,
            forward_capacity_bytes,
            pts_origin_seconds,
        )
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(super) fn load_media_file_with_device(
    path: &Path,
    output_spec: crate::model::AudioSpec,
    start: f64,
    cancel: Option<Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    shared_device: SharedZeroCopyDevice,
) -> Result<LoadedMedia, crate::error::YtbError> {
    load_media_file_lazy(
        path,
        &|| output_spec,
        start,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        &|| shared_device.clone(),
        &|| {},
    )
}

#[allow(clippy::too_many_arguments)]
fn load_media_file_lazy(
    path: &Path,
    acquire_output_spec: &dyn Fn() -> crate::model::AudioSpec,
    start: f64,
    cancel: Option<Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    acquire_shared_device: &dyn Fn() -> SharedZeroCopyDevice,
    before_decoder_init: &dyn Fn(),
) -> Result<LoadedMedia, crate::error::YtbError> {
    let input = crate::model::MediaInput::local(path);
    let opened = SharedPacketDemuxer::open(input, cancel, forward_capacity_bytes)?;
    let has_audio = opened.audio.is_some();
    let has_video = opened.video.is_some();
    if !has_audio && !has_video {
        return Err(crate::error::YtbError::InvalidInput(format!(
            "音声ストリームと映像ストリームがありません: {}",
            path.display()
        )));
    }
    let duration_probe = opened.duration_seconds;
    let demuxer = opened.demuxer;
    if start > 0.0 {
        demuxer.seek(start)?;
    }
    // 旧デコーダ・旧デマクサの回収を新規 D3D11VA/音声デコーダ初期化より前に完了させ、
    // 単一 ID3D11Device やメモリ上限との競合を構造的に排除する。
    before_decoder_init();
    let streaming_audio = opened
        .audio
        .map(|stream| {
            let output_spec = acquire_output_spec();
            StreamingAudioDecodeHandle::start_shared(
                Arc::clone(&demuxer),
                stream,
                output_spec,
                start,
                duration_probe,
                None,
            )
            .map(Arc::new)
        })
        .transpose()?;
    let video = opened
        .video
        .map(|stream| {
            let shared_device = acquire_shared_device();
            start_video_handle_shared(
                demuxer,
                stream,
                start,
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                None,
                shared_device,
            )
            .map(Arc::new)
        })
        .transpose()?;
    let audio_duration = streaming_audio
        .as_ref()
        .map(|handle| handle.duration_seconds())
        .unwrap_or(0.0);
    let video_duration = if has_video { duration_probe } else { 0.0 };
    let title = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_string)
        .unwrap_or_default();
    let audio_track = streaming_audio.as_ref().map(|handle| AudioTrack {
        spec: handle.output_spec(),
        samples: Vec::new(),
        duration: audio_duration,
        title: title.clone(),
    });
    Ok(LoadedMedia {
        audio_track,
        streaming_audio,
        video,
        duration: audio_duration.max(video_duration),
        is_live: false,
        live_pts_anchor: None,
        title,
        subtitles: Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn load_media_target_with_diagnostics(
    url: &str,
    acquire_output_spec: &dyn Fn() -> crate::model::AudioSpec,
    start: f64,
    ytdl_options: &YtdlOptions,
    format_expression: &str,
    cancel: Option<Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    acquire_shared_device: &dyn Fn() -> SharedZeroCopyDevice,
    before_decoder_init: &dyn Fn(),
) -> (
    Result<LoadedMedia, crate::error::YtbError>,
    Vec<YtdlDiagnostic>,
) {
    if !should_resolve_with_ytdl(url, ytdl_options.enabled) {
        return (
            load_media_file_lazy(
                Path::new(url),
                acquire_output_spec,
                start,
                cancel,
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                acquire_shared_device,
                before_decoder_init,
            ),
            Vec::new(),
        );
    }
    let resolver = match cancel.clone() {
        Some(cancel) => YtdlResolver::with_cancel(ytdl_options.clone(), cancel),
        None => YtdlResolver::new(ytdl_options.clone()),
    };
    let result = load_media_target_with_resolver_lazy(
        url,
        acquire_output_spec,
        start,
        ytdl_options,
        format_expression,
        &resolver,
        cancel.as_ref(),
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        acquire_shared_device,
        before_decoder_init,
    );
    (result, resolver.take_diagnostics())
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(super) fn load_media_target_with_resolver_and_device_hook(
    url: &str,
    output_spec: crate::model::AudioSpec,
    start: f64,
    ytdl_options: &YtdlOptions,
    format_expression: &str,
    resolver: &dyn StreamResolver,
    cancel: Option<&Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    shared_device: SharedZeroCopyDevice,
    before_decoder_init: &dyn Fn(),
) -> Result<LoadedMedia, crate::error::YtbError> {
    load_media_target_with_resolver_lazy(
        url,
        &|| output_spec,
        start,
        ytdl_options,
        format_expression,
        resolver,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        &|| shared_device.clone(),
        before_decoder_init,
    )
}

#[allow(clippy::too_many_arguments)]
fn load_media_target_with_resolver_lazy(
    url: &str,
    acquire_output_spec: &dyn Fn() -> crate::model::AudioSpec,
    start: f64,
    ytdl_options: &YtdlOptions,
    format_expression: &str,
    resolver: &dyn StreamResolver,
    cancel: Option<&Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    acquire_shared_device: &dyn Fn() -> SharedZeroCopyDevice,
    before_decoder_init: &dyn Fn(),
) -> Result<LoadedMedia, crate::error::YtbError> {
    let first = load_resolved_media_once(
        url,
        acquire_output_spec,
        start,
        ytdl_options,
        format_expression,
        resolver,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        acquire_shared_device,
        before_decoder_init,
    );
    match first {
        Err(error) if error.is_http_forbidden() => {
            tracing::warn!("ストリーム URL が 403 を返したため 1 回だけ再解決する");
            load_resolved_media_once(
                url,
                acquire_output_spec,
                start,
                ytdl_options,
                format_expression,
                resolver,
                cancel,
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                acquire_shared_device,
                before_decoder_init,
            )
        }
        result => result,
    }
}

#[allow(clippy::too_many_arguments)]
fn load_resolved_media_once(
    url: &str,
    acquire_output_spec: &dyn Fn() -> crate::model::AudioSpec,
    start: f64,
    ytdl_options: &YtdlOptions,
    format_expression: &str,
    resolver: &dyn StreamResolver,
    cancel: Option<&Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    acquire_shared_device: &dyn Fn() -> SharedZeroCopyDevice,
    before_decoder_init: &dyn Fn(),
) -> Result<LoadedMedia, crate::error::YtbError> {
    let manifest = resolver.resolve(url, format_expression)?;
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
        return Err(crate::error::YtbError::StreamResolution(
            "loadfile がキャンセルされました".to_string(),
        ));
    }
    load_stream_manifest_with_options(
        &manifest,
        acquire_output_spec,
        start,
        ytdl_options,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        acquire_shared_device,
        false,
        before_decoder_init,
    )
}

pub(super) fn should_resolve_with_ytdl(url: &str, enabled: bool) -> bool {
    enabled && youtube_url_kind(url).is_some()
}

fn youtube_url_kind(url: &str) -> Option<()> {
    let bytes = url.as_bytes();
    let rest = if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        &url[8..]
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        &url[7..]
    } else {
        return None;
    };
    let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
    if authority.contains(':') && (port.is_empty() || !port.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return None;
    }
    let path = rest[end..].split(['?', '#']).next().unwrap_or("");
    let youtube_host = host == "youtube.com" || host.ends_with(".youtube.com");
    let shorts_path = path.starts_with("/shorts/") && path.len() > "/shorts/".len();
    if youtube_host && (path == "/watch" || path.starts_with("/watch/") || shorts_path) {
        return Some(());
    }
    if host == "youtu.be" && path.len() > 1 && path.starts_with('/') {
        return Some(());
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn load_stream_manifest_with_options<F>(
    manifest: &StreamManifest,
    acquire_output_spec: &dyn Fn() -> crate::model::AudioSpec,
    start: f64,
    ytdl_options: &YtdlOptions,
    cancel: Option<&Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    acquire_shared_device: &dyn Fn() -> SharedZeroCopyDevice,
    direct_manifest_probe: bool,
    before_decoder_init: F,
) -> Result<LoadedMedia, crate::error::YtbError>
where
    F: FnOnce(),
{
    if !manifest.has_media() {
        return Err(crate::error::YtbError::InvalidInput(
            "StreamManifest に映像と音声のどちらもありません".to_string(),
        ));
    }
    let same_source_urls = match (&manifest.video, &manifest.audio) {
        (Some(video), Some(audio)) => video.url == audio.url && video.headers == audio.headers,
        _ => false,
    };
    let build_media_input = |source: &StreamSource, want_video: bool, want_audio: bool| {
        let mut lavf = ytdl_options.lavf_options.clone();
        if direct_manifest_probe {
            apply_direct_manifest_probe_options(&mut lavf, source, want_video, want_audio);
        }
        source.to_media_input(&lavf)
    };
    let video_input = manifest
        .video
        .as_ref()
        .map(|source| build_media_input(source, true, same_source_urls));
    let audio_input = manifest
        .audio
        .as_ref()
        .map(|source| build_media_input(source, same_source_urls, true));
    let same_media_input = same_source_urls && video_input.is_some() && audio_input.is_some();
    let is_live = manifest.is_live;
    // ライブ配信では画質変更・403 再解決・respawn 時に現在 time-pos (> 0) が渡されても
    // 過去位置へのシークを行わずライブエッジから再開する（output_blocked 永久ブロックも防止）。
    let effective_start = if is_live { 0.0 } else { start };
    let live_pts_anchor = is_live.then(|| Arc::new(LivePtsAnchor::new(0.0)));
    let demux_live = DemuxLiveConfig {
        is_live,
        live_pts_anchor: live_pts_anchor.clone(),
    };
    let mut demux_video = None;
    let mut demux_audio = None;
    let mut probed_duration = 0.0_f64;
    if same_media_input {
        let opened = SharedPacketDemuxer::open_with_selection_and_live(
            video_input.clone().expect("same input checked"),
            cancel.cloned(),
            forward_capacity_bytes,
            true,
            true,
            demux_live.clone(),
        )?;
        probed_duration = opened.duration_seconds;
        demux_video = Some((opened.demuxer, opened.video));
        demux_audio = opened
            .audio
            .map(|audio| (None::<Arc<SharedPacketDemuxer>>, audio));
    } else if video_input.is_some() && audio_input.is_some() {
        let video_input_thread = video_input.clone().expect("video input checked");
        let audio_input_thread = audio_input.clone().expect("audio input checked");
        let video_cancel = cancel.cloned();
        let audio_cancel = cancel.cloned();
        let video_live = demux_live.clone();
        let audio_live = demux_live.clone();
        // DASH 分離ストリーム間で単一 SharedPacketMemory（総上限 forward_capacity_bytes）を共有し、
        // 音声ストリーム単体は 2 MiB（または予算の 1/8）以下に抑えつつ、映像側の上限を
        // 総上限 - 音声予約枠 に制限して映像先読みによる音声飢餓デッドロックを防ぐ。
        let shared_memory = Arc::new(SharedPacketMemory::new(forward_capacity_bytes));
        let video_memory = Arc::clone(&shared_memory);
        let audio_memory = Arc::clone(&shared_memory);
        let audio_reserve = audio_stream_sub_capacity(forward_capacity_bytes);
        let audio_sub_limit = Some(audio_reserve);
        let video_sub_limit = Some(forward_capacity_bytes.saturating_sub(audio_reserve).max(1));
        let (video_opened, audio_opened) = std::thread::scope(|scope| {
            let video_open = scope.spawn(|| {
                SharedPacketDemuxer::open_with_selection_and_memory(
                    video_input_thread,
                    video_cancel,
                    forward_capacity_bytes,
                    video_memory,
                    true,
                    false,
                    StreamCapacityLimits {
                        video: video_sub_limit,
                        audio: None,
                    },
                    video_live,
                )
            });
            let audio_open = scope.spawn(|| {
                SharedPacketDemuxer::open_with_selection_and_memory(
                    audio_input_thread,
                    audio_cancel,
                    forward_capacity_bytes,
                    audio_memory,
                    false,
                    true,
                    StreamCapacityLimits {
                        video: None,
                        audio: audio_sub_limit,
                    },
                    audio_live,
                )
            });
            (
                video_open.join().expect("video open thread panicked"),
                audio_open.join().expect("audio open thread panicked"),
            )
        });
        let video_opened = video_opened?;
        let audio_opened = audio_opened?;
        probed_duration = video_opened
            .duration_seconds
            .max(audio_opened.duration_seconds);
        demux_video = Some((video_opened.demuxer, video_opened.video));
        demux_audio = audio_opened
            .audio
            .map(|audio| (Some(audio_opened.demuxer), audio));
    } else if let Some(input) = video_input.clone() {
        let opened = SharedPacketDemuxer::open_with_selection_and_live(
            input,
            cancel.cloned(),
            forward_capacity_bytes,
            true,
            false,
            demux_live.clone(),
        )?;
        probed_duration = opened.duration_seconds;
        demux_video = Some((opened.demuxer, opened.video));
    } else if let Some(input) = audio_input.clone() {
        let opened = SharedPacketDemuxer::open_with_selection_and_live(
            input,
            cancel.cloned(),
            forward_capacity_bytes,
            false,
            true,
            demux_live,
        )?;
        probed_duration = opened.duration_seconds;
        demux_audio = opened.audio.map(|audio| (Some(opened.demuxer), audio));
    }

    // 同一 URL では video/audio handle が 1 本の demuxer を共有する。
    // separate streams では上で 2 本の avformat open を並列実行済み。
    let shared_demuxer_for_both = if same_media_input {
        demux_video.as_ref().map(|(demuxer, _)| Arc::clone(demuxer))
    } else {
        None
    };
    if effective_start > 0.0 {
        if let Some(demuxer) = &shared_demuxer_for_both {
            demuxer.seek(effective_start)?;
        } else {
            if let Some((demuxer, _)) = &demux_video {
                demuxer.seek(effective_start)?;
            }
            if let Some((Some(demuxer), _)) = &demux_audio {
                demuxer.seek(effective_start)?;
            }
        }
    }
    // ライブ配信は共有 LivePtsAnchor で初回到達パケットから遅延確定するため、
    // プローブ時の stream.start_time 固定オフセットは使用しない。
    let live_pts_origin = None;
    let video_fps_hint = manifest.video.as_ref().and_then(|v| v.fps);
    // 旧デコーダ・旧デマクサの回収を新規 D3D11VA/音声デコーダ初期化より前に完了させ、
    // 単一 ID3D11Device やメモリ上限との競合を構造的に排除する。
    before_decoder_init();
    let video = demux_video
        .and_then(|(demuxer, stream)| {
            stream.map(|mut stream| {
                stream.fps_hint = video_fps_hint;
                let shared_device = acquire_shared_device();
                start_video_handle_shared(
                    demuxer,
                    stream,
                    effective_start,
                    hwdec,
                    cache_capacity_bytes,
                    forward_capacity_bytes,
                    live_pts_origin,
                    shared_device,
                )
                .map(Arc::new)
            })
        })
        .transpose()?;
    let streaming_audio = demux_audio
        .and_then(|(separate_demuxer, stream)| {
            let demuxer = shared_demuxer_for_both.or(separate_demuxer)?;
            let output_spec = acquire_output_spec();
            Some(
                StreamingAudioDecodeHandle::start_shared(
                    demuxer,
                    stream,
                    output_spec,
                    effective_start,
                    if is_live { 0.0 } else { probed_duration },
                    live_pts_origin,
                )
                .map(Arc::new),
            )
        })
        .transpose()?;
    let duration = if is_live {
        0.0
    } else if manifest.duration_seconds.is_finite() && manifest.duration_seconds > 0.0 {
        manifest.duration_seconds
    } else {
        probed_duration.max(0.0)
    };
    let audio_track = streaming_audio.as_ref().map(|handle| AudioTrack {
        spec: handle.output_spec(),
        samples: Vec::new(),
        duration,
        title: manifest.title.clone(),
    });
    let subtitles = subtitle_tracks_from_streams(&manifest.subtitles);
    Ok(LoadedMedia {
        audio_track,
        streaming_audio,
        video,
        duration,
        is_live,
        live_pts_anchor,
        title: manifest.title.clone(),
        subtitles,
    })
}
