use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::decode::StreamingAudioDecodeHandle;
use crate::demux::{
    apply_direct_manifest_probe_options, audio_stream_sub_capacity, is_hls_stream_source,
    DemuxLiveConfig, DemuxStreamInfo, LivePtsAnchor, SharedPacketDemuxer, SharedPacketMemory,
    StreamCapacityLimits,
};
use crate::error::YtbError;
use crate::ffmpeg::VideoPlaybackHandle;
use crate::model::{AudioTrack, DemuxReconnectSignal, HwDecodeMode, StreamManifest, StreamSource};
use crate::subtitle::subtitle_tracks_from_streams;
use crate::window::WindowPlaybackLink;
use crate::ytdl::{StreamResolver, YtdlDiagnostic, YtdlOptions, YtdlResolver};

use super::LoadedMedia;

#[cfg(windows)]
#[derive(Clone, Default)]
pub(super) struct SharedZeroCopyDevice {
    pub(super) context: Option<crate::render::D3d11SharedDeviceContext>,
    pub(super) provider: Option<crate::render::D3d11DeviceProvider>,
}
#[cfg(not(windows))]
#[derive(Clone, Default)]
pub(super) struct SharedZeroCopyDevice;

pub(super) fn wait_shared_zero_copy_device(
    window_link: &Arc<WindowPlaybackLink>,
    cancel: &AtomicBool,
) -> SharedZeroCopyDevice {
    #[cfg(windows)]
    {
        let context = window_link
            .wait_for_renderer(std::time::Duration::from_secs(2), Some(cancel))
            .map(|renderer| renderer.shared_device_context());
        let weak_link = Arc::downgrade(window_link);
        let provider: Option<crate::render::D3d11DeviceProvider> =
            Some(Arc::new(move |old_generation, cancel_flag| {
                let link = weak_link.upgrade()?;
                link.wait_for_newer_renderer(
                    old_generation,
                    std::time::Duration::from_secs(2),
                    Some(cancel_flag),
                )
                .map(|renderer| renderer.shared_device_context())
            }));
        SharedZeroCopyDevice { context, provider }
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
        VideoPlaybackHandle::start_shared_with_d3d11_and_provider(
            demuxer,
            stream,
            start,
            hwdec,
            cache_capacity_bytes,
            forward_capacity_bytes,
            pts_origin_seconds,
            shared_device.context,
            shared_device.provider,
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
        None,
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
    reconnect_signal: Option<Arc<DemuxReconnectSignal>>,
) -> Result<LoadedMedia, crate::error::YtbError> {
    let input = crate::model::MediaInput::local(path);
    // 非 yt-dlp 経路でも HTTP(S) URL が直接渡されるため、demux 側と同一判定でシグナルを接続する。
    let active_reconnect_signal = crate::demux::is_remote_http_location(&input.location)
        .then_some(reconnect_signal)
        .flatten();
    let opened = match active_reconnect_signal.as_ref() {
        Some(signal) => SharedPacketDemuxer::open_with_selection_and_live(
            input,
            cancel,
            forward_capacity_bytes,
            true,
            true,
            DemuxLiveConfig {
                reconnect_signal: Some(Arc::clone(signal)),
                ..DemuxLiveConfig::default()
            },
        )?,
        None => SharedPacketDemuxer::open(input, cancel, forward_capacity_bytes)?,
    };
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
        demux_reconnect: active_reconnect_signal,
        title,
        subtitles: Vec::new(),
        resolved_manifest: None,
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
    reconnect_signal: Option<Arc<DemuxReconnectSignal>>,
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
                reconnect_signal,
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
        reconnect_signal,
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
        None,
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
    reconnect_signal: Option<Arc<DemuxReconnectSignal>>,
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
        reconnect_signal.clone(),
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
                reconnect_signal,
            )
        }
        result => result,
    }
}

/// `yt-dlp` 解決経路で直接低遅延プローブを有効化できる分離 DASH VOD かを判定する。
/// ライブ配信・HLS・複合ストリーム・単一トラックは対象外とする。
fn should_enable_ytdl_direct_manifest_probe(manifest: &StreamManifest) -> bool {
    if manifest.is_live {
        return false;
    }
    match (&manifest.video, &manifest.audio) {
        (Some(video), Some(audio)) => {
            let same_source_urls = video.url == audio.url && video.headers == audio.headers;
            !same_source_urls && !is_hls_stream_source(video) && !is_hls_stream_source(audio)
        }
        _ => false,
    }
}

/// 分離 DASH の初期シーク（映像/音声 2 本の独立 demuxer）を `std::thread::scope` で並列実行する。
fn seek_separate_demuxers_in_parallel<V, A, RV, RA, E>(
    video_seek: V,
    audio_seek: A,
    on_panic: impl Fn(&'static str) -> E,
) -> Result<(RV, RA), E>
where
    V: FnOnce() -> Result<RV, E> + Send,
    A: FnOnce() -> Result<RA, E> + Send,
    RV: Send,
    RA: Send,
    E: Send,
{
    let (video_res, audio_res) = std::thread::scope(|scope| {
        let video_task = scope.spawn(video_seek);
        let audio_task = scope.spawn(audio_seek);
        (
            video_task
                .join()
                .unwrap_or_else(|_| Err(on_panic("映像初回シークスレッドが異常終了しました"))),
            audio_task
                .join()
                .unwrap_or_else(|_| Err(on_panic("音声初回シークスレッドが異常終了しました"))),
        )
    });
    Ok((video_res?, audio_res?))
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
    reconnect_signal: Option<Arc<DemuxReconnectSignal>>,
) -> Result<LoadedMedia, crate::error::YtbError> {
    let manifest = resolver.resolve(url, format_expression)?;
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
        return Err(crate::error::YtbError::StreamResolution(
            "loadfile がキャンセルされました".to_string(),
        ));
    }
    let direct_manifest_probe = should_enable_ytdl_direct_manifest_probe(&manifest);
    let mut media = load_stream_manifest_with_options(
        &manifest,
        acquire_output_spec,
        start,
        ytdl_options,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        acquire_shared_device,
        direct_manifest_probe,
        before_decoder_init,
        reconnect_signal,
    )?;
    media.resolved_manifest = Some(manifest);
    Ok(media)
}

pub(super) fn should_resolve_with_ytdl(url: &str, enabled: bool) -> bool {
    enabled && (youtube_url_kind(url).is_some() || twitch_url_kind(url).is_some())
}

fn parse_http_url_host_and_path(url: &str) -> Option<(String, &str)> {
    if url.chars().any(char::is_control) {
        return None;
    }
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
    if authority.contains(':')
        && (port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || !matches!(port.parse::<u16>(), Ok(1..=u16::MAX)))
    {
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
    Some((host, path))
}

fn youtube_url_kind(url: &str) -> Option<()> {
    let (host, path) = parse_http_url_host_and_path(url)?;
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

fn twitch_url_kind(url: &str) -> Option<()> {
    const TWITCH_RESERVED_PATHS: &[&str] = &[
        "directory",
        "downloads",
        "settings",
        "search",
        "subscriptions",
        "inventory",
        "wallet",
        "drops",
        "p",
        "u",
        "popout",
        "videos",
        "clip",
        "clips",
        "embed",
        "following",
        "browse",
        "dashboard",
        "moderator",
        "login",
        "signup",
        "logout",
        "activate",
        "payments",
        "friends",
        "messages",
        "turbo",
        "prime",
        "jobs",
        "store",
        "team",
        "collections",
        "subs",
        "security",
    ];
    const CLIPS_RESERVED_PATHS: &[&str] = &[
        "embed",
        "create",
        "directory",
        "settings",
        "search",
        "login",
        "signup",
        "logout",
    ];

    let (host, path) = parse_http_url_host_and_path(url)?;
    let path_no_trailing = path.strip_suffix('/').unwrap_or(path);
    if !path_no_trailing.starts_with('/') {
        return None;
    }
    let segments: Vec<&str> = path_no_trailing[1..].split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }

    let is_valid_login = |login: &str| {
        !login.is_empty()
            && login
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !TWITCH_RESERVED_PATHS
                .iter()
                .any(|reserved| login.eq_ignore_ascii_case(reserved))
    };
    let is_valid_slug = |slug: &str| {
        !slug.is_empty()
            && slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };

    if matches!(host.as_str(), "twitch.tv" | "www.twitch.tv" | "m.twitch.tv") {
        return match segments.as_slice() {
            [login] if is_valid_login(login) => Some(()),
            ["videos", id] if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) => Some(()),
            [login, "clip", slug] if is_valid_login(login) && is_valid_slug(slug) => Some(()),
            _ => None,
        };
    }
    if host == "clips.twitch.tv" {
        return match segments.as_slice() {
            [slug]
                if is_valid_slug(slug)
                    && !CLIPS_RESERVED_PATHS
                        .iter()
                        .any(|reserved| slug.eq_ignore_ascii_case(reserved)) =>
            {
                Some(())
            }
            _ => None,
        };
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
    reconnect_signal: Option<Arc<DemuxReconnectSignal>>,
) -> Result<LoadedMedia, crate::error::YtbError>
where
    F: FnOnce(),
{
    if !manifest.has_media() {
        return Err(crate::error::YtbError::InvalidInput(
            "StreamManifest に映像と音声のどちらもありません".to_string(),
        ));
    }
    let is_live = manifest.is_live;
    let same_source_urls = match (&manifest.video, &manifest.audio) {
        (Some(video), Some(audio)) => video.url == audio.url && video.headers == audio.headers,
        _ => false,
    };
    let build_media_input = |source: &StreamSource, want_video: bool, want_audio: bool| {
        let mut lavf = ytdl_options.lavf_options.clone();
        if direct_manifest_probe {
            apply_direct_manifest_probe_options(&mut lavf, source, want_video, want_audio, is_live);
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
    // ライブ配信では画質変更・403 再解決・respawn 時に現在 time-pos (> 0) が渡されても
    // 過去位置へのシークを行わずライブエッジから再開する（output_blocked 永久ブロックも防止）。
    let effective_start = if is_live { 0.0 } else { start };
    let live_pts_anchor = is_live.then(|| Arc::new(LivePtsAnchor::new(0.0)));
    let demux_live = DemuxLiveConfig {
        is_live,
        live_pts_anchor: live_pts_anchor.clone(),
        reconnect_signal: reconnect_signal.clone(),
    };
    let mut demux_video = None;
    let mut demux_audio = None;
    let mut probed_duration = 0.0_f64;
    if let Some(input) = same_media_input.then(|| video_input.clone()).flatten() {
        let opened = SharedPacketDemuxer::open_with_selection_and_live(
            input,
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
    } else if let (Some(video_input_thread), Some(audio_input_thread)) =
        (video_input.clone(), audio_input.clone())
    {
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
                video_open.join().unwrap_or_else(|_| {
                    Err(YtbError::Ffmpeg(
                        "映像オープンスレッドが異常終了しました".into(),
                    ))
                }),
                audio_open.join().unwrap_or_else(|_| {
                    Err(YtbError::Ffmpeg(
                        "音声オープンスレッドが異常終了しました".into(),
                    ))
                }),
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
            match (&demux_video, &demux_audio) {
                (Some((video_demuxer, _)), Some((Some(audio_demuxer), _))) => {
                    seek_separate_demuxers_in_parallel(
                        || video_demuxer.seek(effective_start),
                        || audio_demuxer.seek(effective_start),
                        |msg| YtbError::Ffmpeg(msg.into()),
                    )?;
                }
                (Some((video_demuxer, _)), _) => {
                    video_demuxer.seek(effective_start)?;
                }
                (_, Some((Some(audio_demuxer), _))) => {
                    audio_demuxer.seek(effective_start)?;
                }
                _ => {}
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
        demux_reconnect: reconnect_signal,
        title: manifest.title.clone(),
        subtitles,
        resolved_manifest: None,
    })
}

fn is_https_no_ctrl(url: &str) -> bool {
    url.starts_with("https://")
        && !url.chars().any(char::is_control)
        && url[8..]
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|authority| !authority.is_empty())
}

fn is_valid_feedback_headers(headers: &std::collections::BTreeMap<String, String>) -> bool {
    headers
        .iter()
        .all(|(k, v)| crate::subtitle::is_valid_header(k, v))
}

fn serialize_feedback_source(source: &StreamSource) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "url".to_string(),
        serde_json::Value::String(source.url.clone()),
    );
    if !source.headers.is_empty() {
        let mut hdrs = serde_json::Map::new();
        for (k, v) in &source.headers {
            hdrs.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        obj.insert("headers".to_string(), serde_json::Value::Object(hdrs));
    }
    if !source.extension.is_empty() {
        obj.insert(
            "ext".to_string(),
            serde_json::Value::String(source.extension.clone()),
        );
    }
    if !source.protocol.is_empty() {
        obj.insert(
            "protocol".to_string(),
            serde_json::Value::String(source.protocol.clone()),
        );
    }
    if !source.codec.is_empty() {
        obj.insert(
            "codec".to_string(),
            serde_json::Value::String(source.codec.clone()),
        );
    }
    if let Some(w) = source.width.filter(|&w| w > 0) {
        obj.insert("width".to_string(), serde_json::Value::from(w));
    }
    if let Some(h) = source.height.filter(|&h| h > 0) {
        obj.insert("height".to_string(), serde_json::Value::from(h));
    }
    if let Some(fps) = source.fps.filter(|f| f.is_finite() && *f > 0.0) {
        if let Some(num) = serde_json::Number::from_f64(fps) {
            obj.insert("fps".to_string(), serde_json::Value::Number(num));
        }
    }
    serde_json::Value::Object(obj)
}

/// 通常 `loadfile` で解決済みの VOD マニフェストを `manifest-resolved` IPC イベントへ変換する。
///
/// 安全条件:
/// - `raw_is_live == Some(false)` かつ `raw_live_status` が `None | Some("not_live" | "was_live")`
/// - 正の有限 `duration_seconds`
/// - 非 HLS かつ `https://` 限定（ヘッダは RFC 7230 `tchar`・制御文字なし）
/// - `resolution_args`（PO Token 等）は絶対に含めない
/// - JSON 1 行長（末尾 `\n` 込み）が `MAX_IPC_MANIFEST_LINE_BYTES`（256 KiB）未満
pub(super) fn build_manifest_resolved_event(
    manifest: &StreamManifest,
) -> Option<serde_json::Value> {
    if manifest.raw_is_live != Some(false) {
        return None;
    }
    if !matches!(
        manifest.raw_live_status.as_deref(),
        None | Some("not_live" | "was_live")
    ) {
        return None;
    }
    if !manifest.duration_seconds.is_finite() || manifest.duration_seconds <= 0.0 {
        return None;
    }
    let format_expr = manifest.format_expression.trim();
    if format_expr.is_empty() {
        return None;
    }
    let source_url = manifest.original_url.trim();
    if !(source_url.starts_with("https://") || source_url.starts_with("http://"))
        || source_url.chars().any(char::is_control)
    {
        return None;
    }
    let video = manifest.video.as_ref()?;
    if is_hls_stream_source(video)
        || !is_https_no_ctrl(&video.url)
        || !is_valid_feedback_headers(&video.headers)
    {
        return None;
    }
    if let Some(audio) = manifest.audio.as_ref() {
        if is_hls_stream_source(audio)
            || !is_https_no_ctrl(&audio.url)
            || !is_valid_feedback_headers(&audio.headers)
        {
            return None;
        }
    }

    let valid_subtitles: Vec<serde_json::Value> = manifest
        .subtitles
        .iter()
        .filter(|sub| is_https_no_ctrl(&sub.url) && is_valid_feedback_headers(&sub.headers))
        .take(crate::protocol::MAX_IPC_MANIFEST_SUBTITLE_TRACKS)
        .map(|sub| {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "url".to_string(),
                serde_json::Value::String(sub.url.clone()),
            );
            obj.insert(
                "language".to_string(),
                serde_json::Value::String(sub.language.clone()),
            );
            obj.insert(
                "extension".to_string(),
                serde_json::Value::String(sub.extension.clone()),
            );
            obj.insert(
                "automatic".to_string(),
                serde_json::Value::Bool(sub.automatic),
            );
            if !sub.headers.is_empty() {
                let mut hdrs = serde_json::Map::new();
                for (k, v) in &sub.headers {
                    hdrs.insert(k.clone(), serde_json::Value::String(v.clone()));
                }
                obj.insert("headers".to_string(), serde_json::Value::Object(hdrs));
            }
            serde_json::Value::Object(obj)
        })
        .collect();

    let video_json = serialize_feedback_source(video);
    let audio_json = manifest.audio.as_ref().map(serialize_feedback_source);
    let mut prev_sub_len = None;
    for cap in [crate::protocol::MAX_IPC_MANIFEST_SUBTITLE_TRACKS, 64, 0] {
        let sub_len = valid_subtitles.len().min(cap);
        if prev_sub_len == Some(sub_len) {
            continue;
        }
        prev_sub_len = Some(sub_len);
        let mut inner = serde_json::Map::new();
        inner.insert("video".to_string(), video_json.clone());
        if let Some(ref audio_val) = audio_json {
            inner.insert("audio".to_string(), audio_val.clone());
        }
        inner.insert(
            "duration_seconds".to_string(),
            serde_json::Value::Number(serde_json::Number::from_f64(manifest.duration_seconds)?),
        );
        inner.insert("is_live".to_string(), serde_json::Value::Bool(false));
        inner.insert("raw_is_live".to_string(), serde_json::Value::Bool(false));
        if let Some(ref status) = manifest.raw_live_status {
            inner.insert(
                "raw_live_status".to_string(),
                serde_json::Value::String(status.clone()),
            );
        }
        inner.insert(
            "subtitles".to_string(),
            serde_json::Value::Array(valid_subtitles[..sub_len].to_vec()),
        );
        inner.insert(
            "title".to_string(),
            serde_json::Value::String(manifest.title.clone()),
        );
        inner.insert(
            "source_url".to_string(),
            serde_json::Value::String(source_url.to_string()),
        );
        let event = serde_json::json!({
            "event": "manifest-resolved",
            "source_url": source_url,
            "format_expression": format_expr,
            "manifest": serde_json::Value::Object(inner),
        });
        if let Ok(encoded) = serde_json::to_vec(&event) {
            if encoded.len() + 1 < crate::protocol::MAX_IPC_MANIFEST_LINE_BYTES {
                return Some(event);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use super::*;

    fn make_stream_source(url: &str, protocol: &str, extension: &str) -> StreamSource {
        StreamSource {
            url: url.to_string(),
            format_id: "test".to_string(),
            protocol: protocol.to_string(),
            extension: extension.to_string(),
            headers: BTreeMap::new(),
            codec: String::new(),
            width: Some(1920),
            height: Some(1080),
            fps: Some(60.0),
        }
    }

    fn make_manifest(
        video: Option<StreamSource>,
        audio: Option<StreamSource>,
        is_live: bool,
    ) -> StreamManifest {
        StreamManifest {
            original_url: "https://www.youtube.com/watch?v=test".to_string(),
            title: "test".to_string(),
            duration_seconds: if is_live { 0.0 } else { 120.0 },
            is_live,
            raw_is_live: Some(is_live),
            raw_live_status: Some(if is_live { "is_live" } else { "not_live" }.to_string()),
            format_expression: "bestvideo+bestaudio".to_string(),
            selected_format_id: String::new(),
            video,
            audio,
            subtitles: Vec::new(),
            expires_at_unix: None,
            resolution_args: Vec::new(),
        }
    }

    #[test]
    fn ytdl_direct_manifest_probe_enabled_only_for_non_live_non_hls_split_dash() {
        let video = make_stream_source(
            "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137",
            "https",
            "mp4",
        );
        let audio = make_stream_source(
            "https://rr1---sn-test.googlevideo.com/videoplayback?itag=251",
            "https",
            "webm",
        );
        let hls = make_stream_source(
            "https://manifest.googlevideo.com/api/manifest/hls_playlist/index.m3u8",
            "m3u8_native",
            "mp4",
        );

        // 非ライブ・非 HLS の分離 DASH では有効
        assert!(should_enable_ytdl_direct_manifest_probe(&make_manifest(
            Some(video.clone()),
            Some(audio.clone()),
            false,
        )));

        // ライブ配信は無効
        assert!(!should_enable_ytdl_direct_manifest_probe(&make_manifest(
            Some(video.clone()),
            Some(audio.clone()),
            true,
        )));

        // 映像または音声が HLS なら無効
        assert!(!should_enable_ytdl_direct_manifest_probe(&make_manifest(
            Some(hls.clone()),
            Some(audio.clone()),
            false,
        )));
        assert!(!should_enable_ytdl_direct_manifest_probe(&make_manifest(
            Some(video.clone()),
            Some(hls),
            false,
        )));

        // 同一 URL の複合ストリームは無効
        assert!(!should_enable_ytdl_direct_manifest_probe(&make_manifest(
            Some(video.clone()),
            Some(video.clone()),
            false,
        )));

        // 単一トラック（映像のみ / 音声のみ）は無効
        assert!(!should_enable_ytdl_direct_manifest_probe(&make_manifest(
            Some(video),
            None,
            false,
        )));
        assert!(!should_enable_ytdl_direct_manifest_probe(&make_manifest(
            None,
            Some(audio),
            false,
        )));
    }

    #[test]
    fn separate_demuxer_initial_seek_executes_in_parallel_and_propagates_errors() {
        // Barrier(2) は両タスクが同時実行されない限り解放されないため、並列実行を厳密に証明できる。
        let barrier = Arc::new(Barrier::new(2));
        let b_video = Arc::clone(&barrier);
        let b_audio = Arc::clone(&barrier);
        let started = Instant::now();
        let result: Result<(u64, u64), &'static str> = seek_separate_demuxers_in_parallel(
            move || {
                b_video.wait();
                std::thread::sleep(Duration::from_millis(40));
                Ok(1)
            },
            move || {
                b_audio.wait();
                std::thread::sleep(Duration::from_millis(40));
                Ok(2)
            },
            |msg| msg,
        );
        assert_eq!(result, Ok((1, 2)));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "並列シークが直列化または異常遅延していないこと"
        );

        let err_video: Result<(u64, u64), &'static str> =
            seek_separate_demuxers_in_parallel(|| Err("video_err"), || Ok(2), |msg| msg);
        assert_eq!(err_video, Err("video_err"));

        let err_audio: Result<(u64, u64), &'static str> =
            seek_separate_demuxers_in_parallel(|| Ok(1), || Err("audio_err"), |msg| msg);
        assert_eq!(err_audio, Err("audio_err"));
    }

    #[test]
    fn twitch_url_01_should_resolve_live_vod_and_clips_and_reject_reserved_or_malformed() {
        for url in [
            "https://twitch.tv/shroud",
            "https://www.twitch.tv/shroud",
            "https://m.twitch.tv/shroud/",
            "https://www.twitch.tv/foo_bar123?referrer=raid",
            "https://twitch.tv/videos/123456789",
            "https://www.twitch.tv/videos/123456789/",
            "https://m.twitch.tv/videos/987654321?t=0h10m0s",
            "https://www.twitch.tv/shroud/clip/FunSlug-abc123_XYZ",
            "https://m.twitch.tv/shroud/clip/FunSlug-abc123_XYZ/",
            "https://clips.twitch.tv/FunSlug-abc123_XYZ",
            "https://clips.twitch.tv/FunSlug-abc123_XYZ/?range=7d",
            "https://www.twitch.tv:443/shroud",
            "http://www.twitch.tv/shroud",
            "HTTPS://WWW.TWITCH.TV/Shroud/",
        ] {
            assert!(should_resolve_with_ytdl(url, true), "受理対象: {url}");
            assert!(
                !should_resolve_with_ytdl(url, false),
                "enabled=false 時は拒否: {url}"
            );
        }

        for url in [
            // ルート・予約パス
            "https://www.twitch.tv/",
            "https://www.twitch.tv",
            "https://www.twitch.tv/directory",
            "https://www.twitch.tv/directory/",
            "https://www.twitch.tv/directory/following",
            "https://www.twitch.tv/downloads",
            "https://www.twitch.tv/settings",
            "https://www.twitch.tv/search",
            "https://www.twitch.tv/subscriptions",
            "https://www.twitch.tv/inventory",
            "https://www.twitch.tv/wallet",
            "https://www.twitch.tv/drops",
            "https://www.twitch.tv/drops/campaigns",
            "https://www.twitch.tv/p/about",
            "https://www.twitch.tv/u/someone/profile",
            "https://www.twitch.tv/popout/shroud/chat",
            "https://www.twitch.tv/videos",
            "https://www.twitch.tv/videos/",
            "https://www.twitch.tv/videos/notdigits",
            "https://www.twitch.tv/shroud/clip",
            "https://www.twitch.tv/shroud/clip/",
            "https://www.twitch.tv/shroud/clip/slug/extra",
            "https://www.twitch.tv/shroud/videos",
            "https://www.twitch.tv/shroud/about",
            "https://www.twitch.tv/p/clip/slug",
            "https://www.twitch.tv/SETTINGS",
            "https://clips.twitch.tv/",
            "https://clips.twitch.tv/embed",
            "https://clips.twitch.tv/Embed?clip=abc",
            "https://clips.twitch.tv/create",
            "https://clips.twitch.tv/slug/extra",
            // 二重スラッシュ・不正ホスト・スキーム
            "https://www.twitch.tv/shroud//",
            "https://www.twitch.tv//shroud",
            "https://evil-twitch.tv/shroud",
            "https://twitch.tv.evil/shroud",
            "https://clips.twitch.tv.evil/slug",
            "https://dashboard.twitch.tv/u/foo",
            "ftp://www.twitch.tv/shroud",
            "https://evil.example\\.twitch.tv/shroud",
            // 制御文字・userinfo(@)・不正ポート
            "https://www.twitch.tv/shroud\n",
            "https://www.twitch.tv/shroud\r\n",
            "https://www.twitch.tv/shroud\0",
            "https://www.twitch.tv/shroud?a=1\tb=2",
            "https://user@www.twitch.tv/shroud",
            "https://user:pass@clips.twitch.tv/slug",
            "https://www.twitch.tv:/shroud",
            "https://www.twitch.tv:abc/shroud",
            "https://www.twitch.tv:0/shroud",
            "https://www.twitch.tv:65536/shroud",
            "https://www.twitch.tv:99999/shroud",
        ] {
            assert!(!should_resolve_with_ytdl(url, true), "拒否対象: {url}");
        }
    }
}
