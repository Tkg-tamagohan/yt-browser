use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{broadcast, watch, Notify};

use crate::audio::{AudioSink, AudioSinkHandle, PlaybackShared};
use crate::decode::StreamingAudioDecodeHandle;
use crate::error::redact_manifest_error_text;
use crate::ffmpeg::VideoPlaybackHandle;
use crate::hdr::ToneMapping;
use crate::model::{AudioTrack, HwDecodeMode, StreamErrorStage, MAX_VOLUME_PERCENT};
use crate::protocol::CommandResponse;
use crate::render::GpuYuvRenderer;
use crate::subtitle::SubtitleTrack;
use crate::window::{OverlaySubTrack, WindowPlaybackLink};
use crate::ytdl::YtdlOptions;

mod ipc_dispatch;
mod lifecycle;
mod media_load;
mod playback_loop;
mod properties;

pub use properties::ObservableProperty;

#[cfg(test)]
use crate::demux::DEFAULT_DEMUXER_MAX_BYTES;
#[cfg(test)]
use crate::model::{PlaybackControl, StreamManifest};
#[cfg(test)]
use crate::protocol::CommandRequest;
#[cfg(test)]
use crate::ytdl::{StreamResolver, YtdlDiagnostic};
#[cfg(test)]
use ipc_dispatch::{manifest_failure_diagnostics, parse_ipc_stream_manifest};
#[cfg(test)]
use media_load::{
    load_media_file_with_device, load_media_target_with_resolver_and_device_hook,
    should_resolve_with_ytdl, SharedZeroCopyDevice,
};
#[cfg(test)]
use playback_loop::{compute_frame_step_target, position_notifier_active, PositionNotifierAction};
#[cfg(test)]
use std::path::Path;

pub use crate::model::SidSelection;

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
    is_live: bool,
    live_pts_anchor: Option<Arc<crate::demux::LivePtsAnchor>>,
    demux_reconnect: Option<Arc<crate::model::DemuxReconnectSignal>>,
    title: String,
    subtitles: Vec<SubtitleTrack>,
    /// 通常 `loadfile` の `yt-dlp` 解決経由でロードされた生マニフェスト（`ManifestCache` 還流用）。
    resolved_manifest: Option<crate::model::StreamManifest>,
}

pub(super) const MAX_STREAM_RETRIES_PER_MEDIA: u32 = 3;
pub(super) const STREAM_RETRY_RECOVERY_ELAPSED: Duration = Duration::from_secs(60);
pub(super) const STREAM_RETRY_RECOVERY_ADVANCE_SECONDS: f64 = 5.0;
const STREAM_RETRY_MAX_TICK_DT: Duration = Duration::from_secs(2);

/// ストリーム再解決後の安定再生進行を、一時停止・キャッシュ待ち・シーク跨ぎを除いた
/// 正常再生 tick のみで累積するトラッカ。
#[derive(Debug, Default, Clone)]
pub(super) struct StreamRetryRecoveryProgress {
    active_elapsed: Duration,
    active_advance_seconds: f64,
    last_tick_at: Option<Instant>,
    last_position: Option<f64>,
}

impl StreamRetryRecoveryProgress {
    pub(super) fn pause_tracking(&mut self) {
        self.last_tick_at = None;
        self.last_position = None;
    }

    pub(super) fn note_active_tick(
        &mut self,
        now: Instant,
        position: f64,
        speed: f64,
        is_live: bool,
    ) -> bool {
        if let Some(prev_at) = self.last_tick_at {
            let dt = now
                .saturating_duration_since(prev_at)
                .min(STREAM_RETRY_MAX_TICK_DT);
            self.active_elapsed = self.active_elapsed.saturating_add(dt);
            if !is_live && position.is_finite() {
                if let Some(prev_pos) = self.last_position {
                    let delta = position - prev_pos;
                    let max_continuous = dt.as_secs_f64() * speed.clamp(0.25, 16.0) * 2.0 + 0.5;
                    if delta > 0.0 && delta <= max_continuous {
                        self.active_advance_seconds += delta;
                    }
                }
            }
        }
        self.last_tick_at = Some(now);
        self.last_position = position.is_finite().then_some(position);
        self.active_elapsed >= STREAM_RETRY_RECOVERY_ELAPSED
            && (is_live || self.active_advance_seconds >= STREAM_RETRY_RECOVERY_ADVANCE_SECONDS)
    }
}

struct SessionCore {
    observers: HashMap<u64, Vec<(u64, ObservableProperty)>>,
    log_levels: HashMap<u64, String>,
    playback: Option<Arc<PlaybackShared>>,
    sink_handle: Option<AudioSinkHandle>,
    streaming_audio: Option<Arc<StreamingAudioDecodeHandle>>,
    video: Option<Arc<VideoPlaybackHandle>>,
    duration: Option<f64>,
    is_live: bool,
    live_pts_anchor: Option<Arc<crate::demux::LivePtsAnchor>>,
    title: Option<String>,
    pause: bool,
    volume: f64,
    mute: bool,
    speed: f64,
    audio_device: String,
    eof_reached: bool,
    paused_for_cache: bool,
    generation: u64,
    last_time_pos: Option<f64>,
    last_time_pos_emitted_at: Option<Instant>,
    last_frame_drop_count: Option<u64>,
    last_pixel_format: Option<&'static str>,
    last_audio_clock_offset_ns: Option<i64>,
    fallback_base: f64,
    fallback_started: Instant,
    seek_seq: u64,
    live_jump_seq: u64,
    seek_in_progress: bool,
    ytdl_format: String,
    ytdl_raw_options: Vec<String>,
    source_url: Option<String>,
    stream_retry_used: bool,
    stream_retry_count: u32,
    stream_retry_recovery: Option<StreamRetryRecoveryProgress>,
    retry_origin_failure: Option<ActiveStreamFailure>,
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
    frame_step_wheel_accum: f64,
    frame_step_wheel_generation: u64,
}

/// 再生中ストリームから検出したエラーの集約情報。
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ActiveStreamFailure {
    pub(super) source: &'static str,
    pub(super) stage: StreamErrorStage,
    pub(super) position: f64,
    pub(super) message: String,
}

impl ActiveStreamFailure {
    /// `ytb-core` の `sanitize_line` が `=` 以降を `=***` へ置換するため、
    /// メタデータは `=` を使わないコロン表記へ統一する。
    pub(super) fn format_log_line(&self) -> String {
        let sanitized = redact_manifest_error_text(&self.message);
        format!(
            "ERROR: playback failed (source: {}, stage: {}, pos: {:.1}s): {sanitized}",
            self.source,
            self.stage.as_str(),
            self.position.max(0.0)
        )
    }
}

/// `ytb-player` 向けの音声出力デバイス列挙を 1 本に制限し、パニック・起動失敗・終了時も
/// `audio_enum_in_flight` と `audio_devices_loading` を確実に解除する RAII ガード。
struct AudioEnumGuard {
    in_flight: Arc<AtomicBool>,
    window_link: Arc<WindowPlaybackLink>,
    completed: bool,
}

impl AudioEnumGuard {
    fn finish_with(&mut self, devices: Vec<crate::model::OverlayAudioDevice>) {
        if !self.window_link.is_shutdown() {
            let in_flight = &self.in_flight;
            let completed = &mut self.completed;
            self.window_link
                .update_overlay_snapshot_state_changed(|snap| {
                    snap.audio_devices = devices;
                    snap.audio_devices_rev = snap.audio_devices_rev.wrapping_add(1);
                    snap.audio_devices_loaded = true;
                    snap.audio_devices_loading = false;
                    // 後続の別スレッドが `in_flight` を再取得した後に `Drop` が
                    // そのフラグや `audio_devices_loading` を上書きしないよう、
                    // `in_flight` 解放と同一ロック内で完了済みを記録する。
                    *completed = true;
                    in_flight.store(false, Ordering::Release);
                });
        } else {
            self.completed = true;
            self.in_flight.store(false, Ordering::Release);
        }
    }
}

impl Drop for AudioEnumGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if !self.window_link.is_shutdown() {
            let in_flight = &self.in_flight;
            let completed = &mut self.completed;
            self.window_link
                .update_overlay_snapshot_state_changed(|snap| {
                    snap.audio_devices_loading = false;
                    // finish_with と同様、後続スレッドが in_flight を再取得して
                    // audio_devices_loading=true を設定した後に false で上書きしないよう、
                    // 同一スナップショットロック内で in_flight を解放する。
                    *completed = true;
                    in_flight.store(false, Ordering::Release);
                });
        } else {
            self.completed = true;
            self.in_flight.store(false, Ordering::Release);
        }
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
    audio_enum_in_flight: Arc<AtomicBool>,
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
        let volume = if volume.is_finite() {
            volume.clamp(0.0, MAX_VOLUME_PERCENT)
        } else {
            100.0
        };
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
        let session = Arc::new(Self {
            core: Mutex::new(SessionCore {
                observers: HashMap::new(),
                log_levels: HashMap::new(),
                playback: None,
                sink_handle: None,
                streaming_audio: None,
                video: None,
                duration: None,
                is_live: false,
                live_pts_anchor: None,
                title: None,
                pause: false,
                volume,
                mute: false,
                speed,
                audio_device,
                eof_reached: false,
                paused_for_cache: false,
                generation: 0,
                last_time_pos: None,
                last_time_pos_emitted_at: None,
                last_frame_drop_count: None,
                last_pixel_format: None,
                last_audio_clock_offset_ns: None,
                fallback_base: 0.0,
                fallback_started: Instant::now(),
                seek_seq: 0,
                live_jump_seq: 0,
                seek_in_progress: false,
                ytdl_format: ytdl_options.format_expression.clone(),
                ytdl_raw_options: ytdl_options.raw_options.clone(),
                source_url: None,
                stream_retry_used: false,
                stream_retry_count: 0,
                stream_retry_recovery: None,
                retry_origin_failure: None,
                active_load_cancel: None,
                ab_loop_a: None,
                ab_loop_b: None,
                subtitles: Vec::new(),
                sid: SidSelection::No,
                tone_mapping: ToneMapping::Clip,
                hdr_compute_peak: false,
                hwdec: HwDecodeMode::No,
                demuxer_max_bytes: None,
                demuxer_max_back_bytes: None,
                wheel_volume_delta: 5.0,
                frame_step_wheel_accum: 0.0,
                frame_step_wheel_generation: 0,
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
            audio_enum_in_flight: Arc::new(AtomicBool::new(false)),
            state_notify,
            next_client_id: AtomicU64::new(1),
            ytdl_options,
        });
        session.sync_window_overlay_snapshot();
        session
    }

    /// 窓スレッド用の軽量オーバーレイスナップショットを現行 `SessionCore` から同期する。
    pub(super) fn sync_window_overlay_snapshot(&self) {
        let core = crate::sync::lock_or_recover(&self.core);
        self.sync_window_overlay_snapshot_locked(&core);
    }

    /// 呼び出し元が保持中の `SessionCore` ロック配下から窓スナップショットを原子的に同期する。
    fn sync_window_overlay_snapshot_locked(&self, core: &SessionCore) {
        let tracks = core
            .subtitles
            .iter()
            .map(|track| OverlaySubTrack {
                id: track.id,
                language: track.language.clone(),
                automatic: track.automatic,
            })
            .collect();
        let pause = core.pause;
        let duration = core.duration;
        let volume = core.volume;
        let mute = core.mute;
        let speed = core.speed;
        let is_live = core.is_live;
        let sid = core.sid;
        let audio_device = core.audio_device.clone();
        let ab_loop_a = core.ab_loop_a;
        let ab_loop_b = core.ab_loop_b;
        self.window_link.update_overlay_snapshot(|snap| {
            snap.pause = pause;
            snap.duration = duration;
            snap.volume = volume;
            snap.mute = mute;
            snap.speed = speed;
            snap.is_live = is_live;
            snap.sid = sid;
            snap.sub_tracks = tracks;
            snap.audio_device = audio_device;
            snap.ab_loop_a = ab_loop_a;
            snap.ab_loop_b = ab_loop_b;
        });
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
            let mut core = crate::sync::lock_or_recover(&self.core);
            core.tone_mapping = tone_mapping;
            core.hdr_compute_peak = hdr_compute_peak;
            self.window_link
                .set_hdr_options_no_wake(tone_mapping, hdr_compute_peak);
            if let Some(video) = core.video.as_ref() {
                video.shared().set_hdr_compute_peak(hdr_compute_peak);
            }
        }
        self.window_link.wake();
        self.notify_state_change();
    }

    /// 起動引数で与えられた hwdec 方針を保持する。
    pub fn configure_hwdec(&self, hwdec: HwDecodeMode) {
        crate::sync::lock_or_recover(&self.core).hwdec = hwdec;
    }

    /// 起動引数で与えられた初期字幕選択を保持する。
    pub fn configure_sid(&self, sid: SidSelection) {
        crate::sync::lock_or_recover(&self.core).sid = sid;
    }

    /// mpv 互換の demuxer/cache 上限とホイール音量刻みを保持する。
    /// demuxer-max-back-bytes は逆コマ送りフレームキャッシュの保持上限へ使う。
    pub fn configure_cache_options(
        &self,
        demuxer_max_bytes: Option<u64>,
        demuxer_max_back_bytes: Option<u64>,
        wheel_volume_delta: f64,
    ) {
        let mut core = crate::sync::lock_or_recover(&self.core);
        core.demuxer_max_bytes = demuxer_max_bytes;
        core.demuxer_max_back_bytes = demuxer_max_back_bytes;
        core.wheel_volume_delta = if wheel_volume_delta.is_finite() {
            wheel_volume_delta.clamp(1.0, 20.0)
        } else {
            5.0
        };
        drop(core);
        self.notify_state_change();
    }

    pub fn cache_options(&self) -> (Option<u64>, Option<u64>, f64) {
        let core = crate::sync::lock_or_recover(&self.core);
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
        let mut core = crate::sync::lock_or_recover(&self.core);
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
        let runtime = tokio::runtime::Handle::try_current().ok();
        std::thread::spawn(move || {
            let _runtime_guard = runtime.as_ref().map(tokio::runtime::Handle::enter);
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
        let volume = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            // 既存契約（p9c_input_001）により通常時の上限は 100.0 とする。
            // スライダーや IPC で既に 100.0 超へ設定されている場合は上限を現在値まで広げ、
            // 上げ操作での急減（単調性逆転）および下げ操作での 100.0 への一括落下を防ぐ。
            let upper = 100.0_f64.max(core.volume);
            let volume = (core.volume + core.wheel_volume_delta * ticks).clamp(0.0, upper);
            core.volume = volume;
            if let Some(playback) = &core.playback {
                playback.set_volume(volume);
            }
            self.sync_window_overlay_snapshot_locked(&core);
            volume
        };
        self.emit_events(
            self.observer_events(ObservableProperty::Volume, serde_json::json!(volume)),
        );
    }

    fn set_volume_from_window_input(&self, raw_volume: f64) {
        if !raw_volume.is_finite() {
            return;
        }
        let volume = raw_volume.clamp(0.0, MAX_VOLUME_PERCENT);
        let unmuted = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            core.volume = volume;
            let unmuted = if volume > 0.0 && core.mute {
                core.mute = false;
                true
            } else {
                false
            };
            if let Some(playback) = &core.playback {
                playback.set_volume(volume);
                if unmuted {
                    playback.set_muted(false);
                }
            }
            self.sync_window_overlay_snapshot_locked(&core);
            unmuted
        };
        let mut events =
            self.observer_events(ObservableProperty::Volume, serde_json::json!(volume));
        if unmuted {
            events.extend(self.observer_events(ObservableProperty::Mute, Value::Bool(false)));
        }
        self.emit_events(events);
    }

    fn toggle_mute_from_window_input(&self) {
        let mute = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            core.mute = !core.mute;
            if let Some(playback) = &core.playback {
                playback.set_muted(core.mute);
            }
            self.sync_window_overlay_snapshot_locked(&core);
            core.mute
        };
        self.emit_events(self.observer_events(ObservableProperty::Mute, Value::Bool(mute)));
    }

    fn seek_relative_from_window_input(&self, delta: f64) {
        if !delta.is_finite() {
            return;
        }
        let target = {
            let core = crate::sync::lock_or_recover(&self.core);
            if core.is_live {
                return;
            }
            let current = core
                .playback
                .as_ref()
                .map(|playback| playback.position_seconds())
                .unwrap_or_else(|| fallback_position(&core));
            let max_sec = core
                .duration
                .filter(|d| d.is_finite() && *d >= 0.0)
                .unwrap_or(f64::MAX);
            (current + delta).clamp(0.0, max_sec)
        };
        let outcome = self.seek_to(target, None);
        self.emit_events(outcome.events);
    }

    fn toggle_pause_from_window_input(&self) {
        self.apply_pause_from_window_input(None);
    }

    fn apply_pause_from_window_input(&self, target_pause: Option<bool>) {
        let Some((pause, time_pos_update, cache_update, cache_edge_changed, window_paused_changed)) =
            ({
                let mut core = crate::sync::lock_or_recover(&self.core);
                let pause = target_pause.unwrap_or(!core.pause);
                // keep-open=yes 契約では EOF 待機中にシークなしで再生状態へ戻さない。
                if (target_pause.is_some() && pause == core.pause) || (!pause && core.eof_reached) {
                    None
                } else {
                    if pause {
                        core.fallback_base = fallback_position(&core);
                    } else {
                        core.fallback_started = Instant::now();
                    }
                    core.pause = pause;
                    core.last_time_pos_emitted_at = None;
                    if let Some(progress) = core.stream_retry_recovery.as_mut() {
                        progress.pause_tracking();
                    }
                    let cache_paused = paused_for_cache(&core);
                    let cache_update = if cache_paused != core.paused_for_cache {
                        core.paused_for_cache = cache_paused;
                        Some(Value::Bool(cache_paused))
                    } else {
                        None
                    };
                    let cache_edge_changed = self
                        .window_link
                        .set_session_paused_for_cache_no_wake(cache_paused);
                    if !pause {
                        core.frame_step_wheel_accum = 0.0;
                        if let Some(video) = core.video.as_ref() {
                            let video_shared = video.shared();
                            video_shared.set_frame_cache_enabled(false);
                            video_shared.clear_frame_cache();
                        }
                    }
                    if let Some(playback) = &core.playback {
                        playback.set_paused(pause);
                    }
                    let window_paused_changed = self.window_link.set_paused_no_wake(pause);
                    let time_pos_update = if pause {
                        take_changed_time_pos_locked(&mut core)
                    } else {
                        None
                    };
                    self.sync_window_overlay_snapshot_locked(&core);
                    Some((
                        pause,
                        time_pos_update,
                        cache_update,
                        cache_edge_changed,
                        window_paused_changed,
                    ))
                }
            })
        else {
            return;
        };
        if cache_edge_changed {
            self.window_link.notify_window_state_change();
        }
        self.notify_state_change();
        if window_paused_changed {
            self.window_link.wake();
        }
        let mut events = self.observer_events(ObservableProperty::Pause, Value::Bool(pause));
        if let Some(position) = time_pos_update {
            events.extend(
                self.observer_events(ObservableProperty::TimePos, serde_json::json!(position)),
            );
        }
        if let Some(value) = cache_update {
            events.extend(self.observer_events(ObservableProperty::PausedForCache, value));
        }
        self.emit_events(events);
    }

    fn reset_frame_step_wheel_accum(&self) {
        let mut core = crate::sync::lock_or_recover(&self.core);
        core.frame_step_wheel_accum = 0.0;
    }

    fn handle_mouse_wheel_ticks(&self, ticks: f64) {
        if !ticks.is_finite() || ticks == 0.0 {
            return;
        }
        let step_plan = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            if !(core.pause && core.video.is_some()) {
                if core.frame_step_wheel_accum != 0.0 {
                    core.frame_step_wheel_accum = 0.0;
                }
                None
            } else {
                if core.frame_step_wheel_generation != core.generation {
                    core.frame_step_wheel_generation = core.generation;
                    core.frame_step_wheel_accum = 0.0;
                }
                let (direction, steps) =
                    accumulate_wheel_frame_steps(&mut core.frame_step_wheel_accum, ticks);
                if steps == 0 {
                    return;
                }
                // EOF 到達済みかつキューが空のときは前進コマ送りのみスキップし、後退は許可する。
                let skip_forward_eof = direction > 0
                    && core.eof_reached
                    && core
                        .video
                        .as_ref()
                        .is_some_and(|video| video.shared().queue_len() == 0);
                if skip_forward_eof {
                    core.frame_step_wheel_accum = 0.0;
                    return;
                }
                Some((core.generation, direction, steps))
            }
        };
        let Some((start_generation, direction, steps)) = step_plan else {
            self.adjust_volume_ticks(ticks);
            return;
        };
        for _ in 0..steps {
            let Some(outcome) = self.frame_step_if_paused(direction, start_generation) else {
                break;
            };
            self.emit_events(outcome.events);
        }
    }

    fn process_window_input_events(self: &Arc<Self>) {
        for event in self.window_link.drain_input_events() {
            match event {
                crate::window::WindowInputEvent::AdjustVolumeTicks(ticks) => {
                    self.adjust_volume_ticks(ticks);
                }
                crate::window::WindowInputEvent::MouseWheelTicks(ticks) => {
                    self.handle_mouse_wheel_ticks(ticks);
                }
                crate::window::WindowInputEvent::SilentFrameStep => {
                    self.reset_frame_step_wheel_accum();
                    let outcome = self.frame_step(1, None);
                    self.emit_events(outcome.events);
                }
                crate::window::WindowInputEvent::SilentFrameBackStep => {
                    self.reset_frame_step_wheel_accum();
                    let outcome = self.frame_step(-1, None);
                    self.emit_events(outcome.events);
                }
                crate::window::WindowInputEvent::TogglePause => {
                    self.toggle_pause_from_window_input();
                }
                crate::window::WindowInputEvent::MediaPlay => {
                    self.apply_pause_from_window_input(Some(false));
                }
                crate::window::WindowInputEvent::MediaPause
                | crate::window::WindowInputEvent::MediaStop => {
                    self.apply_pause_from_window_input(Some(true));
                }
                crate::window::WindowInputEvent::MediaNext => {
                    self.emit_events(vec![SessionEvent::Broadcast(
                        crate::protocol::smtc_action_event("next"),
                    )]);
                }
                crate::window::WindowInputEvent::MediaPrevious => {
                    self.emit_events(vec![SessionEvent::Broadcast(
                        crate::protocol::smtc_action_event("previous"),
                    )]);
                }
                crate::window::WindowInputEvent::RequestScreenshot => {
                    self.emit_events(vec![SessionEvent::Broadcast(
                        crate::protocol::player_action_event("screenshot"),
                    )]);
                }
                crate::window::WindowInputEvent::JumpToLive => {
                    self.reset_frame_step_wheel_accum();
                    let outcome = self.jump_to_live(None);
                    self.emit_events(outcome.events);
                }
                crate::window::WindowInputEvent::SeekAbsolute(seconds) => {
                    self.reset_frame_step_wheel_accum();
                    let outcome = self.seek_to(seconds, None);
                    self.emit_events(outcome.events);
                }
                crate::window::WindowInputEvent::SeekRelative(delta) => {
                    self.reset_frame_step_wheel_accum();
                    self.seek_relative_from_window_input(delta);
                }
                crate::window::WindowInputEvent::SetVolume(volume) => {
                    self.set_volume_from_window_input(volume);
                }
                crate::window::WindowInputEvent::ToggleMute => {
                    self.toggle_mute_from_window_input();
                }
                crate::window::WindowInputEvent::SetSpeed(speed) => {
                    let outcome = self.set_property("speed", serde_json::json!(speed), None);
                    self.emit_events(outcome.events);
                }
                crate::window::WindowInputEvent::SetSid(sid) => {
                    let outcome = self.set_property("sid", properties::sid_json(sid), None);
                    self.emit_events(outcome.events);
                }
                crate::window::WindowInputEvent::RefreshAudioDevices => {
                    self.spawn_audio_device_enumeration();
                }
                crate::window::WindowInputEvent::SelectAudioDeviceAuto => {
                    let outcome =
                        self.set_property("audio-device", serde_json::json!("auto"), None);
                    self.emit_events(outcome.events);
                }
                crate::window::WindowInputEvent::SelectAudioDevice { rev, index } => {
                    let target_name = {
                        let snap = self.window_link.overlay_snapshot();
                        if snap.audio_devices_rev != rev {
                            None
                        } else {
                            snap.audio_devices
                                .get(index as usize)
                                .map(|dev| dev.name.clone())
                        }
                    };
                    if let Some(name) = target_name {
                        let outcome =
                            self.set_property("audio-device", serde_json::json!(name), None);
                        self.emit_events(outcome.events);
                    }
                }
                crate::window::WindowInputEvent::SelectQuality { rev, index } => {
                    let target_format = {
                        let snap = self.window_link.overlay_snapshot();
                        if snap.quality_options_rev != rev {
                            None
                        } else {
                            snap.quality_options
                                .get(index as usize)
                                .map(|opt| opt.format.clone())
                        }
                    };
                    if let Some(format) = target_format {
                        self.emit_events(vec![SessionEvent::Broadcast(
                            crate::protocol::player_action_set_quality_event(&format),
                        )]);
                    }
                }
                crate::window::WindowInputEvent::RequestCycleLoop => {
                    self.emit_events(vec![SessionEvent::Broadcast(
                        crate::protocol::player_action_event("cycle-loop"),
                    )]);
                }
                crate::window::WindowInputEvent::RequestCopyLink => {
                    self.emit_events(vec![SessionEvent::Broadcast(
                        crate::protocol::player_action_event("copy-link"),
                    )]);
                }
                crate::window::WindowInputEvent::RequestAddBookmark => {
                    if self.window_link.overlay_snapshot().can_bookmark {
                        self.emit_events(vec![SessionEvent::Broadcast(
                            crate::protocol::player_action_event("add-bookmark"),
                        )]);
                    }
                }
                crate::window::WindowInputEvent::RequestChatPopout => {
                    if self.window_link.overlay_snapshot().can_chat_popout {
                        #[cfg(all(windows, not(test)))]
                        // SAFETY: Win32 AllowSetForegroundWindow は現在プロセスから別プロセスへの
                        // フォアグラウンド移行を許可するだけでポインタ参照やメモリ所有権を伴わない。
                        unsafe {
                            let _ =
                                windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                                    windows_sys::Win32::UI::WindowsAndMessaging::ASFW_ANY,
                                );
                        }
                        self.emit_events(vec![SessionEvent::Broadcast(
                            crate::protocol::player_action_event("chat-popout"),
                        )]);
                    }
                }
                crate::window::WindowInputEvent::CycleAbLoop => {
                    self.cycle_ab_loop_from_window_input();
                }
            }
        }
    }

    fn spawn_audio_device_enumeration(&self) {
        if self.window_link.is_shutdown() {
            return;
        }
        if self
            .audio_enum_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let guard = AudioEnumGuard {
            in_flight: Arc::clone(&self.audio_enum_in_flight),
            window_link: Arc::clone(&self.window_link),
            completed: false,
        };
        // CAS 成功直後に停止フラグを再確認し、停止競合時の loading 更新と後発スレッド起動を防ぐ。
        // 早期 return 時は guard の Drop が in_flight のみを解除する。
        if self.window_link.is_shutdown() {
            return;
        }
        self.window_link
            .update_overlay_snapshot_state_changed(|snap| {
                snap.audio_devices_loading = true;
            });
        let sink = Arc::clone(&self.sink);
        if let Err(error) = std::thread::Builder::new()
            .name("ytb-audio-enum".to_string())
            .spawn(move || {
                // 正常完了・パニック巻き戻しのいずれでも所有資源（sink）が
                // 通知ガード（guard）より先に解放される順序を保証する。
                let mut guard = guard;
                let sink = sink;
                let devices = sink
                    .list_output_devices()
                    .into_iter()
                    .map(|(name, description)| crate::model::OverlayAudioDevice {
                        name,
                        description,
                    })
                    .collect();
                drop(sink);
                guard.finish_with(devices);
            })
        {
            tracing::warn!(%error, "音声出力デバイス列挙スレッド起動に失敗");
        }
    }

    fn cycle_ab_loop_from_window_input(&self) {
        let mut core = crate::sync::lock_or_recover(&self.core);
        if core.is_live || (core.playback.is_none() && core.video.is_none()) {
            return;
        }
        let raw_pos = core
            .playback
            .as_ref()
            .map(|playback| playback.position_seconds())
            .unwrap_or_else(|| fallback_position(&core));
        if !raw_pos.is_finite() {
            return;
        }
        let pos = clamp_media_position(raw_pos.max(0.0), core.duration);
        let updated = match (core.ab_loop_a, core.ab_loop_b) {
            (None, _) => {
                core.ab_loop_a = Some(pos);
                core.ab_loop_b = None;
                true
            }
            (Some(a), None) => {
                if (pos - a).abs() < 1e-3 {
                    false
                } else if pos > a {
                    core.ab_loop_b = Some(pos);
                    true
                } else {
                    core.ab_loop_a = Some(pos);
                    core.ab_loop_b = Some(a);
                    true
                }
            }
            (Some(_), Some(_)) => {
                core.ab_loop_a = None;
                core.ab_loop_b = None;
                true
            }
        };
        if !updated {
            return;
        }
        self.sync_window_overlay_snapshot_locked(&core);
        let next_a = core.ab_loop_a;
        let next_b = core.ab_loop_b;
        drop(core);
        self.notify_state_change();
        let ab_json = |v: Option<f64>| match v {
            Some(sec) => serde_json::json!(sec),
            None => serde_json::Value::String("no".to_string()),
        };
        let mut events = self.observer_events(ObservableProperty::AbLoopA, ab_json(next_a));
        events.extend(self.observer_events(ObservableProperty::AbLoopB, ab_json(next_b)));
        self.emit_events(events);
    }

    pub(crate) fn notify_state_change(&self) {
        self.state_notify.notify_one();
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
}

impl Drop for PlayerSession {
    fn drop(&mut self) {
        self.join_previous_teardown();
        self.sink.release_idle_stream();
    }
}

const MAX_WHEEL_FRAME_STEPS_PER_TICK: usize = 4;

/// 一時停止中マウスホイールの端数ティックを蓄積し、`(direction, steps)` を返す。
/// 方向反転時は旧端数を破棄し、1 回のドレイン上限は `MAX_WHEEL_FRAME_STEPS_PER_TICK` に制限する。
pub(super) fn accumulate_wheel_frame_steps(accum: &mut f64, ticks: f64) -> (i32, usize) {
    if !ticks.is_finite() || ticks == 0.0 {
        return (0, 0);
    }
    if *accum != 0.0 && accum.signum() != ticks.signum() {
        *accum = 0.0;
    }
    *accum += ticks;
    let whole = accum.trunc();
    if whole == 0.0 {
        return (0, 0);
    }
    *accum -= whole;
    let direction = if whole > 0.0 { 1 } else { -1 };
    let steps = (whole.abs() as usize).min(MAX_WHEEL_FRAME_STEPS_PER_TICK);
    (direction, steps)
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

/// 映像キュー枯渇（`video_starved`）を判定する純粋関数。
/// EOF またはキューにフレームがあれば枯渇ではなく、提示済み PTS がある場合は
/// 次フレーム期限余裕幅（`max(2 * frame_interval, 0.15s)`）を超え、かつ直近提示の壁時計経過が
/// `max(2 * frame_interval / speed, 0.15s)` を超えた（または提示時刻不明）ときのみ枯渇とみなす。
fn is_video_starved(
    is_eof: bool,
    queue_len: usize,
    presented_pts: Option<f64>,
    last_presented_age: Option<std::time::Duration>,
    master_seconds: f64,
    frame_interval: f64,
    speed: f64,
) -> bool {
    if is_eof || queue_len > 0 {
        return false;
    }
    let Some(pts) = presented_pts else {
        return true;
    };
    let safe_interval = if frame_interval.is_finite() && frame_interval > 0.0 {
        frame_interval
    } else {
        0.0
    };
    let stall_margin = (safe_interval * 2.0).max(0.15);
    if master_seconds <= pts + stall_margin {
        return false;
    }
    // 映像遅延状態（#664）でも壁時計上でフレーム提示が継続していれば枯渇扱いにしない。
    let safe_speed = if speed.is_finite() && speed > 0.0 {
        speed
    } else {
        1.0
    };
    let wall_stall_limit = (safe_interval / safe_speed * 2.0).max(0.15);
    match last_presented_age {
        None => true,
        Some(age) => age.as_secs_f64() > wall_stall_limit,
    }
}

fn audio_starved(core: &SessionCore) -> bool {
    core.playback
        .as_ref()
        .and_then(|playback| playback.streaming_buffer())
        .is_some_and(|stream| stream.is_starved())
}

fn paused_for_cache(core: &SessionCore) -> bool {
    if core.pause || core.eof_reached || core.seek_in_progress {
        return false;
    }
    let audio_starved = audio_starved(core);
    let video_starved = core.video.as_ref().is_some_and(|video| {
        let shared = video.shared();
        let is_eof = shared.is_eof();
        let queue_len = shared.queue_len();
        if is_eof || queue_len > 0 {
            return false;
        }
        let (presented_pts, last_presented_age) = match shared.presented_pts_and_time() {
            Some((pts, presented_at)) => {
                let age = presented_at.map(|at| Instant::now().saturating_duration_since(at));
                (Some(pts), age)
            }
            None => (None, None),
        };
        let frame_interval = shared.params().frame_interval();
        let (master_seconds, speed) = core
            .playback
            .as_ref()
            .map(|playback| (playback.pacing_position_seconds(), playback.control().speed))
            .unwrap_or_else(|| (fallback_position_unclamped(core), core.speed));
        is_video_starved(
            is_eof,
            queue_len,
            presented_pts,
            last_presented_age,
            master_seconds,
            frame_interval,
            speed,
        )
    });
    audio_starved || video_starved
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

fn fallback_position(core: &SessionCore) -> f64 {
    clamp_media_position(fallback_position_unclamped(core), core.duration)
}

/// ロード済みメディアの現在位置が前回通知から 0.01 秒以上進んでいれば更新値を返す。
fn take_changed_time_pos_locked(core: &mut SessionCore) -> Option<f64> {
    let position = core
        .playback
        .as_ref()
        .map(|playback| playback.position_seconds())
        .or_else(|| core.video.as_ref().map(|_| fallback_position(core)))?;
    if core
        .last_time_pos
        .is_some_and(|last| (last - position).abs() < 0.01)
    {
        return None;
    }
    core.last_time_pos = Some(position);
    Some(position)
}

fn outcome(response: CommandResponse) -> CommandOutcome {
    CommandOutcome {
        response,
        events: Vec::new(),
        shutdown: false,
    }
}

#[cfg(test)]
mod tests;
