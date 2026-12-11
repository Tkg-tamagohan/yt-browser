use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{broadcast, watch, Notify};

use crate::audio::{AudioSink, AudioSinkHandle, PlaybackShared};
use crate::decode::StreamingAudioDecodeHandle;
use crate::demux::{
    apply_direct_manifest_probe_options, audio_stream_sub_capacity, DemuxStreamInfo,
    SharedPacketDemuxer, SharedPacketMemory, StreamCapacityLimits, DEFAULT_DEMUXER_MAX_BYTES,
};
use crate::error::is_http_forbidden_message;
use crate::ffmpeg::VideoPlaybackHandle;
use crate::hdr::{HdrTransfer, ToneMapping, YuvColorSpace};
use crate::model::{
    AudioTrack, HwDecodeMode, PlaybackControl, StreamManifest, StreamSource, SubtitleStream,
};
use crate::protocol::{
    end_file_event, property_change_event, simple_event, CommandRequest, CommandResponse,
};
use crate::render::GpuYuvRenderer;
use crate::subtitle::{subtitle_tracks_from_streams, SubtitleRenderer, SubtitleTrack};
use crate::window::{parse_geometry, WindowPlaybackLink, WindowPropertyValue};
use crate::ytdl::{
    redact_manifest_error_text, validate_stream_manifest_security, StreamResolver, YtdlDiagnostic,
    YtdlOptions, YtdlResolver,
};

const OBSERVABLE_PROPERTIES: &[&str] = &[
    "mpv-version",
    "time-pos",
    "duration",
    "pause",
    "volume",
    "eof-reached",
    "audio-device",
    "speed",
    "paused-for-cache",
    "media-title",
    "video-params",
    "video-out-params",
    "track-list",
    "sid",
    "ytdl-format",
    "ab-loop-a",
    "ab-loop-b",
    "fullscreen",
    "window-maximized",
    "window-id",
    "geometry",
    "ontop",
    "border",
    "tone-mapping",
    "hdr-compute-peak",
    "hwdec",
    "frame-drop-count",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidSelection {
    Auto,
    No,
    Track(u64),
}

/// IPC クライアントへ配信する内部イベント。
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Broadcast(Value),
    Targeted { client_id: u64, value: Value },
}

/// 1 コマンドの応答と、応答後に順序付けて送るイベント。
pub struct CommandOutcome {
    pub response: CommandResponse,
    pub events: Vec<SessionEvent>,
    pub shutdown: bool,
}

struct LoadedMedia {
    audio_track: Option<AudioTrack>,
    streaming_audio: Option<Arc<StreamingAudioDecodeHandle>>,
    video: Option<Arc<VideoPlaybackHandle>>,
    duration: f64,
    title: String,
    subtitles: Vec<SubtitleTrack>,
}

#[derive(Debug, Deserialize)]
struct IpcStreamSource {
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default, alias = "extension")]
    ext: String,
    #[serde(default)]
    protocol: String,
    #[serde(default)]
    codec: String,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    fps: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct IpcSubtitleSource {
    url: String,
    #[serde(default)]
    language: String,
    #[serde(default)]
    extension: String,
    #[serde(default)]
    automatic: bool,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct IpcStreamManifest {
    video: IpcStreamSource,
    audio: Option<IpcStreamSource>,
    duration_seconds: Option<f64>,
    #[serde(default)]
    subtitles: Vec<IpcSubtitleSource>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    source_url: Option<String>,
}

fn ipc_source_to_stream_source(source: IpcStreamSource) -> StreamSource {
    StreamSource {
        url: source.url,
        format_id: String::new(),
        protocol: source.protocol,
        extension: source.ext,
        headers: source.headers,
        codec: source.codec,
        width: source.width.filter(|&v| v > 0),
        height: source.height.filter(|&v| v > 0),
        fps: source.fps.filter(|v| v.is_finite() && *v > 0.0),
    }
}

fn manifest_failure_diagnostics(error: &str) -> Vec<YtdlDiagnostic> {
    let sanitized = redact_manifest_error_text(error);
    vec![
        YtdlDiagnostic {
            level: "error".to_string(),
            text: format!("ERROR: load-manifest failed: {sanitized}\n"),
        },
        YtdlDiagnostic {
            level: "error".to_string(),
            text: "youtube-dl failed\n".to_string(),
        },
    ]
}

fn parse_ipc_stream_manifest(value: &Value) -> Result<StreamManifest, String> {
    let parsed: IpcStreamManifest = if let Some(text) = value.as_str() {
        serde_json::from_str(text)
            .map_err(|error| format!("manifest JSON を解釈できません: {error}"))?
    } else {
        serde_json::from_value(value.clone())
            .map_err(|error| format!("manifest JSON を解釈できません: {error}"))?
    };
    if !parsed
        .duration_seconds
        .is_none_or(|duration| duration.is_finite() && duration >= 0.0)
    {
        return Err("duration_seconds は 0 以上の有限値である必要があります".to_string());
    }
    let validated_source_url = match parsed
        .source_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        Some(url) => {
            if !(url.starts_with("https://") || url.starts_with("http://"))
                || url.chars().any(char::is_control)
            {
                return Err(
                    "source_url は制御文字を含まない http/https である必要があります".to_string(),
                );
            }
            Some(url.to_string())
        }
        None => None,
    };
    let manifest = StreamManifest {
        original_url: validated_source_url.unwrap_or_else(|| parsed.video.url.clone()),
        title: parsed.title,
        duration_seconds: parsed.duration_seconds.unwrap_or(0.0),
        format_expression: String::new(),
        selected_format_id: String::new(),
        video: Some(ipc_source_to_stream_source(parsed.video)),
        audio: parsed.audio.map(ipc_source_to_stream_source),
        subtitles: parsed
            .subtitles
            .into_iter()
            .map(|subtitle| SubtitleStream {
                url: subtitle.url,
                language: subtitle.language,
                extension: subtitle.extension,
                automatic: subtitle.automatic,
                headers: subtitle.headers,
            })
            .collect(),
        expires_at_unix: None,
        resolution_args: Vec::new(),
    };
    validate_stream_manifest_security(&manifest).map_err(|error| error.to_string())?;
    const MAX_IPC_MANIFEST_SUBTITLE_TRACKS: usize = 128;
    if manifest.subtitles.len() > MAX_IPC_MANIFEST_SUBTITLE_TRACKS {
        return Err(format!(
            "字幕トラック数が上限 {MAX_IPC_MANIFEST_SUBTITLE_TRACKS} を超えています"
        ));
    }
    Ok(manifest)
}

struct SessionCore {
    observers: HashMap<u64, Vec<(u64, String)>>,
    log_levels: HashMap<u64, String>,
    playback: Option<Arc<PlaybackShared>>,
    sink_handle: Option<AudioSinkHandle>,
    streaming_audio: Option<Arc<StreamingAudioDecodeHandle>>,
    video: Option<Arc<VideoPlaybackHandle>>,
    duration: Option<f64>,
    title: Option<String>,
    pause: bool,
    volume: f64,
    speed: f64,
    audio_device: String,
    eof_reached: bool,
    paused_for_cache: bool,
    generation: u64,
    last_time_pos: Option<f64>,
    last_frame_drop_count: Option<u64>,
    last_pixel_format: Option<&'static str>,
    fallback_base: f64,
    fallback_started: Instant,
    seek_seq: u64,
    seek_in_progress: bool,
    ytdl_format: String,
    ytdl_raw_options: Vec<String>,
    source_url: Option<String>,
    stream_retry_used: bool,
    active_load_cancel: Option<Arc<AtomicBool>>,
    ab_loop_a: Option<f64>,
    ab_loop_b: Option<f64>,
    subtitles: Vec<SubtitleTrack>,
    sid: SidSelection,
    tone_mapping: ToneMapping,
    hdr_compute_peak: bool,
    hwdec: HwDecodeMode,
    demuxer_max_bytes: Option<u64>,
    demuxer_max_back_bytes: Option<u64>,
    wheel_volume_delta: f64,
}

fn color_matrix_name(color_space: YuvColorSpace) -> &'static str {
    match color_space {
        YuvColorSpace::Bt601 => "bt601",
        YuvColorSpace::Bt709 => "bt709",
        YuvColorSpace::Bt2020 => "bt2020nc",
    }
}

fn transfer_name(transfer: HdrTransfer) -> &'static str {
    match transfer {
        HdrTransfer::Sdr => "bt709",
        HdrTransfer::Pq => "pq",
        HdrTransfer::Hlg => "hlg",
    }
}

/// 再生状態、observer 登録、非同期 loadfile を束ねる最小セッション。
pub struct PlayerSession {
    core: Mutex<SessionCore>,
    event_tx: broadcast::Sender<SessionEvent>,
    shutdown_tx: watch::Sender<bool>,
    sink: Arc<dyn AudioSink>,
    keep_open: bool,
    window_link: Arc<WindowPlaybackLink>,
    playback_operation: Mutex<()>,
    previous_teardown: Mutex<Option<JoinHandle<()>>>,
    screenshot_operation: Mutex<()>,
    offscreen_renderer: Mutex<Option<GpuYuvRenderer>>,
    input_worker_started: AtomicBool,
    state_notify: Arc<Notify>,
    next_client_id: AtomicU64,
    ytdl_options: YtdlOptions,
}

impl PlayerSession {
    pub fn new(
        sink: Arc<dyn AudioSink>,
        keep_open: bool,
        volume: f64,
        speed: f64,
        audio_device: String,
    ) -> Arc<Self> {
        Self::new_with_ytdl(
            sink,
            keep_open,
            volume,
            speed,
            audio_device,
            YtdlOptions::default(),
        )
    }

    pub fn new_with_ytdl(
        sink: Arc<dyn AudioSink>,
        keep_open: bool,
        volume: f64,
        speed: f64,
        audio_device: String,
        ytdl_options: YtdlOptions,
    ) -> Arc<Self> {
        let (event_tx, _) = broadcast::channel(256);
        let (shutdown_tx, _) = watch::channel(false);
        let speed = if speed.is_finite() && speed > 0.0 {
            speed.clamp(0.1, 16.0)
        } else {
            1.0
        };
        let state_notify = Arc::new(Notify::new());
        let window_link = Arc::new(WindowPlaybackLink::new());
        window_link.set_session_notify(Some({
            let state_notify = Arc::clone(&state_notify);
            Arc::new(move || state_notify.notify_one())
        }));
        Arc::new(Self {
            core: Mutex::new(SessionCore {
                observers: HashMap::new(),
                log_levels: HashMap::new(),
                playback: None,
                sink_handle: None,
                streaming_audio: None,
                video: None,
                duration: None,
                title: None,
                pause: false,
                volume,
                speed,
                audio_device,
                eof_reached: false,
                paused_for_cache: false,
                generation: 0,
                last_time_pos: None,
                last_frame_drop_count: None,
                last_pixel_format: None,
                fallback_base: 0.0,
                fallback_started: Instant::now(),
                seek_seq: 0,
                seek_in_progress: false,
                ytdl_format: ytdl_options.format_expression.clone(),
                ytdl_raw_options: ytdl_options.raw_options.clone(),
                source_url: None,
                stream_retry_used: false,
                active_load_cancel: None,
                ab_loop_a: None,
                ab_loop_b: None,
                subtitles: Vec::new(),
                sid: SidSelection::Auto,
                tone_mapping: ToneMapping::Clip,
                hdr_compute_peak: false,
                hwdec: HwDecodeMode::No,
                demuxer_max_bytes: None,
                demuxer_max_back_bytes: None,
                wheel_volume_delta: 5.0,
            }),
            event_tx,
            shutdown_tx,
            sink,
            keep_open,
            window_link,
            playback_operation: Mutex::new(()),
            previous_teardown: Mutex::new(None),
            screenshot_operation: Mutex::new(()),
            offscreen_renderer: Mutex::new(None),
            input_worker_started: AtomicBool::new(false),
            state_notify,
            next_client_id: AtomicU64::new(1),
            ytdl_options,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.event_tx.subscribe()
    }

    pub fn window_link(&self) -> Arc<WindowPlaybackLink> {
        Arc::clone(&self.window_link)
    }

    /// 起動引数で与えられた HDR 変換設定を IPC 状態と窓描画へ反映する。
    pub fn configure_hdr_options(&self, tone_mapping: ToneMapping, hdr_compute_peak: bool) {
        {
            let mut core = self.core.lock().expect("session core poisoned");
            core.tone_mapping = tone_mapping;
            core.hdr_compute_peak = hdr_compute_peak;
        }
        self.window_link
            .set_hdr_options(tone_mapping, hdr_compute_peak);
        if let Some(video) = self
            .core
            .lock()
            .expect("session core poisoned")
            .video
            .as_ref()
        {
            video.shared().set_hdr_compute_peak(hdr_compute_peak);
        }
        self.notify_state_change();
    }

    /// 起動引数で与えられた hwdec 方針を保持する。
    pub fn configure_hwdec(&self, hwdec: HwDecodeMode) {
        self.core.lock().expect("session core poisoned").hwdec = hwdec;
    }

    /// mpv 互換の demuxer/cache 上限とホイール音量刻みを保持する。
    /// demuxer-max-back-bytes は逆コマ送りフレームキャッシュの保持上限へ使う。
    pub fn configure_cache_options(
        &self,
        demuxer_max_bytes: Option<u64>,
        demuxer_max_back_bytes: Option<u64>,
        wheel_volume_delta: f64,
    ) {
        let mut core = self.core.lock().expect("session core poisoned");
        core.demuxer_max_bytes = demuxer_max_bytes;
        core.demuxer_max_back_bytes = demuxer_max_back_bytes;
        core.wheel_volume_delta = wheel_volume_delta.clamp(1.0, 20.0);
        drop(core);
        self.notify_state_change();
    }

    pub fn cache_options(&self) -> (Option<u64>, Option<u64>, f64) {
        let core = self.core.lock().expect("session core poisoned");
        (
            core.demuxer_max_bytes,
            core.demuxer_max_back_bytes,
            core.wheel_volume_delta,
        )
    }

    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn register_client(&self) -> u64 {
        self.next_client_id.fetch_add(1, Ordering::SeqCst)
    }

    pub fn unregister_client(&self, client_id: u64) {
        let mut core = self.core.lock().expect("session core poisoned");
        core.observers.remove(&client_id);
        core.log_levels.remove(&client_id);
    }

    fn start_window_input_worker(self: &Arc<Self>) {
        if self.input_worker_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let (notify_tx, notify_rx) = std::sync::mpsc::sync_channel::<()>(1);
        self.window_link.set_input_notify(Some(Arc::new(move || {
            let _ = notify_tx.try_send(());
        })));
        let session = Arc::downgrade(self);
        let shutdown = self.shutdown_receiver();
        std::thread::spawn(move || {
            while !*shutdown.borrow() {
                if notify_rx.recv().is_err() || *shutdown.borrow() {
                    break;
                }
                let Some(session) = session.upgrade() else {
                    break;
                };
                session.process_window_input_events();
            }
        });
    }

    fn adjust_volume_ticks(&self, ticks: f64) {
        if !ticks.is_finite() || ticks == 0.0 {
            return;
        }
        let (playback, volume) = {
            let mut core = self.core.lock().expect("session core poisoned");
            let volume = (core.volume + core.wheel_volume_delta * ticks).clamp(0.0, 100.0);
            core.volume = volume;
            (core.playback.clone(), volume)
        };
        if let Some(playback) = playback {
            playback.set_volume(volume);
        }
        self.emit_events(self.observer_events("volume", serde_json::json!(volume)));
    }

    fn toggle_pause_from_window_input(&self) {
        let (pause, playback, video, cache_update) = {
            let mut core = self.core.lock().expect("session core poisoned");
            let pause = !core.pause;
            if pause {
                core.fallback_base = fallback_position(&core);
            } else {
                core.fallback_started = Instant::now();
            }
            core.pause = pause;
            let cache_paused = paused_for_cache(&core);
            let cache_update = if cache_paused != core.paused_for_cache {
                core.paused_for_cache = cache_paused;
                Some(Value::Bool(cache_paused))
            } else {
                None
            };
            (
                pause,
                core.playback.clone(),
                (!pause)
                    .then(|| core.video.as_ref().map(|v| v.shared()))
                    .flatten(),
                cache_update,
            )
        };
        if let Some(video_shared) = video {
            video_shared.set_frame_cache_enabled(false);
            video_shared.clear_frame_cache();
        }
        self.window_link.set_paused(pause);
        if let Some(playback) = playback {
            playback.set_paused(pause);
        }
        self.notify_state_change();
        self.window_link.wake();
        let mut events = self.observer_events("pause", Value::Bool(pause));
        if let Some(value) = cache_update {
            events.extend(self.observer_events("paused-for-cache", value));
        }
        self.emit_events(events);
    }

    fn process_window_input_events(&self) {
        for event in self.window_link.drain_input_events() {
            match event {
                crate::window::WindowInputEvent::AdjustVolumeTicks(ticks) => {
                    self.adjust_volume_ticks(ticks);
                }
                crate::window::WindowInputEvent::SilentFrameStep => {
                    let outcome = self.frame_step(1, None);
                    self.emit_events(outcome.events);
                }
                crate::window::WindowInputEvent::SilentFrameBackStep => {
                    let outcome = self.frame_step(-1, None);
                    self.emit_events(outcome.events);
                }
                crate::window::WindowInputEvent::TogglePause => {
                    self.toggle_pause_from_window_input();
                }
            }
        }
    }

    pub(crate) fn notify_state_change(&self) {
        self.state_notify.notify_one();
    }

    fn position_notifier_active(&self) -> bool {
        let core = self.core.lock().expect("session core poisoned");
        position_notifier_active(core.pause, core.playback.is_some() || core.video.is_some())
    }

    pub fn start_position_notifier(self: &Arc<Self>) {
        self.start_window_input_worker();
        let session = Arc::clone(self);
        let notify = Arc::clone(&self.state_notify);
        let mut shutdown = self.shutdown_receiver();
        tokio::spawn(async move {
            let mut action_task: Option<tokio::task::JoinHandle<()>> = None;
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let active = session.position_notifier_active();
                let mut pending_action = None;
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(100)), if active => {
                        pending_action = session.step_position_notifier();
                        session.emit_window_notifications();
                    }
                    _ = notified.as_mut() => {
                        session.emit_window_notifications();
                        if session.position_notifier_active() {
                            pending_action = session.step_position_notifier();
                        }
                    }
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
                if let Some(action) = pending_action {
                    if action_task
                        .as_ref()
                        .is_none_or(tokio::task::JoinHandle::is_finished)
                    {
                        let action_session = Arc::clone(&session);
                        action_task = Some(tokio::task::spawn_blocking(move || {
                            action_session.execute_position_notifier_action(action);
                        }));
                    }
                }
                if *shutdown.borrow() {
                    break;
                }
            }
        });
    }

    pub fn request_shutdown(&self) {
        self.window_link.request_shutdown();
        self.shutdown_tx.send_replace(true);
    }

    pub fn emit_events(&self, events: Vec<SessionEvent>) {
        for event in events {
            let _ = self.event_tx.send(event);
        }
    }

    pub fn handle_command(
        self: &Arc<Self>,
        client_id: u64,
        request: CommandRequest,
    ) -> CommandOutcome {
        let request_id = request.request_id;
        let Some(name) = request.command.first().and_then(Value::as_str) else {
            return outcome(CommandResponse::invalid_parameter(request_id));
        };
        match name {
            "loadfile" => self.handle_loadfile(&request.command, request_id),
            "load-manifest" => self.handle_load_manifest(&request.command, request_id),
            "get_property" => {
                let Some(property) = request.command.get(1).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                match self.property_value(property) {
                    Some(value) => outcome(CommandResponse::success(Some(value), request_id)),
                    None => outcome(CommandResponse::property_unavailable(request_id)),
                }
            }
            "set_property" => {
                let Some(property) = request.command.get(1).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                let Some(value) = request.command.get(2) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                self.set_property(property, value.clone(), request_id)
            }
            "observe_property" => {
                let Some(id) = request.command.get(1).and_then(Value::as_u64) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                let Some(property) = request.command.get(2).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                self.observe_property(client_id, id, property, request_id)
            }
            "unobserve_property" => {
                let Some(id) = request.command.get(1).and_then(Value::as_u64) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                self.unobserve_property(client_id, id, request_id)
            }
            "request_log_messages" => {
                let Some(level) = request.command.get(1).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                self.request_log_messages(client_id, level, request_id)
            }
            "change-list" => self.change_list(&request.command, request_id),
            "seek" => {
                let Some(seconds) = request
                    .command
                    .get(1)
                    .and_then(|value| value.as_f64().or_else(|| value.as_str()?.parse().ok()))
                else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                let mode = request
                    .command
                    .get(2)
                    .and_then(Value::as_str)
                    .unwrap_or("absolute");
                if mode != "absolute" {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                }
                self.seek_to(seconds, request_id)
            }
            "frame-step" => self.frame_step(1, request_id),
            "frame-back-step" => self.frame_step(-1, request_id),
            "script-message" => {
                let Some(message) = request.command.get(1).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                match message {
                    "yb_frame_step" => self.frame_step(1, request_id),
                    "yb_frame_back_step" => self.frame_step(-1, request_id),
                    _ => outcome(CommandResponse::success(None, request_id)),
                }
            }
            "screenshot-to-file" => {
                let Some(path) = request.command.get(1).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                let mode = match request.command.get(2) {
                    None => "subtitles",
                    Some(Value::String(mode)) => mode.as_str(),
                    Some(_) => return outcome(CommandResponse::invalid_parameter(request_id)),
                };
                if mode != "subtitles" {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                }
                self.screenshot_to_file(Path::new(path), request_id)
            }
            "quit" => {
                self.stop_current_playback(true);
                CommandOutcome {
                    response: CommandResponse::success(None, request_id),
                    events: Vec::new(),
                    shutdown: true,
                }
            }
            _ => outcome(CommandResponse::invalid_parameter(request_id)),
        }
    }

    fn change_list(&self, command: &[Value], request_id: Option<u64>) -> CommandOutcome {
        let Some(property) = command.get(1).and_then(Value::as_str) else {
            return outcome(CommandResponse::invalid_parameter(request_id));
        };
        let Some(operation) = command.get(2).and_then(Value::as_str) else {
            return outcome(CommandResponse::invalid_parameter(request_id));
        };
        if property != "ytdl-raw-options" {
            return outcome(CommandResponse::invalid_parameter(request_id));
        }
        match operation {
            "append" => {
                let Some(value) = command.get(3).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                self.core
                    .lock()
                    .expect("session core poisoned")
                    .ytdl_raw_options
                    .push(value.to_string());
                outcome(CommandResponse::success(None, request_id))
            }
            "set" => {
                let Some(value) = command.get(3).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                let mut core = self.core.lock().expect("session core poisoned");
                core.ytdl_raw_options.clear();
                if !value.trim().is_empty() {
                    core.ytdl_raw_options.push(value.to_string());
                }
                outcome(CommandResponse::success(None, request_id))
            }
            "clr" => {
                if command.len() > 4
                    || (command.len() == 4 && command.get(3).and_then(Value::as_str).is_none())
                {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                }
                self.core
                    .lock()
                    .expect("session core poisoned")
                    .ytdl_raw_options
                    .clear();
                outcome(CommandResponse::success(None, request_id))
            }
            _ => outcome(CommandResponse::invalid_parameter(request_id)),
        }
    }

    fn handle_loadfile(
        self: &Arc<Self>,
        command: &[Value],
        request_id: Option<u64>,
    ) -> CommandOutcome {
        let Some(url) = command.get(1).and_then(Value::as_str) else {
            return outcome(CommandResponse::invalid_parameter(request_id));
        };
        if command.len() < 2 || command.len() > 5 {
            return outcome(CommandResponse::invalid_parameter(request_id));
        }
        if let Some(mode) = command.get(2).and_then(Value::as_str) {
            if mode != "replace" {
                return outcome(CommandResponse::invalid_parameter(request_id));
            }
        }
        let options_index = if command.get(3).and_then(Value::as_i64) == Some(-1) {
            4
        } else {
            3
        };
        let mut start = 0.0;
        if let Some(options) = command.get(options_index) {
            let Some(options) = options.as_object() else {
                return outcome(CommandResponse::invalid_parameter(request_id));
            };
            if let Some(value) = options.get("start") {
                start = value
                    .as_str()
                    .and_then(|text| text.parse::<f64>().ok())
                    .or_else(|| value.as_f64())
                    .unwrap_or(f64::NAN);
                if !start.is_finite() || start < 0.0 {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                }
            }
        }
        let (had_file, generation) = self.stop_current_playback_for_load(url);
        let mut events = Vec::new();
        if had_file {
            events.push(SessionEvent::Broadcast(end_file_event("stop")));
        }
        events.push(SessionEvent::Broadcast(simple_event("start-file")));
        self.emit_events(events);
        let resume_paused = self.core.lock().expect("session core poisoned").pause;
        self.spawn_load(generation, url.to_string(), start, resume_paused);
        outcome(CommandResponse::success(None, request_id))
    }

    fn handle_load_manifest(
        self: &Arc<Self>,
        command: &[Value],
        request_id: Option<u64>,
    ) -> CommandOutcome {
        let Some(manifest_value) = command.get(1) else {
            return outcome(CommandResponse::invalid_parameter(request_id));
        };
        if command.len() < 2 || command.len() > 4 {
            return outcome(CommandResponse::invalid_parameter(request_id));
        }
        let options_value = match command.get(2) {
            None => None,
            Some(Value::String(mode)) => {
                if mode != "replace" {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                }
                command.get(3)
            }
            Some(Value::Object(_)) if command.len() == 3 => command.get(2),
            Some(_) => return outcome(CommandResponse::invalid_parameter(request_id)),
        };
        let mut start = 0.0;
        if let Some(options) = options_value {
            let Some(options) = options.as_object() else {
                return outcome(CommandResponse::invalid_parameter(request_id));
            };
            if let Some(value) = options.get("start") {
                start = value
                    .as_str()
                    .and_then(|text| text.parse::<f64>().ok())
                    .or_else(|| value.as_f64())
                    .unwrap_or(f64::NAN);
                if !start.is_finite() || start < 0.0 {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                }
            }
        }
        let (had_file, generation) = self.stop_current_playback_for_load("load-manifest");
        {
            // load-manifest は replace だけを受け付けるため、前動画の字幕選択を残さない。
            let mut core = self.core.lock().expect("session core poisoned");
            core.subtitles.clear();
            core.sid = SidSelection::Auto;
        }
        let mut events = Vec::new();
        if had_file {
            events.push(SessionEvent::Broadcast(end_file_event("stop")));
        }
        events.push(SessionEvent::Broadcast(simple_event("start-file")));
        self.emit_events(events);
        let manifest = match parse_ipc_stream_manifest(manifest_value) {
            Ok(manifest) => manifest,
            Err(error) => {
                let diagnostics = manifest_failure_diagnostics(&error);
                self.fail_load(generation, error, diagnostics);
                return outcome(CommandResponse::invalid_parameter(request_id));
            }
        };
        if should_resolve_with_ytdl(&manifest.original_url, self.ytdl_options.enabled) {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.generation == generation {
                core.source_url = Some(manifest.original_url.clone());
            }
        }
        let resume_paused = self.core.lock().expect("session core poisoned").pause;
        self.spawn_manifest_load(generation, manifest, start, resume_paused);
        outcome(CommandResponse::success(None, request_id))
    }

    fn current_ytdl_options(&self) -> (YtdlOptions, String) {
        let core = self.core.lock().expect("session core poisoned");
        let mut options = self.ytdl_options.clone();
        options.raw_options = core.ytdl_raw_options.clone();
        (options, core.ytdl_format.clone())
    }

    fn current_hdr_compute_peak(&self) -> bool {
        self.core
            .lock()
            .expect("session core poisoned")
            .hdr_compute_peak
    }

    fn spawn_load(self: &Arc<Self>, generation: u64, url: String, start: f64, resume_paused: bool) {
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        let session = Arc::clone(self);
        let spec = self.sink.spec();
        let (ytdl_options, format_expression) = self.current_ytdl_options();
        let (hwdec, cache_capacity_bytes, forward_capacity_bytes) = {
            let core = self.core.lock().expect("session core poisoned");
            (
                core.hwdec,
                core.demuxer_max_back_bytes
                    .and_then(|value| usize::try_from(value).ok())
                    .unwrap_or(crate::ffmpeg::FRAME_CACHE_CAPACITY_BYTES),
                core.demuxer_max_bytes
                    .and_then(|value| usize::try_from(value).ok())
                    .unwrap_or(DEFAULT_DEMUXER_MAX_BYTES),
            )
        };
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.generation != generation || *self.shutdown_tx.borrow() {
                return;
            }
            core.active_load_cancel = Some(Arc::clone(&cancel));
        }
        tokio::task::spawn_blocking(move || {
            let shared_device = wait_shared_zero_copy_device(&session.window_link, &cancel);
            let before_decoder = || session.join_previous_teardown();
            let (result, diagnostics) = load_media_target_with_diagnostics(
                &url,
                spec,
                start,
                &ytdl_options,
                &format_expression,
                Some(cancel),
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                shared_device,
                before_decoder,
            );
            match result {
                Ok(media) => {
                    session.finish_media_load(generation, media, start, resume_paused, diagnostics)
                }
                Err(error) => session.fail_load(generation, error.to_string(), diagnostics),
            }
        });
    }

    fn spawn_manifest_load(
        self: &Arc<Self>,
        generation: u64,
        manifest: StreamManifest,
        start: f64,
        resume_paused: bool,
    ) {
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        let session = Arc::clone(self);
        let spec = self.sink.spec();
        let ytdl_options = self.ytdl_options.clone();
        let (hwdec, cache_capacity_bytes, forward_capacity_bytes) = {
            let core = self.core.lock().expect("session core poisoned");
            (
                core.hwdec,
                core.demuxer_max_back_bytes
                    .and_then(|value| usize::try_from(value).ok())
                    .unwrap_or(crate::ffmpeg::FRAME_CACHE_CAPACITY_BYTES),
                core.demuxer_max_bytes
                    .and_then(|value| usize::try_from(value).ok())
                    .unwrap_or(DEFAULT_DEMUXER_MAX_BYTES),
            )
        };
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.generation != generation || *self.shutdown_tx.borrow() {
                return;
            }
            core.active_load_cancel = Some(Arc::clone(&cancel));
        }
        tokio::task::spawn_blocking(move || {
            let shared_device = wait_shared_zero_copy_device(&session.window_link, &cancel);
            let result = load_stream_manifest_with_options(
                &manifest,
                spec,
                start,
                &ytdl_options,
                Some(cancel).as_ref(),
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                shared_device,
                true,
                || session.join_previous_teardown(),
            );
            match result {
                Ok(media) => {
                    session.finish_media_load(generation, media, start, resume_paused, Vec::new())
                }
                Err(error) => {
                    let error_text = error.to_string();
                    let diagnostics = manifest_failure_diagnostics(&error_text);
                    session.fail_load(generation, error_text, diagnostics);
                }
            }
        });
    }

    #[cfg(test)]
    fn finish_load(self: &Arc<Self>, generation: u64, track: AudioTrack, start: f64) {
        let media = LoadedMedia {
            duration: track.duration,
            title: track.title.clone(),
            audio_track: Some(track),
            streaming_audio: None,
            video: None,
            subtitles: Vec::new(),
        };
        self.finish_media_load(generation, media, start, false, Vec::new());
    }

    fn finish_media_load(
        self: &Arc<Self>,
        generation: u64,
        media: LoadedMedia,
        start: f64,
        resume_paused: bool,
        diagnostics: Vec<YtdlDiagnostic>,
    ) {
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        if !self.is_current_generation(generation) {
            return;
        }
        self.join_previous_teardown();
        self.emit_ytdl_log_messages(&diagnostics);
        let mut playback = None;
        let mut sink_handle = None;
        let mut effective_audio_device = None;
        let mut audio_device_fell_back = false;
        let streaming_audio = media.streaming_audio.clone();
        if let Some(track) = media.audio_track {
            let mut initial = PlaybackControl::new(resume_paused, self.current_volume());
            initial.speed = self.current_speed();
            let audio_playback = if let Some(streaming) = &streaming_audio {
                PlaybackShared::new_streaming(track, initial, 0.0, streaming.buffer())
            } else {
                PlaybackShared::new(track, initial, 0.0)
            };
            if start > 0.0 {
                audio_playback
                    .clock
                    .seek_to(start, audio_playback.total_frames());
            }
            let on_eof = self.eof_callback(generation);
            let audio_device = self.current_audio_device();
            let mut actual_audio_device = audio_device.clone();
            let mut start_result =
                self.sink
                    .start_on_device(audio_playback.clone(), &audio_device, on_eof);
            if start_result.is_err() && audio_device != "auto" {
                if let Err(error) = &start_result {
                    tracing::warn!(%error, %audio_device, "指定音声出力を使えないため auto へ退避");
                }
                actual_audio_device = "auto".to_string();
                audio_device_fell_back = true;
                start_result = self.sink.start_on_device(
                    audio_playback.clone(),
                    "auto",
                    self.eof_callback(generation),
                );
            }
            match start_result {
                Ok(handle) => {
                    sink_handle = Some(handle);
                    playback = Some(audio_playback);
                    effective_audio_device = Some(actual_audio_device);
                }
                Err(error) => {
                    self.fail_load_locked(generation, error.to_string(), &[]);
                    return;
                }
            }
        } else {
            // 音声なし動画への遷移では、前動画から遷移温存していたアイドル音声出力ストリームを解放する。
            self.sink.release_idle_stream();
        }
        let video = media.video;
        let video_shared = video.as_ref().map(|handle| handle.shared());
        let effective_paused;
        {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.generation != generation {
                let release_idle = core.sink_handle.is_none() && core.active_load_cancel.is_none();
                drop(core);
                if let Some(playback) = &playback {
                    playback.request_stop();
                }
                if let Some(handle) = sink_handle.as_mut() {
                    handle.stop_and_join();
                }
                if release_idle {
                    self.sink.release_idle_stream();
                }
                if let Some(video) = video {
                    video.stop();
                }
                if let Some(streaming) = &streaming_audio {
                    streaming.stop();
                }
                return;
            }
            effective_paused = core.pause;
            if let Some(playback) = &playback {
                playback.set_paused(effective_paused);
            }
            core.eof_reached = false;
            if let Some(device) = effective_audio_device {
                core.audio_device = device;
            }
            core.duration = Some(media.duration);
            core.title = Some(media.title.clone());
            core.playback = playback.clone();
            core.sink_handle = sink_handle;
            core.streaming_audio = streaming_audio;
            if let Some(video) = &video {
                video.shared().set_frame_cache_enabled(false);
                video.shared().clear_frame_cache();
            }
            core.video = video;
            core.paused_for_cache = paused_for_cache(&core);
            let previous_sid = core.sid;
            core.subtitles = media.subtitles.clone();
            core.sid = match previous_sid {
                SidSelection::Track(id) if core.subtitles.iter().any(|track| track.id == id) => {
                    previous_sid
                }
                SidSelection::No => SidSelection::No,
                _ => SidSelection::Auto,
            };
            core.last_time_pos = None;
            core.last_frame_drop_count = core
                .video
                .as_ref()
                .map(|video| video.shared().dropped_frames());
            core.last_pixel_format = core
                .video
                .as_ref()
                .map(|video| video.shared().pixel_format());
            core.fallback_base = start;
            core.fallback_started = Instant::now();
        }
        self.window_link.set_playback(
            video_shared.clone(),
            playback.clone(),
            start,
            media.duration,
            generation,
        );
        self.window_link.set_media_title(Some(media.title));
        self.window_link.set_paused(effective_paused);
        let initial_speed = self.current_speed();
        if (initial_speed - 1.0).abs() > f64::EPSILON {
            self.window_link.set_speed(initial_speed);
        }
        if let Some(video) = video_shared.as_ref() {
            video.set_hdr_compute_peak(self.current_hdr_compute_peak());
        }
        self.notify_state_change();
        let mut events = vec![SessionEvent::Broadcast(simple_event("file-loaded"))];
        for property in [
            "duration",
            "time-pos",
            "pause",
            "eof-reached",
            "paused-for-cache",
            "media-title",
            "video-params",
            "video-out-params",
            "frame-drop-count",
            "track-list",
            "sid",
            "ab-loop-a",
            "ab-loop-b",
        ] {
            if let Some(value) = self.property_value(property) {
                events.extend(self.observer_events(property, value));
            }
        }
        if audio_device_fell_back {
            if let Some(value) = self.property_value("audio-device") {
                events.extend(self.observer_events("audio-device", value));
            }
        }
        self.emit_events(events);
        if let Some(playback) = playback {
            playback.mark_ready();
        }
    }

    fn fail_load(&self, generation: u64, error: String, diagnostics: Vec<YtdlDiagnostic>) {
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        self.fail_load_locked(generation, error, &diagnostics);
    }

    fn fail_load_locked(&self, generation: u64, error: String, diagnostics: &[YtdlDiagnostic]) {
        if !self.is_current_generation(generation) {
            return;
        }
        tracing::warn!(%error, "loadfile に失敗");
        let mut events = self.ytdl_log_events(diagnostics);
        events.push(SessionEvent::Broadcast(end_file_event("error")));
        self.emit_events(events);
        let has_active_media = {
            let core = self.core.lock().expect("session core poisoned");
            core.playback.is_some() || core.video.is_some()
        };
        if !has_active_media {
            self.sink.release_idle_stream();
        }
    }

    fn on_eof(self: &Arc<Self>, generation: u64, audio_epoch: Option<u64>) {
        if !self.is_current_generation(generation) {
            return;
        }
        // 終端検証とループ判定は単一の core ロックで行う。分割すると解放隙間に
        // 手動シークが割り込み、新しい seek_seq を採取してループシークが
        // 手動シーク結果を上書きし得る（TOCTOU）。
        // ループ判定をこの検証より先に行ってもいけない。手動シーク完了後の
        // 非 EOF 状態では effective_end が duration へ引き上げられて条件が
        // 常時成立し、やはり手動シークを上書きする。
        let loop_delegation = {
            let core = self.core.lock().expect("session core poisoned");
            if core.generation != generation || core.eof_reached || core.seek_in_progress {
                return;
            }
            let playback = core.playback.clone();
            if let (Some(playback), Some(epoch)) = (&playback, audio_epoch) {
                if playback.seek_epoch() != epoch || !playback.is_eof() {
                    return;
                }
            }
            let position = if let Some(playback) = &playback {
                if !playback.is_eof() {
                    return;
                }
                playback.position_seconds()
            } else if core.video.is_some() {
                if !video_eof_reached(&core) {
                    return;
                }
                fallback_position(&core)
            } else {
                return;
            };
            // 音声付き入力では音声スレッドが位置監視より先に終端へ達する。
            // 音声トラックが映像より短いコンテナや yt-dlp メタデータの丸めで
            // position が b に届かないことがあるため、EOF 到達済みである事実を
            // もとに実効終端を duration まで引き上げて比較する。
            if !core.pause {
                if let (Some(a), Some(b)) = (core.ab_loop_a, core.ab_loop_b) {
                    let effective_end = core.duration.unwrap_or(position).max(position);
                    if a < b && effective_end >= b && a + 1e-3 < position {
                        Some((a, b, core.seek_seq))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        // リアルタイムの音声コールバックをデコーダ join で塞がないよう別スレッドへ委譲し、
        // 委譲先でループ条件が失効していた場合は EOF 確定処理へ直接フォールバックする。
        if let Some((a, b, seek_seq)) = loop_delegation {
            let session = Arc::clone(self);
            std::thread::spawn(move || {
                if !session.loop_seek_if_still_valid(a, b, generation, seek_seq) {
                    // ループ解除や手動シークと競合した場合でも EOF は確定させる。
                    // eof_notified はワンショットで消費済みのため、
                    // ここでフォールバックしないと EOF が永久に失われる。
                    // finalize_eof は終端到達を再検証するため、手動シークで
                    // 終端を離れていれば自然に無害化される。
                    session.finalize_eof(generation, audio_epoch);
                }
            });
            return;
        }
        self.finalize_eof(generation, audio_epoch);
    }

    /// 終端到達を世代・シーク系列・音声 epoch 付きで再検証し、
    /// eof-reached / end-file("eof") を確定送出する。
    fn finalize_eof(&self, generation: u64, audio_epoch: Option<u64>) {
        let (playback, position, seek_seq) = {
            let core = self.core.lock().expect("session core poisoned");
            if core.generation != generation || core.eof_reached || core.seek_in_progress {
                return;
            }
            let playback = core.playback.clone();
            if let (Some(playback), Some(epoch)) = (&playback, audio_epoch) {
                if playback.seek_epoch() != epoch || !playback.is_eof() {
                    return;
                }
            }
            let position = if let Some(playback) = &playback {
                if !playback.is_eof() {
                    return;
                }
                playback.position_seconds()
            } else if core.video.is_some() {
                if !video_eof_reached(&core) {
                    return;
                }
                fallback_position(&core)
            } else {
                return;
            };
            (playback, position, core.seek_seq)
        };
        let mut events = Vec::new();
        let mut cache_event = None;
        {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.generation != generation
                || core.eof_reached
                || core.seek_in_progress
                || core.seek_seq != seek_seq
            {
                return;
            }
            if let (Some(playback), Some(epoch)) = (&playback, audio_epoch) {
                if playback.seek_epoch() != epoch || !playback.is_eof() {
                    return;
                }
            }
            if playback.is_none() && !video_eof_reached(&core) {
                return;
            }
            core.eof_reached = true;
            if self.keep_open {
                core.pause = true;
                core.fallback_base = position;
                core.fallback_started = Instant::now();
            }
            core.last_time_pos = Some(position);
            let cache_paused = paused_for_cache(&core);
            if cache_paused != core.paused_for_cache {
                core.paused_for_cache = cache_paused;
                cache_event = Some(Value::Bool(cache_paused));
            }
        }
        if let Some(value) = cache_event {
            events.extend(self.observer_events("paused-for-cache", value));
        }
        if self.keep_open {
            if let Some(playback) = &playback {
                playback.set_paused(true);
            }
            self.window_link.set_paused(true);
        }
        if let Some(value) = self.property_value("eof-reached") {
            events.extend(self.observer_events("eof-reached", value));
        }
        if self.keep_open {
            if let Some(value) = self.property_value("pause") {
                events.extend(self.observer_events("pause", value));
            }
        }
        if let Some(value) = self.property_value("time-pos") {
            events.extend(self.observer_events("time-pos", value));
        }
        events.push(SessionEvent::Broadcast(end_file_event("eof")));
        self.emit_events(events);
        self.notify_state_change();
    }

    fn is_current_generation(&self, generation: u64) -> bool {
        self.core.lock().expect("session core poisoned").generation == generation
    }

    fn current_volume(&self) -> f64 {
        self.core.lock().expect("session core poisoned").volume
    }

    fn current_speed(&self) -> f64 {
        self.core.lock().expect("session core poisoned").speed
    }

    fn current_audio_device(&self) -> String {
        self.core
            .lock()
            .expect("session core poisoned")
            .audio_device
            .clone()
    }

    fn eof_callback(self: &Arc<Self>, generation: u64) -> Box<dyn Fn(u64) + Send> {
        let weak: Weak<PlayerSession> = Arc::downgrade(self);
        Box::new(move |eof_epoch| {
            if let Some(session) = weak.upgrade() {
                session.on_eof(generation, Some(eof_epoch));
            }
        })
    }

    /// 音声出力先をストリーム再構築で切り替える。
    /// PlaybackShared と AudioClock は同一インスタンスを使い回し、再生位置を巻き戻さない。
    fn switch_audio_device(self: &Arc<Self>, device: &str) -> bool {
        if !self.sink.supports_output_device(device) {
            return false;
        }
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        let (playback, generation, previous_device, mut old_handle) = {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.audio_device == device {
                return true;
            }
            let Some(playback) = core.playback.clone() else {
                core.audio_device = device.to_string();
                drop(core);
                self.sink.release_idle_stream();
                return true;
            };
            (
                playback,
                core.generation,
                core.audio_device.clone(),
                core.sink_handle.take(),
            )
        };
        playback.request_output_rebuild();
        if let Some(handle) = old_handle.as_mut() {
            handle.stop_and_join();
        }
        match self
            .sink
            .start_on_device(playback.clone(), device, self.eof_callback(generation))
        {
            Ok(handle) => {
                let mut core = self.core.lock().expect("session core poisoned");
                core.sink_handle = Some(handle);
                core.audio_device = device.to_string();
                true
            }
            Err(error) => {
                tracing::warn!(%error, %device, "音声出力デバイスの切替に失敗");
                let mut restored = false;
                match self.sink.start_on_device(
                    playback.clone(),
                    &previous_device,
                    self.eof_callback(generation),
                ) {
                    Ok(handle) => {
                        self.core.lock().expect("session core poisoned").sink_handle = Some(handle);
                        restored = true;
                    }
                    Err(restore_error) => {
                        tracing::warn!(%restore_error, "切替失敗後の音声出力復帰に失敗");
                    }
                }
                let mut fell_back_to_auto = false;
                if !restored {
                    match self.sink.start_on_device(
                        playback.clone(),
                        "auto",
                        self.eof_callback(generation),
                    ) {
                        Ok(handle) => {
                            let mut core = self.core.lock().expect("session core poisoned");
                            core.sink_handle = Some(handle);
                            core.audio_device = "auto".to_string();
                            fell_back_to_auto = true;
                        }
                        Err(auto_error) => {
                            tracing::warn!(%auto_error, "音声出力 auto への退避にも失敗");
                        }
                    }
                }
                fell_back_to_auto
            }
        }
    }

    fn join_previous_teardown(&self) {
        let handle = self
            .previous_teardown
            .lock()
            .expect("previous teardown poisoned")
            .take();
        if let Some(join) = handle {
            let _ = join.join();
        }
    }

    fn stop_current_playback(&self, advance_generation: bool) -> (bool, u64) {
        self.stop_current_playback_matching(advance_generation, None, None, false)
            .expect("generation を限定しない停止は必ず実行できる")
    }

    fn stop_current_playback_for_load(&self, url: &str) -> (bool, u64) {
        self.stop_current_playback_matching(true, None, Some(url), true)
            .expect("generation を限定しない停止は必ず実行できる")
    }

    fn stop_current_playback_matching(
        &self,
        advance_generation: bool,
        expected_generation: Option<u64>,
        new_source_url: Option<&str>,
        overlap_teardown: bool,
    ) -> Option<(bool, u64)> {
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        let (playback, mut handle, streaming_audio, video, generation, stopped_cache_state) = {
            let mut core = self.core.lock().expect("session core poisoned");
            if expected_generation.is_some_and(|expected| core.generation != expected) {
                return None;
            }
            if let Some(cancel) = core.active_load_cancel.take() {
                cancel.store(true, Ordering::Release);
            }
            if let Some(url) = new_source_url {
                let same_source = core.source_url.as_deref() == Some(url);
                core.source_url = Some(url.to_string());
                core.stream_retry_used = false;
                core.ab_loop_a = None;
                core.ab_loop_b = None;
                if !same_source {
                    core.subtitles.clear();
                    core.sid = SidSelection::Auto;
                }
            }
            if advance_generation {
                core.generation += 1;
            }
            let playback = core.playback.take();
            let handle = core.sink_handle.take();
            let streaming_audio = core.streaming_audio.take();
            let video = core.video.take();
            core.duration = None;
            core.title = None;
            core.eof_reached = false;
            let cache_was_paused = core.paused_for_cache;
            core.paused_for_cache = false;
            core.last_time_pos = None;
            core.last_frame_drop_count = None;
            core.last_pixel_format = None;
            core.seek_in_progress = false;
            (
                playback,
                handle,
                streaming_audio,
                video,
                core.generation,
                cache_was_paused,
            )
        };
        let cache_was_paused = stopped_cache_state;
        let had_media = playback.is_some() || video.is_some();
        self.window_link.clear_playback(generation);
        self.window_link.set_media_title(None);
        if overlap_teardown {
            if let Some(playback) = &playback {
                playback.request_stop();
            }
            if let Some(handle) = handle.as_mut() {
                handle.detach_for_transition();
            }
            if let Some(streaming) = &streaming_audio {
                streaming.request_stop();
            }
            if let Some(video) = &video {
                video.request_stop();
            }
            // 先行する回収スレッドがあれば先に合流して同時稼働数を 1 本に有界化する。
            self.join_previous_teardown();
            if playback.is_some()
                || handle.is_some()
                || streaming_audio.is_some()
                || video.is_some()
            {
                struct PreviousPlaybackTeardown {
                    handle: Option<AudioSinkHandle>,
                    streaming_audio: Option<Arc<StreamingAudioDecodeHandle>>,
                    video: Option<Arc<VideoPlaybackHandle>>,
                    playback: Option<Arc<PlaybackShared>>,
                }
                impl PreviousPlaybackTeardown {
                    fn run(&mut self) {
                        if let Some(mut handle) = self.handle.take() {
                            handle.stop_and_join();
                        }
                        if let Some(streaming) = self.streaming_audio.take() {
                            streaming.stop();
                        }
                        if let Some(video) = self.video.take() {
                            video.stop();
                        }
                        let _ = self.playback.take();
                    }
                }
                impl Drop for PreviousPlaybackTeardown {
                    fn drop(&mut self) {
                        self.run();
                    }
                }
                let mut teardown = PreviousPlaybackTeardown {
                    handle,
                    streaming_audio,
                    video,
                    playback,
                };
                let join = std::thread::Builder::new()
                    .name("ytb-prev-teardown".to_string())
                    .spawn(move || {
                        teardown.run();
                    });
                match join {
                    Ok(join) => {
                        let replaced = self
                            .previous_teardown
                            .lock()
                            .expect("previous teardown poisoned")
                            .replace(join);
                        if let Some(old) = replaced {
                            let _ = old.join();
                        }
                    }
                    Err(error) => {
                        // クロージャ破棄時に `PreviousPlaybackTeardown::drop` が同期回収を実行済み
                        tracing::warn!(%error, "旧ストリーム回収スレッド起動失敗のため同期回収へ退避");
                    }
                }
            }
        } else {
            self.join_previous_teardown();
            if let Some(playback) = &playback {
                playback.request_stop();
            }
            if let Some(handle) = handle.as_mut() {
                handle.stop_and_join();
            }
            if let Some(streaming) = &streaming_audio {
                streaming.stop();
            }
            if let Some(video) = &video {
                video.stop();
            }
            self.sink.release_idle_stream();
        }
        if cache_was_paused {
            self.emit_events(self.observer_events("paused-for-cache", Value::Bool(false)));
        }
        Some((had_media, generation))
    }

    fn property_value(&self, property: &str) -> Option<Value> {
        let core = self.core.lock().expect("session core poisoned");
        match property {
            "mpv-version" => Some(Value::String(format!(
                "ytb-player {}",
                crate::engine_version()
            ))),
            "time-pos" => core
                .playback
                .as_ref()
                .map(|playback| serde_json::json!(playback.position_seconds()))
                .or_else(|| {
                    core.video
                        .as_ref()
                        .map(|_| serde_json::json!(fallback_position(&core)))
                }),
            "duration" => core.duration.map(serde_json::Value::from),
            "pause" => Some(Value::Bool(core.pause)),
            "volume" => Some(serde_json::json!(core.volume)),
            "eof-reached" => Some(Value::Bool(core.eof_reached)),
            "audio-device" => Some(Value::String(core.audio_device.clone())),
            "speed" => Some(serde_json::json!(core.speed)),
            "paused-for-cache" => Some(Value::Bool(paused_for_cache(&core))),
            "media-title" => core
                .title
                .as_ref()
                .map(|title| Value::String(title.clone())),
            "ytdl-format" => Some(Value::String(core.ytdl_format.clone())),
            "ab-loop-a" => Some(match core.ab_loop_a {
                Some(value) => serde_json::json!(value),
                None => Value::String("no".to_string()),
            }),
            "ab-loop-b" => Some(match core.ab_loop_b {
                Some(value) => serde_json::json!(value),
                None => Value::String("no".to_string()),
            }),
            "track-list" => Some(track_list_json(&core)),
            "sid" => Some(sid_json(core.sid)),
            "fullscreen" => Some(Value::Bool(
                self.window_link.window_control_state().fullscreen,
            )),
            "window-maximized" => Some(Value::Bool(
                self.window_link.window_control_state().maximized,
            )),
            "window-id" => self.window_link.window_id().map(serde_json::Value::from),
            "geometry" => Some(Value::String(
                self.window_link
                    .window_control_state()
                    .geometry
                    .unwrap_or_default(),
            )),
            "ontop" => Some(Value::Bool(self.window_link.window_control_state().ontop)),
            "border" => Some(Value::Bool(self.window_link.window_control_state().border)),
            "tone-mapping" => Some(Value::String(core.tone_mapping.as_mpv_name().to_string())),
            "hdr-compute-peak" => Some(Value::Bool(core.hdr_compute_peak)),
            "hwdec" => Some(Value::String(core.hwdec.as_mpv_name().to_string())),
            "frame-drop-count" => core
                .video
                .as_ref()
                .map(|video| serde_json::json!(video.shared().dropped_frames())),
            "video-params" | "video-out-params" => core.video.as_ref().map(|video| {
                let params = video.shared().params();
                let metadata = video.shared().color_metadata();
                serde_json::json!({
                    "w": params.width,
                    "h": params.height,
                    "dw": params.display_width().round() as u32,
                    "dh": params.display_height().round() as u32,
                    "aspect": params.display_aspect_ratio(),
                    "fps": params.fps,
                    "pixelformat": video.shared().pixel_format(),
                    "colormatrix": color_matrix_name(metadata.color_space),
                    "colorprimaries": if metadata.bt2020_primaries { "bt2020" } else { "unknown" },
                    "colortrc": transfer_name(metadata.transfer),
                    "max-cll": metadata.max_cll,
                    "max-fall": metadata.max_fall,
                    "mastering-max-luminance": metadata.mastering_max_luminance,
                    "measured-peak-nits": video.shared().measured_peak_nits(),
                })
            }),
            _ => None,
        }
    }

    fn observe_property(
        &self,
        client_id: u64,
        id: u64,
        property: &str,
        request_id: Option<u64>,
    ) -> CommandOutcome {
        if !OBSERVABLE_PROPERTIES.contains(&property) {
            return outcome(CommandResponse::property_unavailable(request_id));
        }
        {
            let mut core = self.core.lock().expect("session core poisoned");
            let entries = core.observers.entry(client_id).or_default();
            entries.retain(|(existing_id, _)| *existing_id != id);
            entries.push((id, property.to_string()));
        }
        let mut events = Vec::new();
        if let Some(value) = self.property_value(property) {
            events.push(SessionEvent::Targeted {
                client_id,
                value: property_change_event(id, property, value),
            });
        }
        CommandOutcome {
            response: CommandResponse::success(None, request_id),
            events,
            shutdown: false,
        }
    }

    fn unobserve_property(
        &self,
        client_id: u64,
        id: u64,
        request_id: Option<u64>,
    ) -> CommandOutcome {
        if let Some(entries) = self
            .core
            .lock()
            .expect("session core poisoned")
            .observers
            .get_mut(&client_id)
        {
            entries.retain(|(existing_id, _)| *existing_id != id);
        }
        outcome(CommandResponse::success(None, request_id))
    }

    fn request_log_messages(
        &self,
        client_id: u64,
        level: &str,
        request_id: Option<u64>,
    ) -> CommandOutcome {
        const LEVELS: &[&str] = &[
            "no", "silent", "fatal", "error", "warn", "info", "status", "v", "debug", "trace",
        ];
        if !LEVELS.contains(&level) {
            return outcome(CommandResponse::invalid_parameter(request_id));
        }
        let mut core = self.core.lock().expect("session core poisoned");
        if matches!(level, "no" | "silent") {
            core.log_levels.remove(&client_id);
        } else {
            core.log_levels.insert(client_id, level.to_string());
        }
        outcome(CommandResponse::success(None, request_id))
    }

    fn ytdl_log_events(&self, diagnostics: &[YtdlDiagnostic]) -> Vec<SessionEvent> {
        if diagnostics.is_empty() {
            return Vec::new();
        }
        let subscriptions = self
            .core
            .lock()
            .expect("session core poisoned")
            .log_levels
            .clone();
        let mut events = Vec::new();
        for (client_id, minimum_level) in subscriptions {
            let Some(minimum_rank) = log_level_rank(&minimum_level) else {
                continue;
            };
            for diagnostic in diagnostics {
                let Some(rank) = log_level_rank(&diagnostic.level) else {
                    continue;
                };
                if rank > minimum_rank {
                    continue;
                }
                events.push(SessionEvent::Targeted {
                    client_id,
                    value: serde_json::json!({
                        "event": "log-message",
                        "prefix": "ytdl_hook",
                        "level": diagnostic.level,
                        "text": diagnostic.text,
                    }),
                });
            }
        }
        events
    }

    fn emit_ytdl_log_messages(&self, diagnostics: &[YtdlDiagnostic]) {
        let events = self.ytdl_log_events(diagnostics);
        self.emit_events(events);
    }

    fn seek_to(&self, seconds: f64, request_id: Option<u64>) -> CommandOutcome {
        if !seconds.is_finite() || seconds < 0.0 {
            return outcome(CommandResponse::invalid_parameter(request_id));
        }
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        self.seek_to_locked(seconds, request_id, false)
    }

    /// playback_operation ロック保持中に実行するシーク本体。
    /// keep_cache はコマ送り専用で、同一動画のフレームキャッシュを保持する。
    fn seek_to_locked(
        &self,
        seconds: f64,
        request_id: Option<u64>,
        keep_cache: bool,
    ) -> CommandOutcome {
        let (generation, playback, streaming_audio, video, has_media, duration) = {
            let core = self.core.lock().expect("session core poisoned");
            (
                core.generation,
                core.playback.clone(),
                core.streaming_audio.clone(),
                core.video.clone(),
                core.playback.is_some() || core.video.is_some(),
                core.duration,
            )
        };
        if !has_media {
            return outcome(CommandResponse::success(None, request_id));
        }
        let target = duration
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .map_or(seconds, |duration| seconds.min(duration));
        let cache_was_paused = {
            let mut core = self.core.lock().expect("session core poisoned");
            core.seek_seq = core.seek_seq.wrapping_add(1);
            core.seek_in_progress = true;
            if let Some(playback) = &playback {
                playback.begin_seek();
            }
            let cache_was_paused = core.paused_for_cache;
            core.paused_for_cache = false;
            cache_was_paused
        };
        let shared_demuxer = match (&streaming_audio, &video) {
            (Some(streaming), Some(video)) => streaming.demuxer_ptr() == video.demuxer_ptr(),
            _ => false,
        };
        if shared_demuxer {
            if let Some(streaming) = &streaming_audio {
                streaming.seek_on_shared_demuxer();
            }
        }
        if let Some(video) = &video {
            if keep_cache {
                video.seek_keep_cache(target);
            } else {
                video.seek(target);
            }
        }
        if !shared_demuxer {
            if let Some(streaming) = &streaming_audio {
                if let Err(error) = streaming.seek(target) {
                    tracing::warn!(%error, "音声ストリームのシークに失敗");
                }
            }
        }
        {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.generation != generation {
                if let Some(playback) = &playback {
                    playback.finish_seek(target);
                }
                core.seek_in_progress = false;
                return outcome(CommandResponse::success(None, request_id));
            }
            core.eof_reached = false;
            core.last_time_pos = Some(target);
            core.fallback_base = target;
            core.fallback_started = Instant::now();
            if let Some(playback) = &playback {
                playback.finish_seek(target);
            }
            core.seek_in_progress = false;
        }
        self.window_link.notify_seek(target, generation);
        let mut events = Vec::new();
        if cache_was_paused {
            events.extend(self.observer_events("paused-for-cache", Value::Bool(false)));
        }
        events.extend(self.observer_events("eof-reached", Value::Bool(false)));
        events.extend(self.observer_events("time-pos", serde_json::json!(target)));
        self.notify_state_change();
        CommandOutcome {
            response: CommandResponse::success(None, request_id),
            events,
            shutdown: false,
        }
    }

    fn set_property(
        self: &Arc<Self>,
        property: &str,
        value: Value,
        request_id: Option<u64>,
    ) -> CommandOutcome {
        let valid = match property {
            "pause" => value.as_bool().map(|pause| {
                let (playback, video) = {
                    let mut core = self.core.lock().expect("session core poisoned");
                    if pause && !core.pause {
                        core.fallback_base = fallback_position(&core);
                    }
                    if !pause && core.pause {
                        core.fallback_started = Instant::now();
                    }
                    core.pause = pause;
                    (
                        core.playback.clone(),
                        (!pause)
                            .then(|| core.video.as_ref().map(|v| v.shared()))
                            .flatten(),
                    )
                };
                if let Some(video_shared) = video {
                    video_shared.set_frame_cache_enabled(false);
                    video_shared.clear_frame_cache();
                }
                self.window_link.set_paused(pause);
                if let Some(playback) = playback {
                    playback.set_paused(pause);
                }
            }),
            "volume" => value
                .as_f64()
                .filter(|volume| volume.is_finite())
                .map(|volume| {
                    let playback = {
                        let mut core = self.core.lock().expect("session core poisoned");
                        core.volume = volume;
                        core.playback.clone()
                    };
                    if let Some(playback) = playback {
                        playback.set_volume(volume);
                    }
                }),
            "audio-device" => value
                .as_str()
                .filter(|device| !device.is_empty())
                .and_then(|device| self.switch_audio_device(device).then_some(())),
            "ytdl-format" => value.as_str().map(|format| {
                self.core.lock().expect("session core poisoned").ytdl_format = format.to_string();
            }),
            "speed" => value
                .as_f64()
                .filter(|speed| speed.is_finite() && *speed > 0.0)
                .map(|speed| {
                    let clamped = speed.clamp(0.1, 16.0);
                    let playback = {
                        let mut core = self.core.lock().expect("session core poisoned");
                        core.fallback_base = fallback_position(&core);
                        core.fallback_started = Instant::now();
                        core.speed = clamped;
                        core.playback.clone()
                    };
                    self.window_link.set_speed(clamped);
                    if let Some(playback) = playback {
                        playback.set_speed(clamped);
                    }
                }),
            "ab-loop-a" => self.set_ab_loop_value(value.clone(), true).then_some(()),
            "ab-loop-b" => self.set_ab_loop_value(value.clone(), false).then_some(()),
            "sid" => self.set_sid_value(value.clone()).then_some(()),
            "fullscreen" => value.as_bool().map(|fullscreen| {
                self.window_link.set_fullscreen(fullscreen);
            }),
            "window-maximized" => value.as_bool().map(|maximized| {
                self.window_link.set_maximized(maximized);
            }),
            "ontop" => value.as_bool().map(|ontop| {
                self.window_link.set_ontop(ontop);
            }),
            "border" => value.as_bool().map(|border| {
                self.window_link.set_border(border);
            }),
            "geometry" => value
                .as_str()
                .filter(|geometry| parse_geometry(geometry).is_ok())
                .map(|geometry| {
                    self.window_link
                        .set_geometry((!geometry.is_empty()).then(|| geometry.to_string()));
                }),
            "tone-mapping" => value
                .as_str()
                .and_then(ToneMapping::parse)
                .map(|tone_mapping| {
                    let hdr_compute_peak = {
                        let mut core = self.core.lock().expect("session core poisoned");
                        core.tone_mapping = tone_mapping;
                        core.hdr_compute_peak
                    };
                    self.window_link
                        .set_hdr_options(tone_mapping, hdr_compute_peak);
                    if let Some(video) = self
                        .core
                        .lock()
                        .expect("session core poisoned")
                        .video
                        .as_ref()
                    {
                        video.shared().set_hdr_compute_peak(hdr_compute_peak);
                    }
                }),
            "hdr-compute-peak" => value.as_bool().map(|hdr_compute_peak| {
                let tone_mapping = {
                    let mut core = self.core.lock().expect("session core poisoned");
                    core.hdr_compute_peak = hdr_compute_peak;
                    core.tone_mapping
                };
                self.window_link
                    .set_hdr_options(tone_mapping, hdr_compute_peak);
                if let Some(video) = self
                    .core
                    .lock()
                    .expect("session core poisoned")
                    .video
                    .as_ref()
                {
                    video.shared().set_hdr_compute_peak(hdr_compute_peak);
                }
            }),
            "hwdec" => value.as_str().and_then(HwDecodeMode::parse).map(|hwdec| {
                self.core.lock().expect("session core poisoned").hwdec = hwdec;
            }),
            _ => None,
        };
        if valid.is_none() {
            return if OBSERVABLE_PROPERTIES.contains(&property) {
                outcome(CommandResponse::invalid_parameter(request_id))
            } else {
                outcome(CommandResponse::property_unavailable(request_id))
            };
        }
        // 通知値はクランプ・正規化後の実状態から取る（speed 100→16 等）。
        self.notify_state_change();
        self.window_link.wake();
        let notify_value = self.property_value(property).unwrap_or(value);
        let mut events = self.observer_events(property, notify_value);
        if property == "pause" {
            let cache_update = {
                let mut core = self.core.lock().expect("session core poisoned");
                let cache_paused = paused_for_cache(&core);
                if cache_paused != core.paused_for_cache {
                    core.paused_for_cache = cache_paused;
                    Some(Value::Bool(cache_paused))
                } else {
                    None
                }
            };
            if let Some(value) = cache_update {
                events.extend(self.observer_events("paused-for-cache", value));
            }
        }
        if property == "sid" {
            if let Some(track_list) = self.property_value("track-list") {
                events.extend(self.observer_events("track-list", track_list));
            }
        }
        CommandOutcome {
            response: CommandResponse::success(None, request_id),
            events,
            shutdown: false,
        }
    }

    fn set_sid_value(&self, value: Value) -> bool {
        let selection = match &value {
            Value::String(text) if text == "no" => Some(SidSelection::No),
            Value::String(text) if text == "auto" => Some(SidSelection::Auto),
            Value::Bool(false) => Some(SidSelection::No),
            Value::Bool(true) => Some(SidSelection::Auto),
            Value::Number(number) => number.as_u64().map(SidSelection::Track),
            _ => None,
        };
        let Some(selection) = selection else {
            return false;
        };
        let mut core = self.core.lock().expect("session core poisoned");
        if let SidSelection::Track(id) = selection {
            let Some(track) = core.subtitles.iter().find(|track| track.id == id) else {
                return false;
            };
            track.reset_failed();
        }
        core.sid = selection;
        true
    }

    /// 現在の decode 済みフレームを PNG へ保存し、選択字幕を合成する。
    fn screenshot_to_file(&self, path: &Path, request_id: Option<u64>) -> CommandOutcome {
        let (video, position, sid, tracks, cancel, generation, before_track_list) = {
            let core = self.core.lock().expect("session core poisoned");
            let position = core
                .playback
                .as_ref()
                .map(|playback| playback.position_seconds())
                .unwrap_or_else(|| fallback_position(&core));
            (
                core.video.clone(),
                position,
                core.sid,
                core.subtitles.clone(),
                core.active_load_cancel.clone(),
                core.generation,
                track_list_json(&core),
            )
        };
        let lines = selected_subtitle_lines(sid, &tracks, position, cancel.as_ref());
        let result = (|| -> Result<(), crate::error::YtbError> {
            let _screenshot_operation = self
                .screenshot_operation
                .lock()
                .expect("screenshot operation poisoned");
            let _operation = self
                .playback_operation
                .lock()
                .expect("playback operation poisoned");
            {
                let core = self.core.lock().expect("session core poisoned");
                if core.generation != generation {
                    return Err(crate::error::YtbError::InvalidInput(
                        "screenshot 実行中に再生対象が変更されました".to_string(),
                    ));
                }
            }
            let video = video.ok_or_else(|| {
                crate::error::YtbError::InvalidInput(
                    "screenshot 対象の映像がありません".to_string(),
                )
            })?;
            let frame = video
                .shared()
                .frame_for_screenshot(position)
                .ok_or_else(|| {
                    crate::error::YtbError::InvalidInput(
                        "screenshot 対象の decode 済みフレームがありません".to_string(),
                    )
                })?;
            let (tone_mapping, hdr_compute_peak) = {
                let core = self.core.lock().expect("session core poisoned");
                (core.tone_mapping, core.hdr_compute_peak)
            };
            let metadata = video.shared().color_metadata();
            #[cfg(windows)]
            let window_renderer = self.window_link.renderer();
            #[cfg(not(windows))]
            let window_renderer: Option<Arc<crate::render::GpuYuvRenderer>> = None;
            let measured_peak_nits = {
                #[cfg(windows)]
                if hdr_compute_peak && frame.frame.is_gpu_zero_copy() {
                    if let Some(renderer) = window_renderer.as_ref() {
                        // ライブ描画の 1 フレーム遅延キャッシュに依存せず、撮影対象フレーム自身の
                        // 厳密なピーク輝度を同期計測する。
                        let peak = renderer.measure_gpu_peak_nits(&frame.frame, &metadata);
                        if peak.is_some() {
                            frame.set_measured_peak_nits(peak);
                        }
                        peak
                    } else {
                        frame.measured_peak_nits()
                    }
                } else {
                    frame.measured_peak_nits()
                }
                #[cfg(not(windows))]
                {
                    frame.measured_peak_nits()
                }
            };
            let options = crate::render::RenderColorOptions {
                metadata,
                tone_mapping,
                hdr_compute_peak,
                measured_peak_nits,
                surface_output: None,
                sdr_output_is_srgb: false,
            };
            let mut rgba = if let Some(window_renderer) = window_renderer {
                window_renderer.render_offscreen_with_options(&frame.frame, &options)?
            } else {
                let mut renderer_guard = self
                    .offscreen_renderer
                    .lock()
                    .expect("offscreen renderer poisoned");
                if renderer_guard.is_none() {
                    *renderer_guard = Some(crate::render::GpuYuvRenderer::new_headless()?);
                }
                renderer_guard
                    .as_ref()
                    .expect("offscreen renderer は初期化済み")
                    .render_offscreen_with_options(&frame.frame, &options)?
            };
            if !lines.is_empty() {
                SubtitleRenderer::system_default()?.render(&mut rgba, &lines)?;
            }
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    crate::error::YtbError::InvalidInput(
                        "screenshot path にファイル名がありません".to_string(),
                    )
                })?;
            let temp_path = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
            let write_result = crate::render::write_png(&rgba, &temp_path)
                .and_then(|()| std::fs::rename(&temp_path, path).map_err(Into::into));
            if write_result.is_err() {
                let _ = std::fs::remove_file(&temp_path);
            }
            write_result
        })();
        let events = {
            let (same_generation, after_track_list) = {
                let core = self.core.lock().expect("session core poisoned");
                (core.generation == generation, track_list_json(&core))
            };
            if !same_generation || after_track_list == before_track_list {
                Vec::new()
            } else {
                self.observer_events("track-list", after_track_list)
            }
        };
        match result {
            Ok(()) => CommandOutcome {
                response: CommandResponse::success(None, request_id),
                events,
                shutdown: false,
            },
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "screenshot-to-file に失敗");
                CommandOutcome {
                    response: CommandResponse::operation_error(request_id),
                    events,
                    shutdown: false,
                }
            }
        }
    }

    fn set_ab_loop_value(&self, value: Value, is_a: bool) -> bool {
        let mut core = self.core.lock().expect("session core poisoned");
        if value.as_str() == Some("no") || value.is_null() {
            if is_a {
                core.ab_loop_a = None;
            } else {
                core.ab_loop_b = None;
            }
            return true;
        }
        let Some(seconds) = value.as_f64() else {
            return false;
        };
        if !seconds.is_finite() || seconds < 0.0 {
            return false;
        }
        if is_a {
            core.ab_loop_a = Some(seconds);
        } else {
            core.ab_loop_b = Some(seconds);
        }
        true
    }

    /// 無音コマ送り。一時停止へ移行し、1 フレーム分期間だけ前後へ移動する。
    /// 逆方向はまずフレームキャッシュを引き、命中しなければシークによる GOP 遡及再デコードへ退避する。
    fn frame_step(&self, direction: i32, request_id: Option<u64>) -> CommandOutcome {
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        let (playback, video, duration, was_paused, generation, core_speed) = {
            let core = self.core.lock().expect("session core poisoned");
            (
                core.playback.clone(),
                core.video.clone(),
                core.duration,
                core.pause,
                core.generation,
                core.speed,
            )
        };
        let Some(video) = video else {
            return outcome(CommandResponse::success(None, request_id));
        };
        let interval = video.shared().params().frame_interval();
        let current_speed = playback
            .as_ref()
            .map(|playback| playback.control().speed)
            .unwrap_or(core_speed);
        let position = {
            let core = self.core.lock().expect("session core poisoned");
            playback
                .as_ref()
                .map(|playback| playback.position_seconds())
                .unwrap_or_else(|| fallback_position(&core))
        };
        // 画面へ提示済みのフレーム PTS（内挿ペーシングで確定音声位置より先行した場合を含む）が
        // 有効範囲にあれば、前進・後退とも表示中フレームを起点に ±1 フレームだけ進める。
        // 未提示のヘッドレス実行や範囲外の古い提示値では従来の音声位置基準へフォールバックする。
        let presented_pts = video.shared().presented_pts_seconds();
        let mut target = compute_frame_step_target(
            direction,
            position,
            interval,
            current_speed,
            presented_pts,
            || {
                video
                    .shared()
                    .latest_pts_at_or_before(position, interval * 0.5)
            },
        );
        if target < 0.0 {
            target = 0.0;
        }
        if let Some(duration) = duration {
            if duration.is_finite() && duration > 0.0 {
                target = target.min(duration);
            }
        }
        let mut events = Vec::new();
        if !was_paused {
            let cache_was_paused = {
                let mut core = self.core.lock().expect("session core poisoned");
                core.fallback_base = fallback_position(&core);
                core.pause = true;
                let cache_was_paused = core.paused_for_cache;
                core.paused_for_cache = false;
                cache_was_paused
            };
            if cache_was_paused {
                events.extend(self.observer_events("paused-for-cache", Value::Bool(false)));
            }
            self.window_link.set_paused(true);
            if let Some(playback) = &playback {
                playback.set_paused(true);
            }
            events.extend(self.observer_events("pause", Value::Bool(true)));
        }
        // キャッシュに目標フレームがあればシーク後の初提示へ使う。
        // 逆方向はデコードパイプラインの位置が巻き戻るため、命中時も
        // GOP 遡及再デコードで再生再開の一貫性を保つ。ただし通常シークと違い
        // フレームキャッシュは保持し、連続した逆コマ送りで命中し続けるようにする。
        // パイプライン再整列から step フレーム提示まで同一ロック区間で行い、
        // 割り込みシークによる古いフレームの注入を防ぐ。
        // 初提示に使うのは目標時刻の前後 tolerance 以内の近傍フレームだけ。
        // 下限を設けないとキャッシュ未命中時に移動前の古いフレームや
        // GOP 先頭側の無関係なフレームが提示される。
        let tolerance = interval * 0.5;
        let cache_hit = video
            .shared()
            .cache_lookup(target, tolerance)
            .filter(|frame| (frame.pts_seconds - target).abs() <= tolerance);
        if direction > 0 {
            if let Some(frame) = video.shared().take_forward_step_frame(target) {
                let frame_position = frame.pts_seconds;
                if let Some(playback) = &playback {
                    if let Some(stream) = playback.streaming_buffer() {
                        let sample_rate = f64::from(stream.spec().sample_rate);
                        let delta_frames =
                            ((frame_position - position).max(0.0) * sample_rate).round() as u64;
                        if delta_frames > 0 {
                            // 映像が進んだ分だけ滞留 PCM を捨てる。不足分は欠損として
                            // 扱い、古い音声を現在位置へずらして再生しない。
                            stream.discard_frames(delta_frames);
                        }
                    }
                }
                {
                    {
                        let mut core = self.core.lock().expect("session core poisoned");
                        core.eof_reached = false;
                        core.last_time_pos = Some(frame_position);
                        core.fallback_base = frame_position;
                        core.fallback_started = Instant::now();
                    }
                    if let Some(playback) = &playback {
                        playback.finish_seek(frame_position);
                    }
                    self.window_link.notify_seek(frame_position, generation);
                    events.extend(
                        self.observer_events("time-pos", serde_json::json!(frame_position)),
                    );
                    video.shared().present_step_frame(frame);
                    self.notify_state_change();
                    return CommandOutcome {
                        response: CommandResponse::success(None, request_id),
                        events,
                        shutdown: false,
                    };
                }
            }
        }
        video.shared().set_frame_cache_enabled(true);
        let seek_outcome = self.seek_to_locked(target, request_id, true);
        events.extend(seek_outcome.events);
        if let Some(frame) = cache_hit {
            video.shared().present_step_frame(frame);
        }
        self.notify_state_change();
        CommandOutcome {
            response: seek_outcome.response,
            events,
            shutdown: false,
        }
    }

    /// A-B ループ発火時のシーク。ロック取得後に世代・pause・ループ設定を
    /// 再検証し、競合する操作（loadfile・手動シーク・ループ解除）を上書きしない。
    /// 戻り値はシークを実行したかどうか。偽の場合、呼び出し側は
    /// EOF 確定などのフォールバックを行う。
    fn loop_seek_if_still_valid(
        self: &Arc<Self>,
        a: f64,
        b: f64,
        generation: u64,
        expected_seek_seq: u64,
    ) -> bool {
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        {
            let core = self.core.lock().expect("session core poisoned");
            // seek_seq の一致も確認する。発火後に手動シークが完了していると
            // generation・pause・ループ値は変わらないため、これがないと
            // ユーザーの手動シーク結果をループで上書きしてしまう。
            let still_valid = core.generation == generation
                && core.seek_seq == expected_seek_seq
                && !core.pause
                && core.ab_loop_a == Some(a)
                && core.ab_loop_b == Some(b)
                && (core.playback.is_some() || core.video.is_some());
            if !still_valid {
                return false;
            }
        }
        let outcome = self.seek_to_locked(a, None, false);
        self.emit_events(outcome.events);
        true
    }

    fn observer_events(&self, property: &str, value: Value) -> Vec<SessionEvent> {
        let core = self.core.lock().expect("session core poisoned");
        let mut events = Vec::new();
        for (client_id, registrations) in &core.observers {
            for (id, registered_property) in registrations {
                if registered_property == property {
                    events.push(SessionEvent::Targeted {
                        client_id: *client_id,
                        value: property_change_event(*id, property, value.clone()),
                    });
                }
            }
        }
        events
    }

    fn emit_window_notifications(&self) {
        let notifications = self.window_link.drain_window_notifications();
        if notifications.is_empty() {
            return;
        }
        let mut events = Vec::new();
        for (property, value) in notifications {
            let state = self.window_link.window_control_state();
            let current = match (property, value) {
                ("fullscreen", WindowPropertyValue::Bool(value)) => value == state.fullscreen,
                ("window-maximized", WindowPropertyValue::Bool(value)) => value == state.maximized,
                ("ontop", WindowPropertyValue::Bool(value)) => value == state.ontop,
                ("window-id", WindowPropertyValue::U64(value)) => {
                    self.window_link.window_id() == Some(value)
                }
                _ => true,
            };
            if !current {
                continue;
            }
            let value = match value {
                WindowPropertyValue::Bool(value) => Value::Bool(value),
                WindowPropertyValue::U64(value) => Value::from(value),
            };
            events.extend(self.observer_events(property, value));
        }
        self.emit_events(events);
    }

    fn retry_failed_stream(
        self: &Arc<Self>,
        url: String,
        position: f64,
        generation: u64,
        resume_paused: bool,
    ) {
        let Some((_, generation)) =
            self.stop_current_playback_matching(true, Some(generation), None, true)
        else {
            return;
        };
        tracing::warn!("再生中のストリームが 403 を返したため現在位置から 1 回だけ再解決する");
        self.spawn_load(generation, url, position, resume_paused);
    }

    fn fail_active_stream(self: &Arc<Self>, generation: u64) {
        if self
            .stop_current_playback_matching(true, Some(generation), None, false)
            .is_some()
        {
            self.emit_events(vec![SessionEvent::Broadcast(end_file_event("error"))]);
        }
    }

    #[cfg(test)]
    fn emit_time_position_if_changed(self: &Arc<Self>) {
        if let Some(action) = self.step_position_notifier() {
            self.execute_position_notifier_action(action);
        }
    }

    fn execute_position_notifier_action(self: &Arc<Self>, action: PositionNotifierAction) {
        match action {
            PositionNotifierAction::FailActiveStream { generation } => {
                self.fail_active_stream(generation);
            }
            PositionNotifierAction::RetryFailedStream {
                url,
                position,
                generation,
                resume_paused,
            } => {
                self.retry_failed_stream(url, position, generation, resume_paused);
            }
            PositionNotifierAction::LoopSeek {
                a,
                b,
                generation,
                seek_seq,
            } => {
                self.loop_seek_if_still_valid(a, b, generation, seek_seq);
            }
            PositionNotifierAction::VideoEof { generation } => {
                self.on_eof(generation, None);
            }
        }
    }

    /// 定常の再生位置・observer 通知を非ブロッキングに処理し、スレッド合流や再解決を伴う
    /// 稀なブロッキング操作（エラー終了・403 リトライ・A-B ループシーク・映像のみ EOF）のみ
    /// 呼び出し元へ返して `spawn_blocking` へ委譲する。
    fn step_position_notifier(self: &Arc<Self>) -> Option<PositionNotifierAction> {
        let mut video_eof_generation = None;
        let mut retry_source = None;
        let mut cache_event = None;
        let mut frame_drop_event = None;
        let mut pixel_format_changed = false;
        let (position, time_pos_changed) = {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.seek_in_progress {
                return None;
            }
            let audio_error = core
                .playback
                .as_ref()
                .and_then(|playback| playback.stream_error());
            let video_error = core.video.as_ref().and_then(|video| video.shared().error());
            if let Some(error) = audio_error.or(video_error) {
                let retryable = !core.stream_retry_used
                    && is_http_forbidden_message(&error)
                    && core.source_url.as_ref().is_some_and(|url| {
                        should_resolve_with_ytdl(url, self.ytdl_options.enabled)
                    });
                if retryable {
                    core.stream_retry_used = true;
                    let url = core.source_url.clone().expect("retryable URL は存在する");
                    let position = core
                        .playback
                        .as_ref()
                        .map(|playback| playback.position_seconds())
                        .unwrap_or_else(|| fallback_position(&core));
                    retry_source = Some((url, position, core.generation, core.pause));
                } else {
                    let generation = core.generation;
                    return Some(PositionNotifierAction::FailActiveStream { generation });
                }
            }
            if let Some((url, position, generation, resume_paused)) = retry_source {
                return Some(PositionNotifierAction::RetryFailedStream {
                    url,
                    position,
                    generation,
                    resume_paused,
                });
            }
            let position = if let Some(playback) = &core.playback {
                playback.position_seconds()
            } else if core.video.is_some() {
                let unclamped = fallback_position_unclamped(&core);
                if !self.window_link.is_window_mode() {
                    if let Some(video) = core.video.clone() {
                        // IPC only モードには映像 surface がないため、表示キューはここで消費する。
                        // duration クランプ前の時刻を使い、末尾 PTS が duration を超える入力も取り出す。
                        let _ = video.shared().take_due_frame(unclamped);
                    }
                }
                clamp_media_position(unclamped, core.duration)
            } else {
                return None;
            };
            // A-B ループは終端処理より先に判定する。B と終端へ同じ監視周期で
            // 達した映像 only 入力でも終了せず A へ戻るため。
            // pause 中は発火させない。一時停止したまま B 以降へシークした
            // 位置を上書きしないための mpv 準拠の振る舞い。
            if !core.pause {
                if let (Some(a), Some(b)) = (core.ab_loop_a, core.ab_loop_b) {
                    if a < b && position >= b {
                        let generation = core.generation;
                        let seek_seq = core.seek_seq;
                        return Some(PositionNotifierAction::LoopSeek {
                            a,
                            b,
                            generation,
                            seek_seq,
                        });
                    }
                }
            }
            let video_eof = core.playback.is_none() && video_eof_reached(&core);
            if video_eof && !core.eof_reached {
                video_eof_generation = Some(core.generation);
            }
            let cache_paused = paused_for_cache(&core);
            if cache_paused != core.paused_for_cache {
                core.paused_for_cache = cache_paused;
                cache_event = Some(Value::Bool(cache_paused));
            }
            if let Some(video) = core.video.as_ref() {
                let shared = video.shared();
                let drops = shared.dropped_frames();
                if core.last_frame_drop_count != Some(drops) {
                    core.last_frame_drop_count = Some(drops);
                    frame_drop_event = Some(serde_json::json!(drops));
                }
                let pix = shared.pixel_format();
                if core.last_pixel_format != Some(pix) {
                    core.last_pixel_format = Some(pix);
                    pixel_format_changed = true;
                }
            }
            let time_pos_changed = !core
                .last_time_pos
                .is_some_and(|last| (last - position).abs() < 0.01);
            if !time_pos_changed
                && video_eof_generation.is_none()
                && cache_event.is_none()
                && frame_drop_event.is_none()
                && !pixel_format_changed
            {
                return None;
            }
            if time_pos_changed {
                core.last_time_pos = Some(position);
            }
            (position, time_pos_changed)
        };
        let mut events = Vec::new();
        if let Some(value) = cache_event {
            events.extend(self.observer_events("paused-for-cache", value));
        }
        if let Some(value) = frame_drop_event {
            events.extend(self.observer_events("frame-drop-count", value));
        }
        if pixel_format_changed {
            for property in ["video-params", "video-out-params"] {
                if let Some(value) = self.property_value(property) {
                    events.extend(self.observer_events(property, value));
                }
            }
        }
        if time_pos_changed {
            events.extend(self.observer_events("time-pos", serde_json::json!(position)));
        }
        if !events.is_empty() {
            self.emit_events(events);
        }
        video_eof_generation.map(|generation| PositionNotifierAction::VideoEof { generation })
    }
}

impl Drop for PlayerSession {
    fn drop(&mut self) {
        self.join_previous_teardown();
        self.sink.release_idle_stream();
    }
}

enum PositionNotifierAction {
    FailActiveStream {
        generation: u64,
    },
    RetryFailedStream {
        url: String,
        position: f64,
        generation: u64,
        resume_paused: bool,
    },
    LoopSeek {
        a: f64,
        b: f64,
        generation: u64,
        seek_seq: u64,
    },
    VideoEof {
        generation: u64,
    },
}

fn selected_subtitle_track(core: &SessionCore) -> Option<&SubtitleTrack> {
    match core.sid {
        SidSelection::No => None,
        SidSelection::Track(id) => core.subtitles.iter().find(|track| track.id == id),
        SidSelection::Auto => core
            .subtitles
            .iter()
            .filter(|track| !track.is_failed())
            .find(|track| !track.automatic)
            .or_else(|| {
                core.subtitles
                    .iter()
                    .find(|track| track.automatic && !track.is_failed())
            }),
    }
}

fn loaded_subtitle_lines(
    track: &SubtitleTrack,
    position: f64,
    cancel: Option<&Arc<AtomicBool>>,
) -> Option<Vec<String>> {
    track
        .ensure_loaded_with_cancel(cancel)
        .then(|| track.lines_at(position))
}

fn selected_subtitle_lines(
    selection: SidSelection,
    tracks: &[SubtitleTrack],
    position: f64,
    cancel: Option<&Arc<AtomicBool>>,
) -> Vec<String> {
    match selection {
        SidSelection::No => Vec::new(),
        SidSelection::Track(id) => tracks
            .iter()
            .find(|track| track.id == id)
            .and_then(|track| loaded_subtitle_lines(track, position, cancel))
            .unwrap_or_default(),
        SidSelection::Auto => tracks
            .iter()
            .filter(|track| !track.automatic)
            .chain(tracks.iter().filter(|track| track.automatic))
            .filter(|track| !track.is_failed())
            .take(2)
            .find_map(|track| loaded_subtitle_lines(track, position, cancel))
            .unwrap_or_default(),
    }
}

fn sid_json(selection: SidSelection) -> Value {
    match selection {
        SidSelection::Auto => Value::String("auto".to_string()),
        SidSelection::No => Value::String("no".to_string()),
        SidSelection::Track(id) => serde_json::json!(id),
    }
}

fn track_list_json(core: &SessionCore) -> Value {
    let selected_id = selected_subtitle_track(core).map(|track| track.id);
    Value::Array(
        core.subtitles
            .iter()
            .map(|track| {
                serde_json::json!({
                    "id": track.id,
                    "type": "sub",
                    "lang": track.language,
                    "title": if track.automatic { "自動生成" } else { "" },
                    "selected": Some(track.id) == selected_id && core.sid != SidSelection::No,
                    "external": true,
                    "codec": "webvtt",
                })
            })
            .collect(),
    )
}

fn video_eof_reached(core: &SessionCore) -> bool {
    if core.pause {
        return false;
    }
    let Some(video) = core.video.as_ref() else {
        return false;
    };
    video.shared().is_eof() && video.shared().queue_len() == 0
}

fn paused_for_cache(core: &SessionCore) -> bool {
    if core.pause || core.eof_reached || core.seek_in_progress {
        return false;
    }
    let audio_starved = core
        .playback
        .as_ref()
        .and_then(|playback| playback.streaming_buffer())
        .is_some_and(|stream| !stream.is_eof() && stream.buffered_frames() == 0);
    let video_starved = core
        .video
        .as_ref()
        .is_some_and(|video| !video.shared().is_eof() && video.shared().queue_len() == 0);
    audio_starved || video_starved
}

fn position_notifier_active(paused: bool, loaded: bool) -> bool {
    !paused && loaded
}

fn fallback_position_unclamped(core: &SessionCore) -> f64 {
    let elapsed = if core.pause {
        0.0
    } else {
        core.fallback_started.elapsed().as_secs_f64() * core.speed.max(0.0)
    };
    core.fallback_base + elapsed
}

fn clamp_media_position(position: f64, duration: Option<f64>) -> f64 {
    match duration {
        Some(duration) if duration.is_finite() && duration > 0.0 => position.min(duration),
        _ => position,
    }
}

/// コマ送りの目標時刻を算出する。
/// 画面へ提示済みのフレーム PTS（内挿ペーシングで確定音声位置より先行した場合を含む）が
/// 有効範囲にあれば、前進・後退とも表示中フレームを起点に ±1 フレームだけ進める。
fn compute_frame_step_target(
    direction: i32,
    position: f64,
    interval: f64,
    speed: f64,
    presented_pts: Option<f64>,
    fallback_backward_pts: impl FnOnce() -> Option<f64>,
) -> f64 {
    let max_forward_lead =
        crate::clock::MAX_CLOCK_INTERPOLATION_SECONDS * speed.max(1.0) + interval * 1.5;
    let valid_presented = presented_pts
        .filter(|&pts| pts >= position - interval * 1.5 && pts <= position + max_forward_lead);
    if direction < 0 {
        if let Some(pts) = valid_presented {
            pts - interval
        } else {
            match fallback_backward_pts() {
                Some(pts) if (position - pts) <= interval * 1.5 => pts - interval,
                _ => position - interval,
            }
        }
    } else if let Some(pts) = valid_presented {
        pts + interval
    } else {
        position + interval
    }
}

#[cfg(windows)]
type SharedZeroCopyDevice = Option<crate::render::D3d11SharedDeviceContext>;
#[cfg(not(windows))]
#[derive(Clone, Default)]
struct SharedZeroCopyDevice;

#[cfg(test)]
fn default_shared_zero_copy_device() -> SharedZeroCopyDevice {
    #[cfg(windows)]
    {
        None
    }
    #[cfg(not(windows))]
    {
        SharedZeroCopyDevice
    }
}

fn wait_shared_zero_copy_device(
    window_link: &WindowPlaybackLink,
    cancel: &AtomicBool,
) -> SharedZeroCopyDevice {
    #[cfg(windows)]
    {
        window_link
            .wait_for_renderer(Duration::from_secs(2), Some(cancel))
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

fn fallback_position(core: &SessionCore) -> f64 {
    clamp_media_position(fallback_position_unclamped(core), core.duration)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn load_media_file(
    path: &Path,
    output_spec: crate::model::AudioSpec,
    start: f64,
    cancel: Option<Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
) -> Result<LoadedMedia, crate::error::YtbError> {
    load_media_file_with_device(
        path,
        output_spec,
        start,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        default_shared_zero_copy_device(),
    )
}

#[allow(clippy::too_many_arguments)]
fn load_media_file_with_device(
    path: &Path,
    output_spec: crate::model::AudioSpec,
    start: f64,
    cancel: Option<Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    shared_device: SharedZeroCopyDevice,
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
    let streaming_audio = opened
        .audio
        .map(|stream| {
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
        title,
        subtitles: Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
fn load_media_target_with_diagnostics<F>(
    url: &str,
    output_spec: crate::model::AudioSpec,
    start: f64,
    ytdl_options: &YtdlOptions,
    format_expression: &str,
    cancel: Option<Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    shared_device: SharedZeroCopyDevice,
    before_decoder_init: F,
) -> (
    Result<LoadedMedia, crate::error::YtbError>,
    Vec<YtdlDiagnostic>,
)
where
    F: Fn(),
{
    if !should_resolve_with_ytdl(url, ytdl_options.enabled) {
        before_decoder_init();
        return (
            load_media_file_with_device(
                Path::new(url),
                output_spec,
                start,
                cancel,
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                shared_device,
            ),
            Vec::new(),
        );
    }
    let resolver = match cancel.clone() {
        Some(cancel) => YtdlResolver::with_cancel(ytdl_options.clone(), cancel),
        None => YtdlResolver::new(ytdl_options.clone()),
    };
    let result = load_media_target_with_resolver_and_device_hook(
        url,
        output_spec,
        start,
        ytdl_options,
        format_expression,
        &resolver,
        cancel.as_ref(),
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        shared_device,
        &before_decoder_init,
    );
    (result, resolver.take_diagnostics())
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn load_media_target_with_resolver(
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
) -> Result<LoadedMedia, crate::error::YtbError> {
    load_media_target_with_resolver_and_device(
        url,
        output_spec,
        start,
        ytdl_options,
        format_expression,
        resolver,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        default_shared_zero_copy_device(),
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn load_media_target_with_resolver_and_device(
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
) -> Result<LoadedMedia, crate::error::YtbError> {
    load_media_target_with_resolver_and_device_hook(
        url,
        output_spec,
        start,
        ytdl_options,
        format_expression,
        resolver,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        shared_device,
        &|| {},
    )
}

#[allow(clippy::too_many_arguments)]
fn load_media_target_with_resolver_and_device_hook(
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
    let first = load_resolved_media_once(
        url,
        output_spec,
        start,
        ytdl_options,
        format_expression,
        resolver,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        shared_device.clone(),
        before_decoder_init,
    );
    match first {
        Err(error) if error.is_http_forbidden() => {
            tracing::warn!("ストリーム URL が 403 を返したため 1 回だけ再解決する");
            load_resolved_media_once(
                url,
                output_spec,
                start,
                ytdl_options,
                format_expression,
                resolver,
                cancel,
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                shared_device,
                before_decoder_init,
            )
        }
        result => result,
    }
}

#[allow(clippy::too_many_arguments)]
fn load_resolved_media_once(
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
    let manifest = resolver.resolve(url, format_expression)?;
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
        return Err(crate::error::YtbError::StreamResolution(
            "loadfile がキャンセルされました".to_string(),
        ));
    }
    load_stream_manifest_with_options(
        &manifest,
        output_spec,
        start,
        ytdl_options,
        cancel,
        hwdec,
        cache_capacity_bytes,
        forward_capacity_bytes,
        shared_device,
        false,
        before_decoder_init,
    )
}

fn should_resolve_with_ytdl(url: &str, enabled: bool) -> bool {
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
fn load_stream_manifest_with_options<F>(
    manifest: &StreamManifest,
    output_spec: crate::model::AudioSpec,
    start: f64,
    ytdl_options: &YtdlOptions,
    cancel: Option<&Arc<AtomicBool>>,
    hwdec: HwDecodeMode,
    cache_capacity_bytes: usize,
    forward_capacity_bytes: usize,
    shared_device: SharedZeroCopyDevice,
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
    let mut demux_video = None;
    let mut demux_audio = None;
    let mut probed_duration = 0.0_f64;
    if same_media_input {
        let opened = SharedPacketDemuxer::open(
            video_input.clone().expect("same input checked"),
            cancel.cloned(),
            forward_capacity_bytes,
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
        let opened = SharedPacketDemuxer::open_with_selection(
            input,
            cancel.cloned(),
            forward_capacity_bytes,
            true,
            false,
        )?;
        probed_duration = opened.duration_seconds;
        demux_video = Some((opened.demuxer, opened.video));
    } else if let Some(input) = audio_input.clone() {
        let opened = SharedPacketDemuxer::open_with_selection(
            input,
            cancel.cloned(),
            forward_capacity_bytes,
            false,
            true,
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
    if start > 0.0 {
        if let Some(demuxer) = &shared_demuxer_for_both {
            demuxer.seek(start)?;
        } else {
            if let Some((demuxer, _)) = &demux_video {
                demuxer.seek(start)?;
            }
            if let Some((Some(demuxer), _)) = &demux_audio {
                demuxer.seek(start)?;
            }
        }
    }
    let live_pts_origin = if manifest.duration_seconds <= 0.0 && probed_duration <= 0.0 {
        let video_start = demux_video
            .as_ref()
            .and_then(|(_, stream)| stream.as_ref())
            .map(DemuxStreamInfo::start_seconds);
        let audio_start = demux_audio
            .as_ref()
            .map(|(_, stream)| stream.start_seconds());
        match (video_start, audio_start) {
            (Some(video), Some(audio)) => Some(video.max(audio)),
            (Some(video), None) => Some(video),
            (None, Some(audio)) => Some(audio),
            (None, None) => None,
        }
    } else {
        None
    };
    let video_fps_hint = manifest.video.as_ref().and_then(|v| v.fps);
    // 旧デコーダ・旧デマクサの回収を新規 D3D11VA/音声デコーダ初期化より前に完了させ、
    // 単一 ID3D11Device やメモリ上限との競合を構造的に排除する。
    before_decoder_init();
    let video = demux_video
        .and_then(|(demuxer, stream)| {
            stream.map(|mut stream| {
                stream.fps_hint = video_fps_hint;
                start_video_handle_shared(
                    demuxer,
                    stream,
                    start,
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
            Some(
                StreamingAudioDecodeHandle::start_shared(
                    demuxer,
                    stream,
                    output_spec,
                    start,
                    probed_duration,
                    live_pts_origin,
                )
                .map(Arc::new),
            )
        })
        .transpose()?;
    let duration = if manifest.duration_seconds.is_finite() && manifest.duration_seconds > 0.0 {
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
        title: manifest.title.clone(),
        subtitles,
    })
}

fn log_level_rank(level: &str) -> Option<u8> {
    match level {
        "fatal" => Some(0),
        "error" => Some(1),
        "warn" => Some(2),
        "info" => Some(3),
        "status" => Some(4),
        "v" => Some(5),
        "debug" => Some(6),
        "trace" => Some(7),
        _ => None,
    }
}

fn outcome(response: CommandResponse) -> CommandOutcome {
    CommandOutcome {
        response,
        events: Vec::new(),
        shutdown: false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::audio::{AudioSinkHandle, NullAudioSink};
    use crate::error::YtbError;

    static FFMPEG_DECODE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn session() -> Arc<PlayerSession> {
        PlayerSession::new(
            Arc::new(NullAudioSink::new()),
            true,
            100.0,
            1.0,
            "auto".to_string(),
        )
    }

    struct SelectiveNullSink {
        inner: NullAudioSink,
        failing_outputs: std::sync::Mutex<Vec<String>>,
    }

    impl SelectiveNullSink {
        fn new(failing_outputs: &[&str]) -> Self {
            Self {
                inner: NullAudioSink::new(),
                failing_outputs: std::sync::Mutex::new(
                    failing_outputs
                        .iter()
                        .map(|value| (*value).to_string())
                        .collect(),
                ),
            }
        }
    }

    impl AudioSink for SelectiveNullSink {
        fn spec(&self) -> crate::model::AudioSpec {
            self.inner.spec()
        }

        fn start(
            &self,
            playback: Arc<PlaybackShared>,
            on_eof: Box<dyn Fn(u64) + Send>,
        ) -> Result<AudioSinkHandle, YtbError> {
            self.inner.start(playback, on_eof)
        }

        fn supports_output_device(&self, _device_name: &str) -> bool {
            true
        }

        fn start_on_device(
            &self,
            playback: Arc<PlaybackShared>,
            device_name: &str,
            on_eof: Box<dyn Fn(u64) + Send>,
        ) -> Result<AudioSinkHandle, YtbError> {
            if self
                .failing_outputs
                .lock()
                .expect("failing outputs poisoned")
                .iter()
                .any(|failing| failing == device_name)
            {
                return Err(YtbError::InvalidInput(format!(
                    "test output is unavailable: {device_name}"
                )));
            }
            self.inner.start_on_device(playback, device_name, on_eof)
        }
    }

    fn ffmpeg_executable() -> std::path::PathBuf {
        let root = std::env::var("FFMPEG_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../.ffmpeg-cache")
                    .join(if cfg!(windows) { "windows" } else { "linux" })
                    .join("ffmpeg")
            });
        root.join("bin").join(if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        })
    }

    fn generate_sar_video(path: &Path) {
        let output = std::process::Command::new(ffmpeg_executable())
            .args(["-hide_banner", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x48:rate=10:duration=0.5",
                "-vf",
                "setsar=2/1,format=yuv420p",
                "-c:v",
                "libaom-av1",
                "-cpu-used",
                "8",
            ])
            .arg(path)
            .output()
            .expect("ffmpeg を起動できること");
        assert!(
            output.status.success(),
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn session_with_sar_video() -> (tempfile::TempDir, Arc<PlayerSession>) {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("sar.mkv");
        generate_sar_video(&input);
        let session = session();
        let video = Arc::new(crate::ffmpeg::VideoPlaybackHandle::start(&input, 0.0).unwrap());
        {
            let mut core = session.core.lock().expect("session core poisoned");
            core.duration = Some(0.5);
            core.video = Some(video);
        }
        (temp, session)
    }

    fn test_audio_track(spec: crate::model::AudioSpec, seconds: f64) -> crate::model::AudioTrack {
        let frames = (f64::from(spec.sample_rate) * seconds) as usize;
        crate::model::AudioTrack {
            spec,
            samples: vec![0.0; frames * usize::from(spec.channels)],
            duration: seconds,
            title: "fallback-test".to_string(),
        }
    }

    #[test]
    fn get_mpv_version_uses_ytb_player_prefix() {
        let session = session();
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("get_property"), Value::from("mpv-version")],
                request_id: Some(3),
            },
        );
        assert_eq!(outcome.response.error, "success");
        assert!(outcome
            .response
            .data
            .unwrap()
            .as_str()
            .unwrap()
            .starts_with("ytb-player "));
    }

    #[test]
    fn observe_property_returns_initial_event_after_response() {
        let session = session();
        let outcome = session.handle_command(
            7,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(42),
                    Value::from("pause"),
                ],
                request_id: Some(1),
            },
        );
        assert_eq!(outcome.response.error, "success");
        assert_eq!(outcome.events.len(), 1);
    }

    #[test]
    fn p9c_hdr_002_tone_mapping_property_roundtrips_for_all_modes() {
        let session = session();
        for tone_mapping in ToneMapping::ALL {
            let set = session.handle_command(
                1,
                CommandRequest {
                    command: vec![
                        Value::from("set_property"),
                        Value::from("tone-mapping"),
                        Value::from(tone_mapping.as_mpv_name()),
                    ],
                    request_id: Some(1),
                },
            );
            assert_eq!(set.response.error, "success", "{tone_mapping:?}");
            let get = session.handle_command(
                1,
                CommandRequest {
                    command: vec![Value::from("get_property"), Value::from("tone-mapping")],
                    request_id: Some(2),
                },
            );
            assert_eq!(
                get.response
                    .data
                    .and_then(|value| value.as_str().map(str::to_string)),
                Some(tone_mapping.as_mpv_name().to_string()),
                "{tone_mapping:?}"
            );
        }
    }

    #[test]
    fn p9c_input_001_wheel_volume_event_updates_and_notifies_clamped_volume() {
        let session = session();
        session.configure_cache_options(None, None, 5.0);
        let observe = session.handle_command(
            7,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(42),
                    Value::from("volume"),
                ],
                request_id: Some(1),
            },
        );
        assert_eq!(observe.response.error, "success");
        let mut receiver = session.subscribe();
        session
            .window_link
            .push_input_event(crate::window::WindowInputEvent::AdjustVolumeTicks(-1.0));
        session.process_window_input_events();
        assert_eq!(
            session.property_value("volume"),
            Some(serde_json::json!(95.0))
        );
        let event = receiver
            .try_recv()
            .expect("volume property-change が送出されること");
        let SessionEvent::Targeted { client_id, value } = event else {
            panic!("observer 向けイベントになること");
        };
        assert_eq!(client_id, 7);
        assert_eq!(value["event"], "property-change");
        assert_eq!(value["name"], "volume");
        assert_eq!(value["data"], 95.0);

        session
            .window_link
            .push_input_event(crate::window::WindowInputEvent::AdjustVolumeTicks(100.0));
        session.process_window_input_events();
        assert_eq!(
            session.property_value("volume"),
            Some(serde_json::json!(100.0))
        );
    }

    #[test]
    fn p9c_input_002_comma_and_dot_events_drive_silent_frame_steps() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let (_temp, session) = session_with_sar_video();
        session
            .window_link
            .push_input_event(crate::window::WindowInputEvent::SilentFrameStep);
        session.process_window_input_events();
        let forward = session
            .property_value("time-pos")
            .and_then(|value| value.as_f64());
        assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
        assert!(
            forward.is_some_and(|value| value > 0.0),
            ". 入力で 1 フレーム進むこと: {forward:?}"
        );

        session
            .window_link
            .push_input_event(crate::window::WindowInputEvent::SilentFrameBackStep);
        session.process_window_input_events();
        let backward = session
            .property_value("time-pos")
            .and_then(|value| value.as_f64());
        assert!(
            backward.is_some_and(|value| value < forward.unwrap()),
            ", 入力で 1 フレーム戻ること: forward={forward:?}, backward={backward:?}"
        );
        assert!(session.window_link.drain_input_events().is_empty());
    }

    #[test]
    fn p9c_shot_001_concurrent_screenshots_reuse_renderer_and_write_valid_png() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let (temp, session) = session_with_sar_video();
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let ready = {
                let core = session.core.lock().expect("session core poisoned");
                core.video
                    .as_ref()
                    .is_some_and(|video| video.shared().frame_for_screenshot(0.0).is_some())
            };
            if ready {
                break;
            }
            assert!(Instant::now() < deadline, "decode 済みフレームを待てること");
            std::thread::sleep(Duration::from_millis(5));
        }
        let output = temp.path().join("shot.png");
        std::thread::scope(|scope| {
            let first = scope.spawn(|| session.screenshot_to_file(&output, Some(1)));
            let second = scope.spawn(|| session.screenshot_to_file(&output, Some(2)));
            let first = first.join().expect("first screenshot thread");
            let second = second.join().expect("second screenshot thread");
            assert_eq!(first.response.error, "success");
            assert_eq!(second.response.error, "success");
        });
        assert!(session
            .offscreen_renderer
            .lock()
            .expect("offscreen renderer poisoned")
            .is_some());
        let png = std::fs::read(&output).expect("PNG が残ること");
        assert_eq!(&png[..8], [137, 80, 78, 71, 13, 10, 26, 10]);
        assert!(!std::fs::read_dir(temp.path())
            .expect("tempdir を読めること")
            .any(|entry| entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")));
    }

    #[test]
    fn p9c_sar_001_video_params_and_video_out_params_report_display_aspect() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let (_temp, session) = session_with_sar_video();
        for property in ["video-params", "video-out-params"] {
            let value = session.property_value(property).expect(property);
            assert_eq!(value["w"], 64);
            assert_eq!(value["h"], 48);
            assert_eq!(value["dw"], 128);
            assert_eq!(value["dh"], 48);
            assert!(
                (value["aspect"].as_f64().unwrap() - (8.0 / 3.0)).abs() < 0.0001,
                "{property}: {value}"
            );
        }
    }

    #[test]
    fn unknown_property_uses_mpv_error_words() {
        let session = session();
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("get_property"), Value::from("unknown")],
                request_id: None,
            },
        );
        assert_eq!(outcome.response.error, "property unavailable");
    }

    #[test]
    fn p7_hdr_006_tone_mapping_properties_roundtrip() {
        let session = session();
        let outcome = session.set_property("tone-mapping", Value::from("hable"), None);
        assert_eq!(outcome.response.error, "success");
        assert_eq!(
            session.property_value("tone-mapping"),
            Some(Value::from("hable"))
        );
        let outcome = session.set_property("hdr-compute-peak", Value::Bool(true), None);
        assert_eq!(outcome.response.error, "success");
        assert_eq!(
            session.property_value("hdr-compute-peak"),
            Some(Value::Bool(true))
        );
        let outcome = session.set_property("tone-mapping", Value::from("unknown"), None);
        assert_eq!(outcome.response.error, "invalid parameter");
    }

    #[test]
    fn p6_ipc_001_window_properties_are_runtime_writable_and_observable() {
        let session = session();
        for (index, property) in [
            "fullscreen",
            "window-maximized",
            "geometry",
            "ontop",
            "border",
        ]
        .into_iter()
        .enumerate()
        {
            let outcome = session.handle_command(
                1,
                CommandRequest {
                    command: vec![
                        Value::from("observe_property"),
                        Value::from(80 + index as u64),
                        Value::from(property),
                    ],
                    request_id: Some(10 + index as u64),
                },
            );
            assert_eq!(outcome.response.error, "success", "{property}");
        }

        for (property, value, expected) in [
            ("fullscreen", Value::from(true), Value::from(true)),
            ("window-maximized", Value::from(true), Value::from(true)),
            (
                "geometry",
                Value::from("480x270-40-40"),
                Value::from("480x270-40-40"),
            ),
            ("ontop", Value::from(true), Value::from(true)),
            ("border", Value::from(false), Value::from(false)),
        ] {
            let outcome = session.handle_command(
                1,
                CommandRequest {
                    command: vec![Value::from("set_property"), Value::from(property), value],
                    request_id: Some(30),
                },
            );
            assert_eq!(outcome.response.error, "success", "{property}");
            assert!(
                outcome.events.iter().any(|event| match event {
                    SessionEvent::Targeted { value, .. } => {
                        value.get("name").and_then(Value::as_str) == Some(property)
                            && value.get("data") == Some(&expected)
                    }
                    SessionEvent::Broadcast(_) => false,
                }),
                "{property} の property-change がありません"
            );
            assert_eq!(session.property_value(property), Some(expected));
        }

        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("set_property"),
                    Value::from("geometry"),
                    Value::from(""),
                ],
                request_id: Some(31),
            },
        );
        assert_eq!(outcome.response.error, "success");
        assert_eq!(session.property_value("geometry"), Some(Value::from("")));
    }

    #[test]
    fn p6_geo_001_invalid_geometry_uses_mpv_error_words() {
        let session = session();
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("set_property"),
                    Value::from("geometry"),
                    Value::from("garbage"),
                ],
                request_id: Some(32),
            },
        );
        assert_eq!(outcome.response.error, "invalid parameter");
    }

    #[test]
    fn p6_aud_001_device_switch_rebuilds_stream_without_rewinding_clock() {
        let session = session();
        let spec = session.sink.spec();
        let frames = spec.sample_rate as usize * 5;
        let track = crate::model::AudioTrack {
            spec,
            samples: vec![0.0; frames * usize::from(spec.channels)],
            duration: 5.0,
            title: "device-switch".to_string(),
        };
        session.finish_load(0, track, 0.0);
        let before = wait_for_time_pos(&session, 0.03);
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("set_property"),
                    Value::from("audio-device"),
                    Value::from("virtual-output"),
                ],
                request_id: Some(33),
            },
        );
        assert_eq!(outcome.response.error, "success");
        let playback = session
            .core
            .lock()
            .expect("session core poisoned")
            .playback
            .clone()
            .expect("再生中であること");
        assert_eq!(playback.output_epoch(), 1);
        let after = playback.position_seconds();
        assert!(after + 1e-6 >= before, "before={before}, after={after}");
        let continued = wait_for_time_pos(&session, after + 0.01);
        assert!(continued >= after, "after={after}, continued={continued}");
        assert_eq!(
            session.property_value("audio-device"),
            Some(Value::from("virtual-output"))
        );
        session.stop_current_playback(false);
    }

    #[test]
    fn p6_aud_007_unavailable_configured_device_falls_back_to_auto_on_load() {
        let sink = Arc::new(SelectiveNullSink::new(&["missing-output"]));
        let session =
            PlayerSession::new(sink.clone(), true, 100.0, 1.0, "missing-output".to_string());
        session.finish_load(0, test_audio_track(sink.spec(), 2.0), 0.0);
        assert_eq!(
            session.property_value("audio-device"),
            Some(Value::from("auto"))
        );
        let position = wait_for_time_pos(&session, 0.02);
        assert!(position > 0.0, "auto 退避後も再生位置が進むこと");
        session.stop_current_playback(false);
    }

    #[test]
    fn p6_aud_008_failed_switch_and_restore_falls_back_to_auto_without_stopping_clock() {
        let sink = Arc::new(SelectiveNullSink::new(&["bad-output", "previous-output"]));
        let session = PlayerSession::new(sink.clone(), true, 100.0, 1.0, "auto".to_string());
        session.finish_load(0, test_audio_track(sink.spec(), 3.0), 0.0);
        let before = wait_for_time_pos(&session, 0.02);
        let observe = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(90),
                    Value::from("audio-device"),
                ],
                request_id: Some(35),
            },
        );
        assert_eq!(observe.response.error, "success");
        session
            .core
            .lock()
            .expect("session core poisoned")
            .audio_device = "previous-output".to_string();
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("set_property"),
                    Value::from("audio-device"),
                    Value::from("bad-output"),
                ],
                request_id: Some(34),
            },
        );
        assert_eq!(outcome.response.error, "success");
        assert!(
            outcome.events.iter().any(|event| match event {
                SessionEvent::Targeted { value, .. } => {
                    value.get("name").and_then(Value::as_str) == Some("audio-device")
                        && value.get("data") == Some(&Value::from("auto"))
                }
                SessionEvent::Broadcast(_) => false,
            }),
            "auto 退避の property-change がありません"
        );
        assert_eq!(
            session.property_value("audio-device"),
            Some(Value::from("auto"))
        );
        let continued = wait_for_time_pos(&session, before + 0.01);
        assert!(
            continued >= before,
            "before={before}, continued={continued}"
        );
        session.stop_current_playback(false);
    }

    fn wait_for_time_pos(session: &Arc<PlayerSession>, target: f64) -> f64 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let position = session
                .property_value("time-pos")
                .and_then(|value| value.as_f64())
                .expect("time-pos が取得できること");
            if position >= target {
                return position;
            }
            assert!(
                Instant::now() < deadline,
                "time-pos が {target} へ達しません"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn loadfile_start_offset_is_not_counted_twice() {
        let session = session();
        let spec = session.sink.spec();
        let frames = (spec.sample_rate as usize) / 5;
        let track = crate::model::AudioTrack {
            spec,
            samples: vec![0.0; frames * usize::from(spec.channels)],
            duration: 0.2,
            title: "start-test".to_string(),
        };
        session.finish_load(0, track, 0.1);
        let position = session
            .property_value("time-pos")
            .and_then(|value| value.as_f64())
            .expect("time-pos が取得できること");
        assert!((0.09..0.14).contains(&position), "position={position}");
        assert!(position < 0.15, "position={position}");
        session.stop_current_playback(false);
    }

    #[test]
    fn p3_fmt_001_ytdl_format_is_runtime_writable_and_observable() {
        let session = session();
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("set_property"),
                    Value::from("ytdl-format"),
                    Value::from("bestvideo[height<=720]+bestaudio/best"),
                ],
                request_id: Some(9),
            },
        );
        assert_eq!(outcome.response.error, "success");
        assert_eq!(
            session
                .property_value("ytdl-format")
                .and_then(|value| value.as_str().map(str::to_string)),
            Some("bestvideo[height<=720]+bestaudio/best".to_string())
        );
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("change-list"),
                    Value::from("ytdl-raw-options"),
                    Value::from("append"),
                    Value::from("verbose="),
                ],
                request_id: Some(10),
            },
        );
        assert_eq!(outcome.response.error, "success");
        let (options, _) = session.current_ytdl_options();
        assert_eq!(options.raw_options, vec!["verbose=".to_string()]);
    }

    #[test]
    fn p3_ipc_001_youtube_watch_url_uses_internal_ytdl_resolution() {
        assert!(should_resolve_with_ytdl(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            true
        ));
        assert!(should_resolve_with_ytdl(
            "https://youtu.be/dQw4w9WgXcQ",
            true
        ));
        assert!(!should_resolve_with_ytdl(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            false
        ));
        assert!(!should_resolve_with_ytdl("C:/media/av.mp4", true));
    }

    #[test]
    fn p9_ytdl_101_stale_generation_does_not_emit_diagnostics_or_end_file() {
        let session = session();
        let mut events = session.subscribe();
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("request_log_messages"), Value::from("error")],
                request_id: Some(1),
            },
        );
        assert_eq!(outcome.response.error, "success");
        let stale_generation = session
            .core
            .lock()
            .expect("session core poisoned")
            .generation;
        session
            .core
            .lock()
            .expect("session core poisoned")
            .generation += 1;
        session.fail_load(
            stale_generation,
            "old load failed".to_string(),
            vec![YtdlDiagnostic {
                level: "error".to_string(),
                text: "ERROR: stale\n".to_string(),
            }],
        );
        assert!(
            events.try_recv().is_err(),
            "旧世代の loadfile イベントが配信されました"
        );
    }

    struct SequenceResolver {
        outcomes: Mutex<VecDeque<Result<StreamManifest, crate::error::YtbError>>>,
        calls: AtomicUsize,
    }

    impl StreamResolver for SequenceResolver {
        fn resolve(
            &self,
            _url: &str,
            _format_expression: &str,
        ) -> Result<StreamManifest, crate::error::YtbError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            self.outcomes
                .lock()
                .expect("resolver outcomes poisoned")
                .pop_front()
                .expect("resolver outcome remains")
        }
    }

    fn write_test_wav(path: &std::path::Path) {
        let sample_rate = 48_000_u32;
        let frames = 4_800_u32;
        let data_size = frames * 2;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_size).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2_u16.to_le_bytes());
        bytes.extend_from_slice(&16_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_size.to_le_bytes());
        bytes.resize(bytes.len() + data_size as usize, 0);
        std::fs::write(path, bytes).unwrap();
    }

    fn audio_manifest(path: &std::path::Path) -> StreamManifest {
        StreamManifest {
            original_url: "https://www.youtube.com/watch?v=test".to_string(),
            title: "manifest-test".to_string(),
            duration_seconds: 0.1,
            format_expression: "bestaudio".to_string(),
            selected_format_id: "audio".to_string(),
            video: None,
            audio: Some(crate::model::StreamSource {
                url: path.to_string_lossy().to_string(),
                format_id: "audio".to_string(),
                protocol: "file".to_string(),
                extension: "wav".to_string(),
                headers: Default::default(),
                codec: "pcm_s16le".to_string(),
                width: None,
                height: None,
                fps: None,
            }),
            subtitles: Vec::new(),
            expires_at_unix: None,
            resolution_args: Vec::new(),
        }
    }

    #[test]
    fn p3_retry_001_forbidden_stream_is_resolved_exactly_once_more() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let wav = temp.path().join("audio.wav");
        write_test_wav(&wav);
        let resolver = SequenceResolver {
            outcomes: Mutex::new(VecDeque::from([
                Err(crate::error::YtbError::Ffmpeg(
                    "HTTP 403 Forbidden".to_string(),
                )),
                Ok(audio_manifest(&wav)),
            ])),
            calls: AtomicUsize::new(0),
        };
        let media = load_media_target_with_resolver(
            "https://www.youtube.com/watch?v=test",
            crate::model::AudioSpec::null_default(),
            0.0,
            &YtdlOptions::default(),
            "bestaudio",
            &resolver,
            None,
            HwDecodeMode::No,
            crate::ffmpeg::FRAME_CACHE_CAPACITY_BYTES,
            DEFAULT_DEMUXER_MAX_BYTES,
        )
        .unwrap();
        assert_eq!(resolver.calls.load(Ordering::Acquire), 2);
        assert!(media.streaming_audio.is_some());
        assert_eq!(media.title, "manifest-test");
        if let Some(handle) = media.streaming_audio {
            handle.stop();
        }
    }

    #[test]
    fn p3_retry_002_non_forbidden_error_is_not_resolved_again() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let resolver = SequenceResolver {
            outcomes: Mutex::new(VecDeque::from([Err(crate::error::YtbError::Ffmpeg(
                "network timeout".to_string(),
            ))])),
            calls: AtomicUsize::new(0),
        };
        assert!(load_media_target_with_resolver(
            "https://www.youtube.com/watch?v=test",
            crate::model::AudioSpec::null_default(),
            0.0,
            &YtdlOptions::default(),
            "bestaudio",
            &resolver,
            None,
            HwDecodeMode::No,
            crate::ffmpeg::FRAME_CACHE_CAPACITY_BYTES,
            DEFAULT_DEMUXER_MAX_BYTES,
        )
        .is_err());
        assert_eq!(resolver.calls.load(Ordering::Acquire), 1);
    }
    #[test]
    fn p3_sec_003_youtube_url_detection_uses_host_and_path_boundaries() {
        assert!(should_resolve_with_ytdl(
            "https://www.youtube.com/watch?v=test",
            true
        ));
        assert!(should_resolve_with_ytdl("https://youtu.be/abc", true));
        assert!(should_resolve_with_ytdl(
            "https://www.youtube.com/shorts/abc",
            true
        ));
        assert!(should_resolve_with_ytdl(
            "HTTPS://www.youtube.com/watch?v=test&ab_channel=@handle",
            true
        ));
        for url in [
            "https://evil-youtube.com/watch?v=test",
            "https://youtube.com.evil/watch?v=test",
            "https://youtu.be.evil/abc",
            "https://user@youtube.com/watch?v=test",
            "ftp://www.youtube.com/watch?v=test",
            "https://www.youtube.com/watchevil",
            "https://www.youtube.com/shorts/",
            r"https://evil.example\.youtube.com/watch?v=1",
        ] {
            assert!(!should_resolve_with_ytdl(url, true), "{url}");
        }
    }

    #[test]
    fn p3_error_001_non_forbidden_stream_error_emits_end_file_error_once() {
        let session = session();
        let mut events = session.subscribe();
        let spec = crate::model::AudioSpec::null_default();
        let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(spec, 1.0));
        let track = AudioTrack {
            spec,
            samples: Vec::new(),
            duration: 1.0,
            title: "stream".to_string(),
        };
        let playback = PlaybackShared::new_streaming(
            track,
            PlaybackControl::new(false, 100.0),
            0.0,
            Arc::clone(&buffer),
        );
        {
            let mut core = session.core.lock().expect("session core poisoned");
            core.playback = Some(playback);
            core.duration = Some(1.0);
        }
        buffer.set_error("network timeout".to_string());
        session.emit_time_position_if_changed();
        let mut end_files = 0;
        while let Ok(event) = events.try_recv() {
            if let SessionEvent::Broadcast(value) = event {
                if value.get("event").and_then(Value::as_str) == Some("end-file")
                    && value.get("reason").and_then(Value::as_str) == Some("error")
                {
                    end_files += 1;
                }
            }
        }
        assert_eq!(end_files, 1);
        assert!(session
            .core
            .lock()
            .expect("session core poisoned")
            .playback
            .is_none());
        session.emit_time_position_if_changed();
        while events.try_recv().is_ok() {}
    }
    #[test]
    fn p3_retry_004_resume_paused_state_is_preserved_across_reload() {
        let session = session();
        let track = AudioTrack {
            spec: crate::model::AudioSpec::null_default(),
            samples: vec![0.0; 96],
            duration: 0.001,
            title: "paused".to_string(),
        };
        let media = LoadedMedia {
            duration: track.duration,
            title: track.title.clone(),
            audio_track: Some(track),
            streaming_audio: None,
            video: None,
            subtitles: Vec::new(),
        };
        session.core.lock().expect("session core poisoned").pause = true;
        session.finish_media_load(0, media, 0.0, true, Vec::new());
        assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
        let core = session.core.lock().expect("session core poisoned");
        assert!(core.pause);
        assert!(core.playback.as_ref().expect("playback").control().paused);
    }
    #[test]
    fn p3_cancel_001_stale_spawn_does_not_replace_active_load_cancel() {
        let session = session();
        let current_cancel = Arc::new(AtomicBool::new(false));
        {
            let mut core = session.core.lock().expect("session core poisoned");
            core.generation = 1;
            core.active_load_cancel = Some(Arc::clone(&current_cancel));
        }
        session.spawn_load(0, " stale".to_string(), 0.0, false);
        let core = session.core.lock().expect("session core poisoned");
        assert!(core
            .active_load_cancel
            .as_ref()
            .is_some_and(|cancel| Arc::ptr_eq(cancel, &current_cancel)));
    }

    #[test]
    fn p3_cancel_002_shutdown_spawn_is_not_registered() {
        let session = session();
        session.shutdown_tx.send_replace(true);
        session.spawn_load(0, "shutdown".to_string(), 0.0, false);
        assert!(session
            .core
            .lock()
            .expect("session core poisoned")
            .active_load_cancel
            .is_none());
    }

    #[test]
    fn p3_load_001_source_and_retry_reset_move_with_load_generation() {
        let session = session();
        {
            let mut core = session.core.lock().expect("session core poisoned");
            core.stream_retry_used = true;
        }
        let (_, generation) =
            session.stop_current_playback_for_load("https://www.youtube.com/watch?v=test");
        let core = session.core.lock().expect("session core poisoned");
        assert_eq!(core.generation, generation);
        assert_eq!(
            core.source_url.as_deref(),
            Some("https://www.youtube.com/watch?v=test")
        );
        assert!(!core.stream_retry_used);
    }

    #[test]
    fn p5_sid_001_same_source_load_preserves_sid_and_other_source_resets_it() {
        let session = session();
        {
            let mut core = session.core.lock().expect("session core poisoned");
            core.source_url = Some("https://www.youtube.com/watch?v=test".to_string());
            core.sid = SidSelection::Track(2);
        }
        session.stop_current_playback_for_load("https://www.youtube.com/watch?v=test");
        assert_eq!(
            session.core.lock().expect("session core poisoned").sid,
            SidSelection::Track(2)
        );

        session.stop_current_playback_for_load("https://www.youtube.com/watch?v=other");
        assert_eq!(
            session.core.lock().expect("session core poisoned").sid,
            SidSelection::Auto
        );
    }

    #[test]
    fn p3_seek_003_emit_position_defers_stream_errors_until_seek_finishes() {
        let session = session();
        let mut events = session.subscribe();
        let spec = crate::model::AudioSpec::null_default();
        let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(spec, 1.0));
        let track = AudioTrack {
            spec,
            samples: Vec::new(),
            duration: 1.0,
            title: "stream".to_string(),
        };
        let playback = PlaybackShared::new_streaming(
            track,
            PlaybackControl::new(false, 100.0),
            0.0,
            Arc::clone(&buffer),
        );
        {
            let mut core = session.core.lock().expect("session core poisoned");
            core.playback = Some(playback);
            core.duration = Some(1.0);
            core.seek_in_progress = true;
        }
        buffer.set_error("HTTP 403 Forbidden".to_string());
        session.emit_time_position_if_changed();
        assert!(events.try_recv().is_err());
        assert!(session
            .core
            .lock()
            .expect("session core poisoned")
            .playback
            .is_some());
    }

    #[test]
    fn p9d_notify_001_position_notifier_is_inactive_when_paused_or_unloaded() {
        assert!(!position_notifier_active(true, true));
        assert!(!position_notifier_active(false, false));
        assert!(position_notifier_active(false, true));
    }

    #[tokio::test]
    async fn p9d_notify_002_notify_enable_prevents_lost_wakeup() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        notify.notify_one();
        tokio::time::timeout(Duration::from_millis(50), notified.as_mut())
            .await
            .expect("事前通知を Lost Wakeup 無しで受け取れること");
    }

    fn generate_av_video(path: &Path) {
        let output = std::process::Command::new(ffmpeg_executable())
            .args(["-hide_banner", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x48:rate=10:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1",
                "-c:v",
                "libaom-av1",
                "-cpu-used",
                "8",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(path)
            .output()
            .expect("ffmpeg を起動できること");
        assert!(
            output.status.success(),
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn p9e_load_001_local_video_uses_bounded_streaming_audio_without_memory_expansion() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("av.mkv");
        generate_av_video(&input);
        let media = load_media_file(
            &input,
            crate::model::AudioSpec::null_default(),
            0.0,
            None,
            HwDecodeMode::No,
            crate::ffmpeg::FRAME_CACHE_CAPACITY_BYTES,
            DEFAULT_DEMUXER_MAX_BYTES,
        )
        .unwrap();
        let streaming = media
            .streaming_audio
            .as_ref()
            .expect("ローカル映像の音声が streaming decode であること");
        let track = media.audio_track.expect("音声トラックがあること");
        assert!(
            track.samples.is_empty(),
            "本番経路で全量メモリ展開しないこと"
        );
        assert_eq!(track.spec, streaming.output_spec());
        assert!(streaming.duration_seconds() > 0.0);
        streaming.stop();
        if let Some(video) = media.video {
            video.stop();
        }
    }

    #[test]
    fn p9e_pause_001_pause_set_during_delayed_load_survives_file_loaded() {
        let session = session();
        let track = AudioTrack {
            spec: crate::model::AudioSpec::null_default(),
            samples: vec![0.0; 96],
            duration: 0.001,
            title: "delayed-pause".to_string(),
        };
        let media = LoadedMedia {
            duration: track.duration,
            title: track.title.clone(),
            audio_track: Some(track),
            streaming_audio: None,
            video: None,
            subtitles: Vec::new(),
        };
        session.core.lock().expect("session core poisoned").pause = true;
        session.finish_media_load(0, media, 0.0, false, Vec::new());
        assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
        let core = session.core.lock().expect("session core poisoned");
        assert!(core.pause);
        assert!(core.playback.as_ref().expect("playback").control().paused);
    }

    #[test]
    fn p9e_cache_001_paused_for_cache_transition_is_observable() {
        let session = session();
        let mut events = session.subscribe();
        let observe = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(55),
                    Value::from("paused-for-cache"),
                ],
                request_id: Some(55),
            },
        );
        assert_eq!(observe.response.error, "success");
        let spec = crate::model::AudioSpec::null_default();
        let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(spec, 1.0));
        let track = AudioTrack {
            spec,
            samples: Vec::new(),
            duration: 1.0,
            title: "cache".to_string(),
        };
        let playback = PlaybackShared::new_streaming(
            track,
            PlaybackControl::new(false, 100.0),
            0.0,
            Arc::clone(&buffer),
        );
        {
            let mut core = session.core.lock().expect("session core poisoned");
            core.playback = Some(playback);
            core.duration = Some(1.0);
        }
        session.emit_time_position_if_changed();
        let mut saw_true = false;
        while let Ok(event) = events.try_recv() {
            if let SessionEvent::Targeted { value, .. } = event {
                saw_true |= value.get("name").and_then(Value::as_str) == Some("paused-for-cache")
                    && value.get("data") == Some(&Value::Bool(true));
            }
        }
        assert!(saw_true, "バッファ枯渇開始の通知があること");
        buffer
            .push_samples(&vec![0.0; usize::from(spec.channels)], || false)
            .unwrap();
        session.emit_time_position_if_changed();
        let mut saw_false = false;
        while let Ok(event) = events.try_recv() {
            if let SessionEvent::Targeted { value, .. } = event {
                saw_false |= value.get("name").and_then(Value::as_str) == Some("paused-for-cache")
                    && value.get("data") == Some(&Value::Bool(false));
            }
        }
        assert!(saw_false, "バッファ回復の通知があること");
    }

    #[test]
    fn p9e_eof_001_video_only_wall_clock_duration_alone_does_not_emit_eof() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let (temp, session) = session_with_sar_video();
        let _keep_temp = temp;
        {
            let mut core = session.core.lock().expect("session core poisoned");
            core.fallback_base = 0.5;
            core.fallback_started = Instant::now();
            assert!(fallback_position(&core) >= 0.5);
            assert!(
                !video_eof_reached(&core),
                "デコーダ EOF と未表示キュー空がそろうまでは EOF にしない"
            );
        }
        session.stop_current_playback(false);
    }

    #[test]
    fn p9e_eof_002_headless_consumer_drains_late_frames_after_duration_clamp() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let (temp, session) = session_with_sar_video();
        let _keep_temp = temp;
        {
            let mut core = session.core.lock().expect("session core poisoned");
            core.fallback_base = 0.5;
            core.fallback_started = Instant::now();
        }
        session.emit_time_position_if_changed();
        let video = {
            let core = session.core.lock().expect("session core poisoned");
            core.video.clone().expect("video")
        };
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !video.shared().is_eof() {
            assert!(
                Instant::now() < deadline,
                "video decoder が EOF へ達すること"
            );
            std::thread::yield_now();
        }
        session.emit_time_position_if_changed();
        let core = session.core.lock().expect("session core poisoned");
        assert!(
            core.eof_reached,
            "duration 到達後も後到着フレームを消費して EOF へ進むこと"
        );
        drop(core);
        session.stop_current_playback(false);
    }

    #[test]
    fn p9e_eof_003_tail_frame_pts_beyond_duration_is_consumed_before_eof() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let (temp, session) = session_with_sar_video();
        let _keep_temp = temp;
        {
            let mut core = session.core.lock().expect("session core poisoned");
            core.duration = Some(0.35);
            core.fallback_base = 0.41;
            core.fallback_started = Instant::now();
        }
        let video = {
            let core = session.core.lock().expect("session core poisoned");
            core.video.clone().expect("video")
        };
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !video.shared().is_eof() {
            assert!(
                Instant::now() < deadline,
                "video decoder が EOF へ達すること"
            );
            std::thread::yield_now();
        }
        session.emit_time_position_if_changed();
        let core = session.core.lock().expect("session core poisoned");
        assert!(
            core.eof_reached,
            "duration を超える末尾 PTS も未クランプ時刻で消費できること"
        );
        drop(core);
        session.stop_current_playback(false);
    }

    #[test]
    fn v41_tel_001_frame_drop_count_none_when_idle_and_reports_dropped_frames_when_playing() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let idle = session();
        assert_eq!(idle.property_value("frame-drop-count"), None);
        let idle_resp = idle.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("get_property"), Value::from("frame-drop-count")],
                request_id: Some(11),
            },
        );
        assert_eq!(idle_resp.response.error, "property unavailable");

        let (_temp, playing) = session_with_sar_video();
        let video = {
            let core = playing.core.lock().expect("session core poisoned");
            core.video.clone().expect("video")
        };
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !video.shared().is_eof() {
            assert!(
                Instant::now() < deadline,
                "video decoder が EOF へ達すること"
            );
            std::thread::yield_now();
        }
        assert_eq!(
            playing.property_value("frame-drop-count"),
            Some(Value::from(0))
        );
        // 末尾時刻へ進めて先行フレームをドロップさせる。
        let _ = video.shared().take_due_frame(1.0);
        let dropped = video.shared().dropped_frames();
        assert!(dropped > 0, "先行フレームがドロップ加算されること");
        let resp = playing.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("get_property"), Value::from("frame-drop-count")],
                request_id: Some(12),
            },
        );
        assert_eq!(resp.response.error, "success");
        assert_eq!(resp.response.data, Some(serde_json::json!(dropped)));

        // observe_property 購読者にも frame-drop-count の変化通知が届くこと
        let mut rx = playing.subscribe();
        let obs = playing.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(91),
                    Value::from("frame-drop-count"),
                ],
                request_id: Some(13),
            },
        );
        assert_eq!(obs.response.error, "success");
        assert!(obs.events.iter().any(|ev| match ev {
            SessionEvent::Targeted { value, .. } => {
                value["event"] == "property-change"
                    && value["name"] == "frame-drop-count"
                    && value["data"] == serde_json::json!(dropped)
            }
            _ => false,
        }));
        playing.emit_time_position_if_changed();
        let mut observed_drop = false;
        while let Ok(ev) = rx.try_recv() {
            if let SessionEvent::Targeted { value, .. } = ev {
                if value["event"] == "property-change"
                    && value["name"] == "frame-drop-count"
                    && value["data"] == serde_json::json!(dropped)
                {
                    observed_drop = true;
                }
            }
        }
        assert!(
            observed_drop,
            "emit_time_position_if_changed が frame-drop-count の変化を observer へ通知すること"
        );
        playing.stop_current_playback(false);
    }

    #[test]
    fn v41_tel_002_video_params_pixelformat_reflects_actual_frame_format() {
        let _decode_lock = FFMPEG_DECODE_TEST_LOCK.lock().unwrap();
        let (_temp, playing) = session_with_sar_video();
        let video = {
            let core = playing.core.lock().expect("session core poisoned");
            core.video.clone().expect("video")
        };
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !video.shared().is_eof() {
            assert!(
                Instant::now() < deadline,
                "video decoder が EOF へ達すること"
            );
            std::thread::yield_now();
        }
        assert_eq!(
            playing.property_value("video-params").unwrap()["pixelformat"],
            "yuv420p"
        );
        let mut rx = playing.subscribe();
        for (id, prop) in [(92, "video-params"), (93, "video-out-params")] {
            let obs = playing.handle_command(
                1,
                CommandRequest {
                    command: vec![
                        Value::from("observe_property"),
                        Value::from(id),
                        Value::from(prop),
                    ],
                    request_id: Some(id),
                },
            );
            assert_eq!(obs.response.error, "success");
        }
        playing.emit_time_position_if_changed();
        while rx.try_recv().is_ok() {}

        let p010_frame = crate::model::TimedYuv420Frame::new(
            0.5,
            crate::model::Yuv420Frame::new_semi_planar(
                4,
                4,
                10,
                1,
                1,
                true,
                vec![0u8; 4 * 4 * 2],
                vec![0u8; 4 * 2 * 2],
            ),
        );
        video.shared().present_step_frame(p010_frame);
        for property in ["video-params", "video-out-params"] {
            let value = playing.property_value(property).expect(property);
            assert_eq!(value["pixelformat"], "p010le", "{property}: {value}");
        }
        playing.emit_time_position_if_changed();
        let mut notified_props = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let SessionEvent::Targeted { value, .. } = ev {
                if value["event"] == "property-change" && value["data"]["pixelformat"] == "p010le" {
                    if let Some(name) = value["name"].as_str() {
                        notified_props.push(name.to_string());
                    }
                }
            }
        }
        assert!(
            notified_props.contains(&"video-params".to_string())
                && notified_props.contains(&"video-out-params".to_string()),
            "pixelformat 更新時に video-params / video-out-params が再通知されること: {notified_props:?}"
        );

        let nv12_frame = crate::model::Yuv420Frame::new_semi_planar(
            4,
            4,
            8,
            1,
            1,
            false,
            vec![0u8; 16],
            vec![0u8; 8],
        );
        assert_eq!(nv12_frame.pixel_format_name(), "nv12");
        let yuv10_frame = crate::model::Yuv420Frame::new_planar(
            4,
            4,
            10,
            1,
            1,
            false,
            vec![0u8; 32],
            vec![0u8; 8],
            vec![0u8; 8],
        );
        assert_eq!(yuv10_frame.pixel_format_name(), "yuv420p10le");

        playing.stop_current_playback(false);
    }

    #[test]
    fn v42_pace_004_frame_step_uses_presented_pts_across_interpolated_pacing_lead() {
        let interval = 1.0 / 60.0;
        let make_frame = |pts: f64| {
            crate::model::TimedYuv420Frame::new(
                pts,
                crate::model::Yuv420Frame::new_planar(
                    2,
                    2,
                    8,
                    1,
                    1,
                    false,
                    vec![0; 4],
                    vec![128; 1],
                    vec![128; 1],
                ),
            )
        };

        // 1.0x: 確定音声位置 1.000s に対し、内挿ペーシング位置 1.010s で 1.0167s が提示済み
        let shared = crate::ffmpeg::VideoPlaybackShared::with_cache_capacity(
            crate::model::VideoParams {
                width: 2,
                height: 2,
                fps: 60.0,
                sar_num: 1,
                sar_den: 1,
            },
            crate::hdr::VideoColorMetadata::default(),
            1024,
        );
        for pts in [
            1.0,
            1.0 + interval,
            1.0 + interval * 2.0,
            1.0 + interval * 3.0,
        ] {
            shared.push_test_frame_for_pacing(make_frame(pts));
        }
        // 先行 VBlank で 1.000s を表示した後、内挿ペーシング位置 1.010s で 1.0167s が提示済み
        let _ = shared.take_due_frame(1.000).expect("1.0x initial");
        let presented = shared.take_due_frame(1.010).expect("1.0x presented");
        assert!((presented.pts_seconds - (1.0 + interval)).abs() < 1e-6);
        assert_eq!(shared.presented_pts_seconds(), Some(presented.pts_seconds));

        let fwd_target = compute_frame_step_target(
            1,
            1.0,
            interval,
            1.0,
            shared.presented_pts_seconds(),
            || shared.latest_pts_at_or_before(1.0, interval * 0.5),
        );
        assert!((fwd_target - (1.0 + interval * 2.0)).abs() < 1e-6);
        // キュー先頭 (1.0333s) から O(1) で直接取り出せること（シーク退避・ゼロコピー解除しない）
        let stepped = shared
            .take_forward_step_frame(fwd_target)
            .expect("queue fast-path hit at 1.0x");
        assert!((stepped.pts_seconds - (1.0 + interval * 2.0)).abs() < 1e-6);

        let bwd_target =
            compute_frame_step_target(-1, 1.0, interval, 1.0, Some(1.0 + interval), || {
                shared.latest_pts_at_or_before(1.0, interval * 0.5)
            });
        assert!((bwd_target - 1.0).abs() < 1e-6);

        // 2.0x: 確定音声位置 1.000s に対し、内挿 1.030s で 1.0333s が提示済み
        let shared_2x = crate::ffmpeg::VideoPlaybackShared::with_cache_capacity(
            crate::model::VideoParams {
                width: 2,
                height: 2,
                fps: 60.0,
                sar_num: 1,
                sar_den: 1,
            },
            crate::hdr::VideoColorMetadata::default(),
            1024,
        );
        for k in 0..=4 {
            shared_2x.push_test_frame_for_pacing(make_frame(1.0 + interval * k as f64));
        }
        let _ = shared_2x.take_due_frame(1.000).expect("2.0x f0");
        let _ = shared_2x.take_due_frame(1.015).expect("2.0x f1");
        let presented_2x = shared_2x.take_due_frame(1.030).expect("2.0x presented");
        assert!((presented_2x.pts_seconds - (1.0 + interval * 2.0)).abs() < 1e-6);

        let fwd_2x = compute_frame_step_target(
            1,
            1.0,
            interval,
            2.0,
            shared_2x.presented_pts_seconds(),
            || shared_2x.latest_pts_at_or_before(1.0, interval * 0.5),
        );
        assert!((fwd_2x - (1.0 + interval * 3.0)).abs() < 1e-6);
        let stepped_2x = shared_2x
            .take_forward_step_frame(fwd_2x)
            .expect("queue fast-path hit at 2.0x");
        assert!((stepped_2x.pts_seconds - (1.0 + interval * 3.0)).abs() < 1e-6);

        let bwd_2x = compute_frame_step_target(
            -1,
            1.0,
            interval,
            2.0,
            shared_2x.presented_pts_seconds(),
            || shared_2x.latest_pts_at_or_before(1.0, interval * 0.5),
        );
        assert!((bwd_2x - (1.0 + interval)).abs() < 1e-6);

        // 未提示（ヘッドレス）や有効範囲外の古い提示値では音声位置基準へフォールバックすること
        let headless_fwd = compute_frame_step_target(1, 1.0, interval, 1.0, None, || None);
        assert!((headless_fwd - (1.0 + interval)).abs() < 1e-6);
        let stale_fwd = compute_frame_step_target(1, 5.0, interval, 1.0, Some(1.0), || None);
        assert!((stale_fwd - (5.0 + interval)).abs() < 1e-6);
    }

    #[test]
    fn parse_ipc_stream_manifest_accepts_optional_metadata_hints_and_masks_failure_diagnostics() {
        let manifest_with_hints = serde_json::json!({
            "video": {
                "url": "https://rr1---sn-test.googlevideo.com/videoplayback?expire=9999999999&sig=SECRET",
                "headers": {"User-Agent": "Mozilla/5.0"},
                "ext": "mp4",
                "protocol": "https",
                "codec": "av01.0.08M.08",
                "width": 1920,
                "height": 1080,
                "fps": 60.0
            },
            "audio": {
                "url": "https://rr1---sn-test.googlevideo.com/videoplayback?itag=251",
                "headers": {},
                "ext": "webm",
                "protocol": "https"
            },
            "duration_seconds": 120.5,
            "subtitles": [],
            "title": "Hint Test"
        });
        let parsed = parse_ipc_stream_manifest(&manifest_with_hints).expect("hints parsed");
        let video = parsed.video.expect("video present");
        assert_eq!(video.extension, "mp4");
        assert_eq!(video.protocol, "https");
        assert_eq!(video.codec, "av01.0.08M.08");
        assert_eq!(video.width, Some(1920));
        assert_eq!(video.height, Some(1080));
        assert_eq!(video.fps, Some(60.0));

        // 既存クライアント互換: ヒント省略でも受理
        let minimal = serde_json::json!({
            "video": {"url": "https://example.com/v.mp4", "headers": {}}
        });
        let parsed_min = parse_ipc_stream_manifest(&minimal).expect("minimal parsed");
        assert_eq!(parsed_min.video.expect("video").height, None);

        // 診断ログは署名クエリや token を伏せ字にし、終端印を同時生成する
        let diags = manifest_failure_diagnostics(
            "HTTP 403 Forbidden https://rr1---sn-test.googlevideo.com/videoplayback?expire=1&sig=SUPERSECRET&po_token=TOK123",
        );
        assert_eq!(diags.len(), 2);
        assert!(diags[0].text.starts_with("ERROR: load-manifest failed:"));
        assert!(!diags[0].text.contains("SUPERSECRET"));
        assert!(!diags[0].text.contains("TOK123"));
        assert!(diags[0].text.contains("?<redacted>"));
        assert_eq!(diags[1].text, "youtube-dl failed\n");
    }

    #[test]
    fn change_list_ytdl_raw_options_supports_append_set_and_clr() {
        let mut ytdl_options = YtdlOptions::default();
        ytdl_options
            .raw_options
            .push("extractor-args=youtube:po_token=INITIAL".to_string());
        let session = PlayerSession::new_with_ytdl(
            Arc::new(NullAudioSink::new()),
            true,
            100.0,
            1.0,
            "auto".to_string(),
            ytdl_options,
        );

        let r_set = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("change-list"),
                    Value::from("ytdl-raw-options"),
                    Value::from("set"),
                    Value::from("extractor-args=youtube:po_token=UPDATED"),
                ],
                request_id: Some(1),
            },
        );
        assert_eq!(r_set.response.error, "success");
        assert_eq!(
            session.current_ytdl_options().0.raw_options,
            vec!["extractor-args=youtube:po_token=UPDATED".to_string()]
        );

        let r_append = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("change-list"),
                    Value::from("ytdl-raw-options"),
                    Value::from("append"),
                    Value::from("cookies-from-browser=firefox"),
                ],
                request_id: Some(2),
            },
        );
        assert_eq!(r_append.response.error, "success");
        assert_eq!(session.current_ytdl_options().0.raw_options.len(), 2);

        let r_clr = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("change-list"),
                    Value::from("ytdl-raw-options"),
                    Value::from("clr"),
                    Value::from(""),
                ],
                request_id: Some(3),
            },
        );
        assert_eq!(r_clr.response.error, "success");
        assert!(session.current_ytdl_options().0.raw_options.is_empty());
    }

    #[tokio::test]
    async fn rapid_20_consecutive_switches_keep_teardown_bounded_and_clean() {
        let session = PlayerSession::new(
            Arc::new(NullAudioSink::new()),
            true,
            100.0,
            1.0,
            "auto".to_string(),
        );
        let spec = session.sink.spec();
        for i in 0..20_u64 {
            let track = AudioTrack {
                spec,
                samples: vec![0.1; 4800],
                duration: 0.05,
                title: format!("clip-{i}"),
            };
            let (_, generation) =
                session.stop_current_playback_for_load(&format!("https://example.com/v{i}.mp4"));
            session.finish_load(generation, track, 0.0);
        }
        // quit で最終停止・全スレッド回収が完了すること
        let quit = session.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("quit")],
                request_id: Some(99),
            },
        );
        assert_eq!(quit.response.error, "success");
        assert!(quit.shutdown);
        assert!(session
            .previous_teardown
            .lock()
            .expect("teardown lock")
            .is_none());
    }

    #[test]
    fn handle_load_manifest_validates_start_option_and_rejects_invalid_values() {
        let session = PlayerSession::new(
            Arc::new(NullAudioSink::new()),
            true,
            100.0,
            1.0,
            "auto".to_string(),
        );
        let bad_neg = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("load-manifest"),
                    serde_json::json!({"video":{"url":"https://example.com/a.mp4","headers":{}}}),
                    Value::from("replace"),
                    serde_json::json!({"start": "-5"}),
                ],
                request_id: Some(10),
            },
        );
        assert_eq!(bad_neg.response.error, "invalid parameter");

        let bad_mode = session.handle_command(
            1,
            CommandRequest {
                command: vec![
                    Value::from("load-manifest"),
                    serde_json::json!({"video":{"url":"https://example.com/a.mp4","headers":{}}}),
                    Value::from("append"),
                ],
                request_id: Some(11),
            },
        );
        assert_eq!(bad_mode.response.error, "invalid parameter");
    }

    #[test]
    fn load_manifest_preserves_source_url_for_mid_playback_403_retry() {
        let ytdl_options = YtdlOptions {
            enabled: true,
            ..YtdlOptions::default()
        };
        let session = PlayerSession::new_with_ytdl(
            Arc::new(NullAudioSink::new()),
            true,
            100.0,
            1.0,
            "auto".to_string(),
            ytdl_options,
        );
        let manifest_val = serde_json::json!({
            "video": {"url": "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137", "headers": {}},
            "source_url": "https://www.youtube.com/watch?v=aqz-KE-bpKQ"
        });
        let manifest = parse_ipc_stream_manifest(&manifest_val).expect("source_url accepted");
        assert_eq!(
            manifest.original_url,
            "https://www.youtube.com/watch?v=aqz-KE-bpKQ"
        );

        let (_, generation) = session.stop_current_playback_for_load("load-manifest");
        let spec = crate::model::AudioSpec::null_default();
        let buffer = Arc::new(crate::model::StreamingPcmBuffer::new(spec, 10.0));
        let track = AudioTrack {
            spec,
            samples: Vec::new(),
            duration: 10.0,
            title: "stream".to_string(),
        };
        let playback = PlaybackShared::new_streaming(
            track,
            PlaybackControl::new(false, 100.0),
            0.0,
            Arc::clone(&buffer),
        );
        {
            let mut core = session.core.lock().expect("core lock");
            assert_eq!(core.generation, generation);
            if should_resolve_with_ytdl(&manifest.original_url, session.ytdl_options.enabled) {
                core.source_url = Some(manifest.original_url.clone());
            }
            core.playback = Some(playback);
            core.duration = Some(10.0);
        }
        // 再生途中の HTTP 403 ストリームエラーを注入し、RetryFailedStream が発火することを検証する。
        buffer.set_error("HTTP error 403 Forbidden".to_string());
        let action = session
            .step_position_notifier()
            .expect("retry action expected");
        match action {
            PositionNotifierAction::RetryFailedStream { url, .. } => {
                assert_eq!(url, "https://www.youtube.com/watch?v=aqz-KE-bpKQ");
            }
            _ => panic!("expected RetryFailedStream"),
        }

        // 不正な制御文字入り source_url は拒否されること
        let bad_source = serde_json::json!({
            "video": {"url": "https://example.com/a.mp4", "headers": {}},
            "source_url": "https://www.youtube.com/watch?v=abc\r\nInjected"
        });
        assert!(parse_ipc_stream_manifest(&bad_source).is_err());
    }

    #[test]
    fn finish_media_load_without_audio_releases_idle_sink_stream() {
        struct CountingIdleSink {
            inner: NullAudioSink,
            release_calls: AtomicUsize,
        }
        impl AudioSink for CountingIdleSink {
            fn spec(&self) -> crate::model::AudioSpec {
                self.inner.spec()
            }
            fn start(
                &self,
                playback: Arc<PlaybackShared>,
                on_eof: Box<dyn Fn(u64) + Send>,
            ) -> Result<AudioSinkHandle, YtbError> {
                self.inner.start(playback, on_eof)
            }
            fn release_idle_stream(&self) {
                self.release_calls.fetch_add(1, Ordering::SeqCst);
            }
        }
        let sink = Arc::new(CountingIdleSink {
            inner: NullAudioSink::new(),
            release_calls: AtomicUsize::new(0),
        });
        let session = PlayerSession::new(sink.clone(), true, 100.0, 1.0, "auto".to_string());
        let spec = session.sink.spec();
        let (_, generation) = session.stop_current_playback_for_load("https://example.com/v1.mp4");
        let track = AudioTrack {
            spec,
            samples: vec![0.0_f32; 4800],
            duration: 0.05,
            title: "v1".to_string(),
        };
        session.finish_load(generation, track, 0.0);
        assert_eq!(sink.release_calls.load(Ordering::SeqCst), 0);

        // 次動画へ音声なしで遷移した際に release_idle_stream() が呼ばれること
        let (_, next_gen) = session.stop_current_playback_for_load("https://example.com/v2.mp4");
        session.finish_media_load(
            next_gen,
            LoadedMedia {
                audio_track: None,
                streaming_audio: None,
                video: None,
                duration: 10.0,
                title: "silent-video".to_string(),
                subtitles: Vec::new(),
            },
            0.0,
            false,
            Vec::new(),
        );
        assert_eq!(sink.release_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn p11_input_001_toggle_pause_and_ui_window_notifications_reach_observers() {
        let session = session();
        let mut rx = session.subscribe();
        for (id, prop) in [(1_u64, "pause"), (2, "ontop"), (3, "fullscreen")] {
            let outcome = session.handle_command(
                1,
                CommandRequest {
                    command: vec![
                        Value::from("observe_property"),
                        Value::from(id),
                        Value::from(prop),
                    ],
                    request_id: Some(id),
                },
            );
            assert_eq!(outcome.response.error, "success", "{prop}");
        }

        // 右クリック TogglePause 入力イベントで pause が反転し、observe_property 購読者へ通知されること
        assert_eq!(session.property_value("pause"), Some(Value::Bool(false)));
        session
            .window_link()
            .push_input_event(crate::window::WindowInputEvent::TogglePause);
        session.process_window_input_events();
        assert_eq!(session.property_value("pause"), Some(Value::Bool(true)));
        let mut received = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let SessionEvent::Targeted { value, .. } = ev {
                received.push(value);
            }
        }
        assert!(
            received.iter().any(|v| {
                v.get("name").and_then(Value::as_str) == Some("pause")
                    && v.get("data") == Some(&Value::Bool(true))
            }),
            "TogglePause で pause=true が observer へ通知されること: {received:?}"
        );

        // もう 1 回 TogglePause で false へ戻る
        session
            .window_link()
            .push_input_event(crate::window::WindowInputEvent::TogglePause);
        session.process_window_input_events();
        assert_eq!(session.property_value("pause"), Some(Value::Bool(false)));

        // 窓 UI 起点の ontop / fullscreen 切替が observer へ通知されること
        session.window_link().set_ontop_from_ui(false);
        session.window_link().set_fullscreen_from_ui(true);
        session.emit_window_notifications();
        let mut ui_events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let SessionEvent::Targeted { value, .. } = ev {
                ui_events.push(value);
            }
        }
        assert!(
            ui_events.iter().any(|v| {
                v.get("name").and_then(Value::as_str) == Some("ontop")
                    && v.get("data") == Some(&Value::Bool(false))
            }),
            "set_ontop_from_ui が observer へ通知されること: {ui_events:?}"
        );
        assert!(
            ui_events.iter().any(|v| {
                v.get("name").and_then(Value::as_str) == Some("fullscreen")
                    && v.get("data") == Some(&Value::Bool(true))
            }),
            "set_fullscreen_from_ui が observer へ通知されること: {ui_events:?}"
        );
    }
}
