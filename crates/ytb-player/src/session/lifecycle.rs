use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Instant;

use serde_json::Value;

use crate::audio::{AudioSinkHandle, PlaybackShared};
use crate::decode::StreamingAudioDecodeHandle;
use crate::demux::DEFAULT_DEMUXER_MAX_BYTES;
use crate::error::redact_manifest_error_text;
use crate::ffmpeg::VideoPlaybackHandle;
#[cfg(test)]
use crate::model::AudioTrack;
use crate::model::{DemuxReconnectSignal, PlaybackControl, StreamManifest};
use crate::protocol::{end_file_event, simple_event};
use crate::subtitle::SubtitleTrack;
use crate::ytdl::{YtdlDiagnostic, YtdlOptions};

use super::ipc_dispatch::manifest_failure_diagnostics;
use super::media_load::{
    build_manifest_resolved_event, load_media_target_with_diagnostics,
    load_stream_manifest_with_options, should_resolve_with_ytdl, wait_shared_zero_copy_device,
    SharedZeroCopyDevice,
};
use super::{
    fallback_position, paused_for_cache, video_eof_reached, ActiveStreamFailure, LoadedMedia,
    ObservableProperty, PlayerSession, SessionEvent, SidSelection, StreamRetryRecoveryProgress,
    MAX_STREAM_RETRIES_PER_MEDIA,
};

impl PlayerSession {
    pub(super) fn current_ytdl_options(&self) -> (YtdlOptions, String) {
        let core = crate::sync::lock_or_recover(&self.core);
        let mut options = self.ytdl_options.clone();
        options.raw_options = core.ytdl_raw_options.clone();
        (options, core.ytdl_format.clone())
    }

    pub(super) fn make_demux_reconnect_signal(&self, generation: u64) -> Arc<DemuxReconnectSignal> {
        let weak_link = Arc::downgrade(&self.window_link);
        Arc::new(DemuxReconnectSignal::new(Some(Arc::new(move |_| {
            if let Some(link) = weak_link.upgrade() {
                link.sync_demux_reconnecting(generation);
            }
        }))))
    }

    pub(super) fn spawn_load(
        self: &Arc<Self>,
        generation: u64,
        url: String,
        start: f64,
        resume_paused: bool,
    ) {
        let operation = crate::sync::lock_or_recover(&self.playback_operation);
        let session = Arc::clone(self);
        let (ytdl_options, format_expression) = self.current_ytdl_options();
        let (hwdec, cache_capacity_bytes, forward_capacity_bytes) = {
            let core = crate::sync::lock_or_recover(&self.core);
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
            let mut core = crate::sync::lock_or_recover(&self.core);
            if core.generation != generation || *self.shutdown_tx.borrow() {
                return;
            }
            core.active_load_cancel = Some(Arc::clone(&cancel));
        }
        let reconnect_signal = self.make_demux_reconnect_signal(generation);
        let load_task = move || {
            let cached_device: OnceLock<SharedZeroCopyDevice> = OnceLock::new();
            let acquire_shared_device = || {
                cached_device
                    .get_or_init(|| wait_shared_zero_copy_device(&session.window_link, &cancel))
                    .clone()
            };
            let acquire_output_spec = || session.sink.spec();
            let before_decoder = || session.join_previous_teardown();
            let (result, diagnostics) = load_media_target_with_diagnostics(
                &url,
                &acquire_output_spec,
                start,
                &ytdl_options,
                &format_expression,
                Some(Arc::clone(&cancel)),
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                &acquire_shared_device,
                &before_decoder,
                Some(reconnect_signal),
            );
            match result {
                Ok(media) => {
                    session.finish_media_load(generation, media, start, resume_paused, diagnostics)
                }
                Err(error) => session.fail_load(generation, error.to_string(), diagnostics),
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(load_task);
        } else {
            // `spawn_load_thread_with` 失敗時に `fail_load` が `playback_operation` を取得するため先に解放する。
            drop(operation);
            self.spawn_load_thread_with(generation, load_task, |task| {
                std::thread::Builder::new()
                    .name("ytb-media-load".to_string())
                    .spawn(task)
                    .map(|_| ())
            });
        }
    }

    pub(super) fn spawn_load_thread_with(
        &self,
        generation: u64,
        load_task: impl FnOnce() + Send + 'static,
        spawner: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    ) {
        if let Err(error) = spawner(Box::new(load_task)) {
            tracing::warn!(%error, "メディア読み込みスレッドの起動に失敗");
            self.fail_load(
                generation,
                format!("メディア読み込みスレッドの起動に失敗しました: {error}"),
                Vec::new(),
            );
        }
    }

    pub(super) fn spawn_manifest_load(
        self: &Arc<Self>,
        generation: u64,
        manifest: StreamManifest,
        start: f64,
        resume_paused: bool,
    ) {
        let operation = crate::sync::lock_or_recover(&self.playback_operation);
        let session = Arc::clone(self);
        let ytdl_options = self.ytdl_options.clone();
        let (hwdec, cache_capacity_bytes, forward_capacity_bytes) = {
            let core = crate::sync::lock_or_recover(&self.core);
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
            let mut core = crate::sync::lock_or_recover(&self.core);
            if core.generation != generation || *self.shutdown_tx.borrow() {
                return;
            }
            core.active_load_cancel = Some(Arc::clone(&cancel));
        }
        let reconnect_signal = self.make_demux_reconnect_signal(generation);
        let load_task = move || {
            let cached_device: OnceLock<SharedZeroCopyDevice> = OnceLock::new();
            let acquire_shared_device = || {
                cached_device
                    .get_or_init(|| wait_shared_zero_copy_device(&session.window_link, &cancel))
                    .clone()
            };
            let acquire_output_spec = || session.sink.spec();
            let result = load_stream_manifest_with_options(
                &manifest,
                &acquire_output_spec,
                start,
                &ytdl_options,
                Some(&cancel),
                hwdec,
                cache_capacity_bytes,
                forward_capacity_bytes,
                &acquire_shared_device,
                true,
                || session.join_previous_teardown(),
                Some(reconnect_signal),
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
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(load_task);
        } else {
            drop(operation);
            if let Err(error) = std::thread::Builder::new()
                .name("ytb-manifest-load".to_string())
                .spawn(load_task)
            {
                tracing::warn!(%error, "マニフェスト読み込みスレッドの起動に失敗");
                self.fail_load(
                    generation,
                    format!("マニフェスト読み込みスレッドの起動に失敗しました: {error}"),
                    Vec::new(),
                );
            }
        }
    }

    #[cfg(test)]
    pub(super) fn finish_load(self: &Arc<Self>, generation: u64, track: AudioTrack, start: f64) {
        let media = LoadedMedia {
            duration: track.duration,
            is_live: false,
            live_pts_anchor: None,
            demux_reconnect: None,
            title: track.title.clone(),
            audio_track: Some(track),
            streaming_audio: None,
            video: None,
            subtitles: Vec::new(),
            resolved_manifest: None,
        };
        self.finish_media_load(generation, media, start, false, Vec::new());
    }

    pub(super) fn finish_media_load(
        self: &Arc<Self>,
        generation: u64,
        media: LoadedMedia,
        start: f64,
        resume_paused: bool,
        diagnostics: Vec<YtdlDiagnostic>,
    ) {
        let _operation = crate::sync::lock_or_recover(&self.playback_operation);
        if !self.is_current_generation(generation) {
            return;
        }
        self.join_previous_teardown();
        self.emit_ytdl_log_messages(&diagnostics);
        let resolved_manifest = media.resolved_manifest;
        let mut playback = None;
        let mut sink_handle = None;
        let mut effective_audio_device = None;
        let mut audio_device_fell_back = false;
        let effective_start = if media.is_live { 0.0 } else { start };
        let streaming_audio = media.streaming_audio.clone();
        if let Some(track) = media.audio_track {
            let mut initial = PlaybackControl::new(resume_paused, self.current_volume());
            initial.muted = self.current_mute();
            initial.speed = self.current_speed();
            let audio_playback = if let Some(streaming) = &streaming_audio {
                PlaybackShared::new_streaming(track, initial, 0.0, streaming.buffer())
            } else {
                PlaybackShared::new(track, initial, 0.0)
            };
            if effective_start > 0.0 {
                audio_playback
                    .clock
                    .seek_to(effective_start, audio_playback.total_frames());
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
        let reconnect_edge_changed = {
            let mut core = crate::sync::lock_or_recover(&self.core);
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
            let effective_paused = core.pause;
            if let Some(playback) = &playback {
                playback.set_paused(effective_paused);
                playback.set_muted(core.mute);
                playback.set_volume(core.volume);
                playback.set_speed(core.speed);
            }
            core.eof_reached = false;
            if let Some(device) = effective_audio_device {
                core.audio_device = device;
            }
            core.duration = Some(media.duration);
            core.is_live = media.is_live;
            core.live_pts_anchor = media.live_pts_anchor;
            if let (Some(anchor), Some(playback)) = (&core.live_pts_anchor, &playback) {
                let clock_playback = Arc::clone(playback);
                anchor.attach_master_clock_reader(Arc::new(move || {
                    clock_playback.clock.position_seconds(0.0)
                }));
            }
            core.title = Some(media.title.clone());
            core.playback = playback.clone();
            core.last_audio_clock_offset_ns =
                playback.as_ref().map(|p| p.clock.discontinuity_offset_ns());
            core.sink_handle = sink_handle;
            core.streaming_audio = streaming_audio;
            if let Some(video) = &video {
                video.shared().set_frame_cache_enabled(false);
                video.shared().clear_frame_cache();
            }
            core.video = video;
            core.paused_for_cache = paused_for_cache(&core);
            let demux_reconnect = media.demux_reconnect.clone();
            let media_title = media.title.clone();
            let media_is_live = media.is_live;
            let media_duration = media.duration;
            let _ = self.window_link.set_playback_no_wake(
                video_shared.clone(),
                playback.clone(),
                effective_start,
                media_duration,
                generation,
            );
            let reconnect_edge_changed = self
                .window_link
                .set_demux_reconnect_signal_no_wake(generation, demux_reconnect);
            let _ = self.window_link.set_media_title_no_wake(Some(media_title));
            let _ = self.window_link.set_is_live_no_wake(media_is_live);
            let _ = self.window_link.set_paused_no_wake(effective_paused);
            let _ = self.window_link.set_speed_no_wake(core.speed);
            self.window_link
                .set_hdr_options_no_wake(core.tone_mapping, core.hdr_compute_peak);
            if let Some(video) = video_shared.as_ref() {
                video.set_hdr_compute_peak(core.hdr_compute_peak);
            }
            let _ = self
                .window_link
                .set_session_paused_for_cache_no_wake(core.paused_for_cache);
            let _ = self.window_link.set_session_eof_reached_no_wake(false);
            let previous_sid = core.sid;
            let previous_subtitles =
                std::mem::replace(&mut core.subtitles, media.subtitles.clone());
            core.sid = resolve_reloaded_sid(previous_sid, &previous_subtitles, &core.subtitles);
            core.last_time_pos = None;
            core.last_time_pos_emitted_at = None;
            core.last_frame_drop_count = core
                .video
                .as_ref()
                .map(|video| video.shared().dropped_frames());
            core.last_pixel_format = core
                .video
                .as_ref()
                .map(|video| video.shared().pixel_format());
            core.fallback_base = effective_start;
            core.fallback_started = Instant::now();
            let _ = core.retry_origin_failure.take();
            // `retry_failed_stream` 由来の再解決だけでなく、`stream_retry_used == true` のまま
            // ライブ最新位置復帰フォールバック等で再ロードされた場合でも回復トラッカを張り直し、
            // 安定再生後に `stream_retry_used` が永遠に解除不能になるのを防ぐ。
            core.stream_retry_recovery = if core.stream_retry_used
                && core.stream_retry_count < MAX_STREAM_RETRIES_PER_MEDIA
            {
                Some(StreamRetryRecoveryProgress::default())
            } else {
                None
            };
            self.sync_window_overlay_snapshot_locked(&core);
            reconnect_edge_changed
        };
        if reconnect_edge_changed {
            self.window_link.notify_window_state_change();
        }
        self.window_link.wake();
        self.notify_state_change();
        let mut events = Vec::new();
        if let Some(manifest_event) = resolved_manifest
            .as_ref()
            .and_then(build_manifest_resolved_event)
        {
            events.push(SessionEvent::Broadcast(manifest_event));
        }
        events.push(SessionEvent::Broadcast(simple_event("file-loaded")));
        for property in [
            ObservableProperty::Duration,
            ObservableProperty::IsLive,
            ObservableProperty::TimePos,
            ObservableProperty::Pause,
            ObservableProperty::EofReached,
            ObservableProperty::PausedForCache,
            ObservableProperty::MediaTitle,
            ObservableProperty::VideoParams,
            ObservableProperty::VideoOutParams,
            ObservableProperty::VideoCodec,
            ObservableProperty::FrameDropCount,
            ObservableProperty::TrackList,
            ObservableProperty::Sid,
            ObservableProperty::AbLoopA,
            ObservableProperty::AbLoopB,
        ] {
            if let Some(value) = property.read_value(self) {
                events.extend(self.observer_events(property, value));
            }
        }
        if audio_device_fell_back {
            if let Some(value) = ObservableProperty::AudioDevice.read_value(self) {
                events.extend(self.observer_events(ObservableProperty::AudioDevice, value));
            }
        }
        self.emit_events(events);
        if let Some(playback) = playback {
            playback.mark_ready();
        }
    }

    pub(super) fn fail_load(
        &self,
        generation: u64,
        error: String,
        diagnostics: Vec<YtdlDiagnostic>,
    ) {
        let _operation = crate::sync::lock_or_recover(&self.playback_operation);
        self.fail_load_locked(generation, error, &diagnostics);
    }

    pub(super) fn fail_load_locked(
        &self,
        generation: u64,
        error: String,
        diagnostics: &[YtdlDiagnostic],
    ) {
        if !self.is_current_generation(generation) {
            return;
        }
        let retry_origin = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            if core.generation != generation {
                return;
            }
            core.retry_origin_failure.take()
        };
        let sanitized_error = redact_manifest_error_text(&error);
        let is_retry_failure = retry_origin.is_some();
        let mut events = Vec::new();
        if let Some(origin) = retry_origin {
            let origin_line = origin.format_log_line();
            let retry_line = format!(
                "ERROR: stream retry failed (source: {}, stage: load): {sanitized_error}",
                origin.source
            );
            tracing::warn!(
                source = origin.source,
                origin_stage = origin.stage.as_str(),
                origin_pos = origin.position,
                origin_detail = %origin_line,
                retry_error = %sanitized_error,
                "再生途中ストリームの再解決ロードに失敗"
            );
            events.extend(self.runtime_error_log_events(&[origin_line, retry_line]));
        } else {
            tracing::warn!(error = %sanitized_error, "loadfile に失敗");
        }
        events.extend(self.ytdl_log_events(diagnostics));
        events.push(SessionEvent::Broadcast(end_file_event("error")));
        self.emit_events(events);
        let has_active_media = {
            let core = crate::sync::lock_or_recover(&self.core);
            core.playback.is_some() || core.video.is_some()
        };
        self.window_link.set_session_reconnecting(false);
        if is_retry_failure || !has_active_media {
            self.window_link.set_session_playback_error(true);
        }
        if !has_active_media {
            self.sink.release_idle_stream();
        }
    }

    pub(super) fn on_eof(self: &Arc<Self>, generation: u64, audio_epoch: Option<u64>) {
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
            let core = crate::sync::lock_or_recover(&self.core);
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
            self.spawn_loop_seek_with(generation, audio_epoch, a, b, seek_seq, |task| {
                std::thread::Builder::new()
                    .name("ytb-loop-seek".to_string())
                    .spawn(task)
                    .map(|_| ())
            });
            return;
        }
        self.finalize_eof(generation, audio_epoch);
    }

    pub(super) fn spawn_loop_seek_with(
        self: &Arc<Self>,
        generation: u64,
        audio_epoch: Option<u64>,
        a: f64,
        b: f64,
        seek_seq: u64,
        spawner: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    ) {
        let session = Arc::clone(self);
        let task = move || {
            if !session.loop_seek_if_still_valid(a, b, generation, seek_seq) {
                // ループ解除や手動シークと競合した場合でも EOF は確定させる。
                // eof_notified はワンショットで消費済みのため、
                // ここでフォールバックしないと EOF が永久に失われる。
                // finalize_eof は終端到達を再検証するため、手動シークで
                // 終端を離れていれば自然に無害化される。
                session.finalize_eof(generation, audio_epoch);
            }
        };
        if let Err(error) = spawner(Box::new(task)) {
            tracing::warn!(%error, "A-B ループシークスレッド起動失敗のため EOF 確定へ退避");
            self.finalize_eof(generation, audio_epoch);
        }
    }

    /// 終端到達を世代・シーク系列・音声 epoch 付きで再検証し、
    /// eof-reached を確定送出する（keep-open 無効時は別スレッドでメディアを
    /// アンロードしてから end-file("eof") を送出する）。
    pub(super) fn finalize_eof(self: &Arc<Self>, generation: u64, audio_epoch: Option<u64>) {
        let (playback, position, seek_seq) = {
            let core = crate::sync::lock_or_recover(&self.core);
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
        let eof_edge_changed;
        let cache_edge_changed;
        let mut window_paused_changed = false;
        {
            let mut core = crate::sync::lock_or_recover(&self.core);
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
            if let Some(progress) = core.stream_retry_recovery.as_mut() {
                progress.pause_tracking();
            }
            if self.keep_open {
                core.pause = true;
                core.fallback_base = position;
                core.fallback_started = Instant::now();
                if let Some(playback) = &playback {
                    playback.set_paused(true);
                }
                window_paused_changed = self.window_link.set_paused_no_wake(true);
            }
            core.last_time_pos = Some(position);
            core.last_time_pos_emitted_at = None;
            let cache_paused = paused_for_cache(&core);
            if cache_paused != core.paused_for_cache {
                core.paused_for_cache = cache_paused;
                cache_event = Some(Value::Bool(cache_paused));
            }
            cache_edge_changed = self
                .window_link
                .set_session_paused_for_cache_no_wake(cache_paused);
            eof_edge_changed = self.window_link.set_session_eof_reached_no_wake(true);
            if self.keep_open {
                self.sync_window_overlay_snapshot_locked(&core);
            }
        }
        if cache_edge_changed || eof_edge_changed {
            self.window_link.notify_window_state_change();
        }
        if window_paused_changed {
            self.window_link.wake();
        }
        if let Some(value) = cache_event {
            events.extend(self.observer_events(ObservableProperty::PausedForCache, value));
        }
        if let Some(value) = ObservableProperty::EofReached.read_value(self) {
            events.extend(self.observer_events(ObservableProperty::EofReached, value));
        }
        if self.keep_open {
            if let Some(value) = ObservableProperty::Pause.read_value(self) {
                events.extend(self.observer_events(ObservableProperty::Pause, value));
            }
        }
        if let Some(value) = ObservableProperty::TimePos.read_value(self) {
            events.extend(self.observer_events(ObservableProperty::TimePos, value));
        }
        self.emit_events(events);
        self.notify_state_change();
        if !self.keep_open {
            // 音声出力コールバック／スレッド上での自己 join デッドロックを避けるため、
            // メディア実体のアンロードとアイドル音声ストリーム解放を別スレッドへ委譲する。
            let session = Arc::clone(self);
            let spawn_res = std::thread::Builder::new()
                .name("ytb-eof-unload".to_string())
                .spawn(move || {
                    if session
                        .stop_current_playback_matching_with_events(
                            true,
                            Some(generation),
                            Some(seek_seq),
                            true,
                            None,
                            false,
                            |_had_media| vec![SessionEvent::Broadcast(end_file_event("eof"))],
                        )
                        .is_some()
                    {
                        session.notify_state_change();
                    }
                });
            if let Err(error) = spawn_res {
                tracing::warn!(%error, "EOF アンロードスレッド起動失敗のため end-file(\"eof\") のみ送出");
                self.emit_events(vec![SessionEvent::Broadcast(end_file_event("eof"))]);
                self.notify_state_change();
            }
        }
    }

    pub(super) fn is_current_generation(&self, generation: u64) -> bool {
        crate::sync::lock_or_recover(&self.core).generation == generation
    }

    pub(super) fn current_volume(&self) -> f64 {
        crate::sync::lock_or_recover(&self.core).volume
    }

    pub(super) fn current_mute(&self) -> bool {
        crate::sync::lock_or_recover(&self.core).mute
    }

    pub(super) fn current_speed(&self) -> f64 {
        crate::sync::lock_or_recover(&self.core).speed
    }

    pub(super) fn current_audio_device(&self) -> String {
        crate::sync::lock_or_recover(&self.core)
            .audio_device
            .clone()
    }

    pub(super) fn eof_callback(self: &Arc<Self>, generation: u64) -> Box<dyn Fn(u64) + Send> {
        let weak: Weak<PlayerSession> = Arc::downgrade(self);
        Box::new(move |eof_epoch| {
            if let Some(session) = weak.upgrade() {
                session.on_eof(generation, Some(eof_epoch));
            }
        })
    }

    /// 音声出力先をストリーム再構築で切り替える。
    /// PlaybackShared と AudioClock は同一インスタンスを使い回し、再生位置を巻き戻さない。
    pub(super) fn switch_audio_device(self: &Arc<Self>, device: &str) -> bool {
        if !self.sink.supports_output_device(device) {
            return false;
        }
        let _operation = crate::sync::lock_or_recover(&self.playback_operation);
        let (playback, generation, previous_device, mut old_handle) = {
            let mut core = crate::sync::lock_or_recover(&self.core);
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
                let mut core = crate::sync::lock_or_recover(&self.core);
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
                        crate::sync::lock_or_recover(&self.core).sink_handle = Some(handle);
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
                            let mut core = crate::sync::lock_or_recover(&self.core);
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

    pub(super) fn join_previous_teardown(&self) {
        let handle = crate::sync::lock_or_recover(&self.previous_teardown).take();
        if let Some(join) = handle {
            let _ = join.join();
        }
    }

    pub(super) fn stop_current_playback(&self, advance_generation: bool) -> (bool, u64) {
        self.stop_current_playback_matching(advance_generation, None, None, false)
            .unwrap_or_else(|| (false, crate::sync::lock_or_recover(&self.core).generation))
    }

    #[cfg(test)]
    pub(super) fn stop_current_playback_for_load(&self, url: &str) -> (bool, u64) {
        self.stop_current_playback_matching(true, None, Some(url), true)
            .unwrap_or_else(|| (false, crate::sync::lock_or_recover(&self.core).generation))
    }

    pub(super) fn stop_current_playback_for_load_and_start(
        &self,
        url: &str,
        clear_subtitles: bool,
    ) -> (bool, u64) {
        let _operation = crate::sync::lock_or_recover(&self.playback_operation);
        let (had_media, generation) = self
            .stop_current_playback_locked(true, None, None, false, Some(url), true, clear_subtitles)
            .unwrap_or_else(|| (false, crate::sync::lock_or_recover(&self.core).generation));
        let mut events = Vec::new();
        if had_media {
            events.push(SessionEvent::Broadcast(end_file_event("stop")));
        }
        events.push(SessionEvent::Broadcast(simple_event("start-file")));
        self.emit_events(events);
        (had_media, generation)
    }

    pub(super) fn stop_current_playback_matching(
        &self,
        advance_generation: bool,
        expected_generation: Option<u64>,
        new_source_url: Option<&str>,
        overlap_teardown: bool,
    ) -> Option<(bool, u64)> {
        self.stop_current_playback_matching_with_events(
            advance_generation,
            expected_generation,
            None,
            false,
            new_source_url,
            overlap_teardown,
            |_| Vec::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn stop_current_playback_matching_with_events(
        &self,
        advance_generation: bool,
        expected_generation: Option<u64>,
        expected_seek_seq: Option<u64>,
        require_eof_reached: bool,
        new_source_url: Option<&str>,
        overlap_teardown: bool,
        build_events: impl FnOnce(bool) -> Vec<SessionEvent>,
    ) -> Option<(bool, u64)> {
        let _operation = crate::sync::lock_or_recover(&self.playback_operation);
        let result = self.stop_current_playback_locked(
            advance_generation,
            expected_generation,
            expected_seek_seq,
            require_eof_reached,
            new_source_url,
            overlap_teardown,
            false,
        )?;
        let extra_events = build_events(result.0);
        if !extra_events.is_empty() {
            self.emit_events(extra_events);
        }
        Some(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn stop_current_playback_locked(
        &self,
        advance_generation: bool,
        expected_generation: Option<u64>,
        expected_seek_seq: Option<u64>,
        require_eof_reached: bool,
        new_source_url: Option<&str>,
        overlap_teardown: bool,
        clear_subtitles: bool,
    ) -> Option<(bool, u64)> {
        let (
            playback,
            mut handle,
            streaming_audio,
            video,
            generation,
            stopped_cache_state,
            was_live,
            cancelled_active_load,
        ) = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            if expected_generation.is_some_and(|expected| core.generation != expected)
                || expected_seek_seq.is_some_and(|expected| core.seek_seq != expected)
                || (require_eof_reached && !core.eof_reached)
            {
                return None;
            }
            let cancelled_active_load = if let Some(cancel) = core.active_load_cancel.take() {
                cancel.store(true, Ordering::Release);
                true
            } else {
                false
            };
            let is_initial_load = core.source_url.is_none();
            if let Some(url) = new_source_url {
                let same_source = core.source_url.as_deref() == Some(url);
                core.source_url = Some(url.to_string());
                core.stream_retry_used = false;
                core.stream_retry_count = 0;
                core.stream_retry_recovery = None;
                core.ab_loop_a = None;
                core.ab_loop_b = None;
                if !same_source {
                    core.subtitles.clear();
                    if !is_initial_load {
                        core.sid = SidSelection::No;
                    }
                }
            }
            core.retry_origin_failure = None;
            core.stream_retry_recovery = None;
            if clear_subtitles {
                core.subtitles.clear();
                if !is_initial_load {
                    core.sid = SidSelection::No;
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
            let was_live = core.is_live;
            core.is_live = false;
            core.live_pts_anchor = None;
            core.title = None;
            core.eof_reached = false;
            let cache_was_paused = core.paused_for_cache;
            core.paused_for_cache = false;
            core.last_time_pos = None;
            core.last_time_pos_emitted_at = None;
            core.last_frame_drop_count = None;
            core.last_pixel_format = None;
            core.last_audio_clock_offset_ns = None;
            core.seek_in_progress = false;
            (
                playback,
                handle,
                streaming_audio,
                video,
                core.generation,
                cache_was_paused,
                was_live,
                cancelled_active_load,
            )
        };
        if cancelled_active_load {
            self.window_link.notify_renderer_waiters();
        }
        let cache_was_paused = stopped_cache_state;
        let had_media = playback.is_some() || video.is_some();
        self.window_link.clear_playback(generation);
        self.window_link.set_session_eof_reached(false);
        self.window_link.set_media_title(None);
        self.window_link.set_is_live(false);
        self.sync_window_overlay_snapshot();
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
                        let replaced =
                            crate::sync::lock_or_recover(&self.previous_teardown).replace(join);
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
            self.emit_events(
                self.observer_events(ObservableProperty::PausedForCache, Value::Bool(false)),
            );
        }
        if was_live {
            self.emit_events(self.observer_events(ObservableProperty::IsLive, Value::Bool(false)));
        }
        Some((had_media, generation))
    }

    pub(super) fn retry_failed_stream(
        self: &Arc<Self>,
        url: String,
        position: f64,
        generation: u64,
        resume_paused: bool,
        failure: ActiveStreamFailure,
    ) {
        let operation = crate::sync::lock_or_recover(&self.playback_operation);
        let (effective_url, retry_count) = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            if core.generation != generation {
                return;
            }
            let can_retry = !core.stream_retry_used
                && core.stream_retry_count < MAX_STREAM_RETRIES_PER_MEDIA
                && core.source_url.as_ref().is_some_and(|source| {
                    should_resolve_with_ytdl(source, self.ytdl_options.enabled)
                });
            if !can_retry {
                drop(core);
                self.fail_active_stream_locked(generation, failure);
                return;
            }
            core.stream_retry_used = true;
            core.stream_retry_count = core.stream_retry_count.saturating_add(1);
            core.stream_retry_recovery = None;
            (
                core.source_url.clone().unwrap_or(url),
                core.stream_retry_count,
            )
        };
        let Some((_, next_generation)) = self.stop_current_playback_locked(
            true,
            Some(generation),
            None,
            false,
            None,
            true,
            false,
        ) else {
            return;
        };
        // `stop_current_playback_locked` は他経路での残留を防ぐため常に `retry_origin_failure` を
        // クリアする。同一 `playback_operation` ロック配下のここで再設定して再解決失敗へ引き継ぐ。
        crate::sync::lock_or_recover(&self.core).retry_origin_failure = Some(failure.clone());
        self.window_link.set_session_reconnecting(true);
        tracing::warn!(
            source = failure.source,
            stage = failure.stage.as_str(),
            pos = failure.position,
            resume_pos = position,
            retry_count,
            max_retries = MAX_STREAM_RETRIES_PER_MEDIA,
            detail = %failure.format_log_line(),
            "再生中のストリームエラーのため再解決を試行する"
        );
        // `spawn_load` も `playback_operation` を取得するため、デッドロック防止のためここで解放する。
        drop(operation);
        self.spawn_load(next_generation, effective_url, position, resume_paused);
    }

    pub(super) fn fail_active_stream(
        self: &Arc<Self>,
        generation: u64,
        failure: ActiveStreamFailure,
    ) {
        let _operation = crate::sync::lock_or_recover(&self.playback_operation);
        self.fail_active_stream_locked(generation, failure);
    }

    pub(super) fn fail_active_stream_locked(&self, generation: u64, failure: ActiveStreamFailure) {
        let Some(_) = self.stop_current_playback_locked(
            true,
            Some(generation),
            None,
            false,
            None,
            false,
            false,
        ) else {
            return;
        };
        self.window_link.set_session_reconnecting(false);
        self.window_link.set_session_playback_error(true);
        let log_line = failure.format_log_line();
        tracing::warn!(
            source = failure.source,
            stage = failure.stage.as_str(),
            pos = failure.position,
            detail = %log_line,
            "再生中のストリームが失敗したため再生を終了する"
        );
        let mut events = self.runtime_error_log_events(&[log_line]);
        events.push(SessionEvent::Broadcast(end_file_event("error")));
        self.emit_events(events);
    }
}

/// 同一動画リロード時に旧トラック一覧の `(language.to_ascii_lowercase(), automatic)` で
/// 新トラック一覧を再照合して `sid` を復元する。旧一覧に該当 ID が無い初回／再起動直後は
/// 従来どおり新一覧の ID 直接一致へフォールバックし、見つからなければ `SidSelection::No` へ閉じる。
pub(super) fn resolve_reloaded_sid(
    previous_sid: SidSelection,
    previous_tracks: &[SubtitleTrack],
    new_tracks: &[SubtitleTrack],
) -> SidSelection {
    match previous_sid {
        SidSelection::Auto => SidSelection::Auto,
        SidSelection::No => SidSelection::No,
        SidSelection::Track(prev_id) => {
            if let Some(prev_track) = previous_tracks.iter().find(|track| track.id == prev_id) {
                let target_lang = prev_track.language.to_ascii_lowercase();
                let target_auto = prev_track.automatic;
                new_tracks
                    .iter()
                    .find(|track| {
                        track.automatic == target_auto
                            && track.language.to_ascii_lowercase() == target_lang
                    })
                    .map_or(SidSelection::No, |track| SidSelection::Track(track.id))
            } else if new_tracks.iter().any(|track| track.id == prev_id) {
                SidSelection::Track(prev_id)
            } else {
                SidSelection::No
            }
        }
    }
}
