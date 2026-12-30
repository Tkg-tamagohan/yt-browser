use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::error::YtbError;
use crate::model::{StreamErrorStage, StreamFailure};
use crate::protocol::CommandResponse;
use crate::subtitle::SubtitleRenderer;

use super::media_load::should_resolve_with_ytdl;
use super::properties::{selected_subtitle_lines, track_list_json};
use super::{
    audio_starved, clamp_media_position, fallback_position, fallback_position_unclamped, outcome,
    paused_for_cache, video_eof_reached, ActiveStreamFailure, CommandOutcome, ObservableProperty,
    PlayerSession, MAX_STREAM_RETRIES_PER_MEDIA,
};

/// `time-pos` の定常通知最小間隔（60Hz 連発を抑止し約 10Hz へ正規化する）。
/// 100ms 定期タイマのジッタで 1 周期飛ばさないよう 85ms とする。
const TIME_POS_EMIT_MIN_INTERVAL: Duration = Duration::from_millis(85);

enum JumpToLiveAction {
    Done(CommandOutcome),
    FallbackReload {
        url: String,
        generation: u64,
        resumed_from_pause: bool,
        cache_was_paused: bool,
    },
}

impl PlayerSession {
    pub(super) fn position_notifier_active(&self) -> bool {
        let core = crate::sync::lock_or_recover(&self.core);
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
                        } else {
                            // 一時停止中でもアクティブストリーム障害（描画/デコード/音声失敗）のみ検知する。
                            pending_action = session.step_active_stream_failure_check();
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

    pub(super) fn seek_to(&self, seconds: f64, request_id: Option<u64>) -> CommandOutcome {
        if !seconds.is_finite() || seconds < 0.0 {
            return outcome(CommandResponse::invalid_parameter(request_id));
        }
        let _operation = crate::sync::lock_or_recover(&self.playback_operation);
        self.seek_to_locked(seconds, request_id, false)
    }

    /// playback_operation ロック保持中に実行するシーク本体。
    /// keep_cache はコマ送り専用で、同一動画のフレームキャッシュを保持する。
    pub(super) fn seek_to_locked(
        &self,
        seconds: f64,
        request_id: Option<u64>,
        keep_cache: bool,
    ) -> CommandOutcome {
        let (generation, playback, streaming_audio, video, has_media, duration, is_live) = {
            let core = crate::sync::lock_or_recover(&self.core);
            (
                core.generation,
                core.playback.clone(),
                core.streaming_audio.clone(),
                core.video.clone(),
                core.playback.is_some() || core.video.is_some(),
                core.duration,
                core.is_live,
            )
        };
        if !has_media || is_live {
            return outcome(CommandResponse::success(None, request_id));
        }
        let target = duration
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .map_or(seconds, |duration| seconds.min(duration));
        let cache_was_paused = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            core.seek_seq = core.seek_seq.wrapping_add(1);
            core.seek_in_progress = true;
            if let Some(progress) = core.stream_retry_recovery.as_mut() {
                progress.pause_tracking();
            }
            if let Some(playback) = &playback {
                playback.begin_seek();
            }
            let cache_was_paused = core.paused_for_cache;
            core.paused_for_cache = false;
            self.window_link.set_session_paused_for_cache(false);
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
        match (&video, &streaming_audio, shared_demuxer) {
            // 分離 DASH（2 本の独立 demuxer）は映像/音声シークを並列実行してシーク RTT を短縮する。
            (Some(video), Some(streaming), false) => {
                let (video_ok, audio_ok) = seek_split_streams_in_parallel(
                    || {
                        if keep_cache {
                            video.seek_keep_cache(target);
                        } else {
                            video.seek(target);
                        }
                    },
                    || {
                        if let Err(error) = streaming.seek(target) {
                            tracing::warn!(%error, "音声ストリームのシークに失敗");
                        }
                    },
                );
                // パニック吸収時に遮断済みのデコード世代・音声出力フラグが無エラーで残留しないようエラー経路へ合流させる。
                record_split_seek_outcome(
                    video_ok.is_some(),
                    audio_ok.is_some(),
                    |message| {
                        let _ = video.shared().set_error(message.to_string());
                    },
                    |message| {
                        let _ = streaming.buffer().set_error(message.to_string());
                    },
                );
            }
            (Some(video), _, _) => {
                if keep_cache {
                    video.seek_keep_cache(target);
                } else {
                    video.seek(target);
                }
            }
            (None, Some(streaming), false) => {
                if let Err(error) = streaming.seek(target) {
                    tracing::warn!(%error, "音声ストリームのシークに失敗");
                }
            }
            (None, _, _) => {}
        }
        {
            let mut core = crate::sync::lock_or_recover(&self.core);
            if core.generation != generation {
                if let Some(playback) = &playback {
                    playback.finish_seek(target);
                }
                core.seek_in_progress = false;
                return outcome(CommandResponse::success(None, request_id));
            }
            core.eof_reached = false;
            core.last_time_pos = Some(target);
            core.last_time_pos_emitted_at = None;
            core.fallback_base = target;
            core.fallback_started = Instant::now();
            if let Some(playback) = &playback {
                playback.finish_seek(target);
            }
            if let Some(progress) = core.stream_retry_recovery.as_mut() {
                progress.pause_tracking();
            }
            core.seek_in_progress = false;
        }
        self.window_link.set_session_eof_reached(false);
        self.window_link.notify_seek(target, generation);
        let mut events = Vec::new();
        if cache_was_paused {
            events.extend(
                self.observer_events(ObservableProperty::PausedForCache, Value::Bool(false)),
            );
        }
        events.extend(self.observer_events(ObservableProperty::EofReached, Value::Bool(false)));
        events.extend(self.observer_events(ObservableProperty::TimePos, serde_json::json!(target)));
        self.notify_state_change();
        CommandOutcome {
            response: CommandResponse::success(None, request_id),
            events,
            shutdown: false,
        }
    }

    /// ライブ配信の最新位置（ライブエッジ）へ復帰する。
    /// 既存接続の再オープン失敗かつ `source_url` 解決可能な場合は `playback_operation` ロック外で再解決へフォールバックする。
    pub(super) fn jump_to_live(self: &Arc<Self>, request_id: Option<u64>) -> CommandOutcome {
        let action = {
            let _operation = crate::sync::lock_or_recover(&self.playback_operation);
            self.jump_to_live_locked(request_id)
        };
        self.finish_jump_to_live_action(request_id, action)
    }

    #[cfg(test)]
    pub(super) fn jump_to_live_with_split_commit_override(
        self: &Arc<Self>,
        request_id: Option<u64>,
        commit_pair: impl FnOnce(
            crate::demux::PreparedLiveJump,
            crate::demux::PreparedLiveJump,
        ) -> (Result<u64, YtbError>, Result<u64, YtbError>),
    ) -> CommandOutcome {
        let action = {
            let _operation = crate::sync::lock_or_recover(&self.playback_operation);
            self.jump_to_live_locked_with_commit(request_id, commit_pair)
        };
        self.finish_jump_to_live_action(request_id, action)
    }

    fn finish_jump_to_live_action(
        self: &Arc<Self>,
        request_id: Option<u64>,
        action: JumpToLiveAction,
    ) -> CommandOutcome {
        match action {
            JumpToLiveAction::Done(outcome) => outcome,
            JumpToLiveAction::FallbackReload {
                url,
                generation,
                resumed_from_pause,
                cache_was_paused,
            } => {
                let mut events = Vec::new();
                if let Some((_, next_generation)) =
                    self.stop_current_playback_matching(true, Some(generation), None, true)
                {
                    if resumed_from_pause {
                        self.window_link.set_paused(false);
                        self.sync_window_overlay_snapshot();
                        events.extend(
                            self.observer_events(ObservableProperty::Pause, Value::Bool(false)),
                        );
                    }
                    if cache_was_paused {
                        events.extend(self.observer_events(
                            ObservableProperty::PausedForCache,
                            Value::Bool(false),
                        ));
                    }
                    self.spawn_load(next_generation, url, 0.0, false);
                }
                CommandOutcome {
                    response: CommandResponse::success(None, request_id),
                    events,
                    shutdown: false,
                }
            }
        }
    }

    fn jump_to_live_locked(&self, request_id: Option<u64>) -> JumpToLiveAction {
        self.jump_to_live_locked_with_commit(request_id, commit_split_dash_live_jumps)
    }

    fn jump_to_live_locked_with_commit(
        &self,
        request_id: Option<u64>,
        commit_pair: impl FnOnce(
            crate::demux::PreparedLiveJump,
            crate::demux::PreparedLiveJump,
        ) -> (Result<u64, YtbError>, Result<u64, YtbError>),
    ) -> JumpToLiveAction {
        let (
            generation,
            current_pos,
            playback,
            streaming_audio,
            video,
            source_url,
            cache_was_paused,
            jump_id,
        ) = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            let has_media = core.playback.is_some() || core.video.is_some();
            if !has_media || !core.is_live {
                return JumpToLiveAction::Done(outcome(CommandResponse::success(None, request_id)));
            }
            let current_pos = core
                .playback
                .as_ref()
                .map(|playback| playback.position_seconds())
                .unwrap_or_else(|| fallback_position(&core));
            let next_jump_id = core.live_jump_seq.wrapping_add(1);
            let jump_id = if next_jump_id == 0 { 1 } else { next_jump_id };
            core.live_jump_seq = jump_id;
            core.seek_seq = core.seek_seq.wrapping_add(1);
            core.seek_in_progress = true;
            if let Some(progress) = core.stream_retry_recovery.as_mut() {
                progress.pause_tracking();
            }
            let cache_was_paused = core.paused_for_cache;
            core.paused_for_cache = false;
            self.window_link.set_session_paused_for_cache(false);
            if let Some(playback) = &core.playback {
                playback.begin_seek();
            }
            (
                core.generation,
                current_pos,
                core.playback.clone(),
                core.streaming_audio.clone(),
                core.video.clone(),
                core.source_url.clone(),
                cache_was_paused,
                jump_id,
            )
        };

        if let Some(streaming) = &streaming_audio {
            streaming.prepare_live_jump_buffers();
        }
        let prev_video_gen = video.as_ref().and_then(|video| video.prepare_live_jump());

        let shared_demuxer = match (&streaming_audio, &video) {
            (Some(streaming), Some(video)) => streaming.demuxer_ptr() == video.demuxer_ptr(),
            _ => false,
        };
        let mut video_gen: Option<u64> = None;
        let mut jump_error = None;
        let mut partial_commit = false;
        match (&video, &streaming_audio, shared_demuxer) {
            // split DASH（2 本の独立 demuxer）は並列に reopen_input を実行して合計待機時間を
            // 5 秒以内に収め、双方成功時のみ 2 相コミットで同時確定して片側分裂を防ぐ。
            (Some(video), Some(streaming), false) => {
                let (v_res, a_res) = std::thread::scope(|scope| {
                    let v_task =
                        scope.spawn(|| video.prepare_live_jump_demuxer(jump_id, current_pos));
                    let a_task =
                        scope.spawn(|| streaming.prepare_live_jump_demuxer(jump_id, current_pos));
                    (
                        v_task.join().unwrap_or_else(|_| {
                            Err(YtbError::Ffmpeg(
                                "映像ライブ復帰準備スレッドが異常終了しました".into(),
                            ))
                        }),
                        a_task.join().unwrap_or_else(|_| {
                            Err(YtbError::Ffmpeg(
                                "音声ライブ復帰準備スレッドが異常終了しました".into(),
                            ))
                        }),
                    )
                });
                match (v_res, a_res) {
                    (Ok(v_prepared), Ok(a_prepared)) => {
                        let (v_commit, a_commit) = commit_pair(v_prepared, a_prepared);
                        match (v_commit, a_commit) {
                            (Ok(next_gen), Ok(_)) => {
                                video.finish_live_jump(next_gen);
                                video_gen = Some(next_gen);
                            }
                            (Ok(_), Err(error)) => {
                                // 片側のみ確定済みの状態で世代復元や出力遮断解除を行うと A/V が分裂するため、
                                // フォールバック再解決またはアクティブストリーム停止へ委ねる。
                                partial_commit = true;
                                jump_error = Some(error);
                            }
                            (Err(error), Ok(_)) => {
                                partial_commit = true;
                                jump_error = Some(error);
                            }
                            (Err(error), Err(_)) => {
                                jump_error = Some(error);
                            }
                        }
                    }
                    (Ok(v_prepared), Err(error)) => {
                        v_prepared.rollback();
                        jump_error = Some(error);
                    }
                    (Err(error), Ok(a_prepared)) => {
                        a_prepared.rollback();
                        jump_error = Some(error);
                    }
                    (Err(error), Err(_)) => {
                        jump_error = Some(error);
                    }
                }
            }
            (Some(video), _, _) => match video.jump_to_live_demuxer(jump_id, current_pos) {
                Ok(next_gen) => {
                    video.finish_live_jump(next_gen);
                    video_gen = Some(next_gen);
                }
                Err(error) => {
                    jump_error = Some(error);
                }
            },
            (None, Some(streaming), _) => {
                if let Err(error) = streaming.jump_to_live(jump_id, current_pos) {
                    jump_error = Some(error);
                }
            }
            (None, None, _) => {}
        }

        if let Some(error) = jump_error {
            let can_fallback = source_url
                .as_ref()
                .is_some_and(|url| should_resolve_with_ytdl(url, self.ytdl_options.enabled));
            if can_fallback {
                let fallback = {
                    let mut core = crate::sync::lock_or_recover(&self.core);
                    if core.generation != generation {
                        if let Some(playback) = &playback {
                            playback.finish_seek(current_pos);
                        }
                        core.seek_in_progress = false;
                        None
                    } else {
                        let resumed_from_pause = core.pause;
                        core.pause = false;
                        core.seek_in_progress = false;
                        Some(resumed_from_pause)
                    }
                };
                if let Some(resumed_from_pause) = fallback {
                    if let Some(video) = &video {
                        video.shared().disable_and_clear_frame_cache();
                    }
                    tracing::warn!(
                        %error,
                        "ライブエッジ再接続失敗のため source_url 再解決へフォールバック"
                    );
                    if let Some(url) = source_url {
                        return JumpToLiveAction::FallbackReload {
                            url,
                            generation,
                            resumed_from_pause,
                            cache_was_paused,
                        };
                    }
                } else {
                    return JumpToLiveAction::Done(outcome(CommandResponse::success(
                        None, request_id,
                    )));
                }
            }

            if partial_commit {
                let stale_generation = {
                    let mut core = crate::sync::lock_or_recover(&self.core);
                    if core.generation != generation {
                        if let Some(playback) = &playback {
                            playback.finish_seek(current_pos);
                        }
                        true
                    } else {
                        core.seek_in_progress = false;
                        false
                    }
                };
                if stale_generation {
                    return JumpToLiveAction::Done(outcome(CommandResponse::success(
                        None, request_id,
                    )));
                }
                self.fail_active_stream_locked(
                    generation,
                    ActiveStreamFailure {
                        source: "video+audio",
                        stage: StreamErrorStage::Demux,
                        position: current_pos,
                        message: error.to_string(),
                    },
                );
                let mut events = Vec::new();
                if cache_was_paused {
                    events.extend(
                        self.observer_events(
                            ObservableProperty::PausedForCache,
                            Value::Bool(false),
                        ),
                    );
                }
                return JumpToLiveAction::Done(CommandOutcome {
                    response: CommandResponse::operation_error(request_id),
                    events,
                    shutdown: false,
                });
            }

            if let Some(video) = &video {
                if let Some(target_gen) = video_gen.or(prev_video_gen) {
                    video.finish_live_jump(target_gen);
                }
            }
            if let Some(streaming) = &streaming_audio {
                streaming.restore_after_failed_live_jump();
            }
            {
                let mut core = crate::sync::lock_or_recover(&self.core);
                if let Some(playback) = &playback {
                    playback.finish_seek(current_pos);
                }
                core.seek_in_progress = false;
            }
            tracing::warn!(%error, "ライブエッジへの再接続に失敗");
            let mut events = Vec::new();
            if cache_was_paused {
                events.extend(
                    self.observer_events(ObservableProperty::PausedForCache, Value::Bool(false)),
                );
            }
            return JumpToLiveAction::Done(CommandOutcome {
                response: CommandResponse::operation_error(request_id),
                events,
                shutdown: false,
            });
        }

        let resumed_from_pause = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            if core.generation != generation {
                if let Some(playback) = &playback {
                    playback.finish_seek(current_pos);
                }
                core.seek_in_progress = false;
                return JumpToLiveAction::Done(outcome(CommandResponse::success(None, request_id)));
            }
            core.eof_reached = false;
            core.last_time_pos = Some(current_pos);
            core.last_time_pos_emitted_at = None;
            core.fallback_base = current_pos;
            core.fallback_started = Instant::now();
            core.seek_in_progress = false;
            let resumed_from_pause = core.pause;
            core.pause = false;
            if let Some(playback) = &playback {
                playback.set_paused(false);
                playback.finish_seek(current_pos);
            }
            resumed_from_pause
        };
        if let Some(video) = &video {
            video.shared().disable_and_clear_frame_cache();
        }
        self.window_link.set_paused(false);
        self.window_link.set_session_eof_reached(false);
        self.sync_window_overlay_snapshot();
        self.window_link.notify_seek(current_pos, generation);
        self.window_link.wake();
        self.notify_state_change();
        let mut events = Vec::new();
        if cache_was_paused {
            events.extend(
                self.observer_events(ObservableProperty::PausedForCache, Value::Bool(false)),
            );
        }
        events.extend(self.observer_events(ObservableProperty::EofReached, Value::Bool(false)));
        if resumed_from_pause {
            events.extend(self.observer_events(ObservableProperty::Pause, Value::Bool(false)));
        }
        events.extend(
            self.observer_events(ObservableProperty::TimePos, serde_json::json!(current_pos)),
        );
        JumpToLiveAction::Done(CommandOutcome {
            response: CommandResponse::success(None, request_id),
            events,
            shutdown: false,
        })
    }

    /// 現在の decode 済みフレームを PNG へ保存し、選択字幕を合成する。
    pub(super) fn screenshot_to_file(
        &self,
        path: &Path,
        request_id: Option<u64>,
    ) -> CommandOutcome {
        let (video, position, sid, tracks, cancel, generation, before_track_list) = {
            let core = crate::sync::lock_or_recover(&self.core);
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
            let _screenshot_operation = crate::sync::lock_or_recover(&self.screenshot_operation);
            let _operation = crate::sync::lock_or_recover(&self.playback_operation);
            {
                let core = crate::sync::lock_or_recover(&self.core);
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
                let core = crate::sync::lock_or_recover(&self.core);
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
                let mut renderer_guard = crate::sync::lock_or_recover(&self.offscreen_renderer);
                let renderer = match renderer_guard.as_ref() {
                    Some(existing) => existing,
                    None => renderer_guard.insert(crate::render::GpuYuvRenderer::new_headless()?),
                };
                renderer.render_offscreen_with_options(&frame.frame, &options)?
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
                let core = crate::sync::lock_or_recover(&self.core);
                (core.generation == generation, track_list_json(&core))
            };
            if !same_generation || after_track_list == before_track_list {
                Vec::new()
            } else {
                self.observer_events(ObservableProperty::TrackList, after_track_list)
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

    /// 無音コマ送り。一時停止へ移行し、1 フレーム分期間だけ前後へ移動する。
    /// 逆方向はまずフレームキャッシュを引き、命中しなければシークによる GOP 遡及再デコードへ退避する。
    pub(super) fn frame_step(&self, direction: i32, request_id: Option<u64>) -> CommandOutcome {
        self.frame_step_inner(direction, request_id, None)
            .expect("ガードなしの frame_step は常に Some を返す")
    }

    /// マウスホイール由来のコマ送り。`playback_operation -> core` のロック順序で
    /// 世代一致・一時停止中・映像あり・EOF 前進不可を再検証し、不成立時は
    /// `core.pause` を書き換えずに `None` を返して中断する。
    pub(super) fn frame_step_if_paused(
        &self,
        direction: i32,
        expected_generation: u64,
    ) -> Option<CommandOutcome> {
        self.frame_step_inner(direction, None, Some(expected_generation))
    }

    fn frame_step_inner(
        &self,
        direction: i32,
        request_id: Option<u64>,
        expected_paused_generation: Option<u64>,
    ) -> Option<CommandOutcome> {
        let _operation = crate::sync::lock_or_recover(&self.playback_operation);
        let (playback, video, duration, is_live, was_paused, generation, core_speed) = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            if let Some(expected_generation) = expected_paused_generation {
                let skip_forward_eof = direction > 0
                    && core.eof_reached
                    && core
                        .video
                        .as_ref()
                        .is_some_and(|video| video.shared().queue_len() == 0);
                if core.generation != expected_generation
                    || !core.pause
                    || core.video.is_none()
                    || skip_forward_eof
                {
                    if !core.pause || (core.generation == expected_generation && skip_forward_eof) {
                        core.frame_step_wheel_accum = 0.0;
                    }
                    return None;
                }
            }
            (
                core.playback.clone(),
                core.video.clone(),
                core.duration,
                core.is_live,
                core.pause,
                core.generation,
                core.speed,
            )
        };
        let Some(video) = video else {
            return Some(outcome(CommandResponse::success(None, request_id)));
        };
        let interval = video.shared().params().frame_interval();
        let current_speed = playback
            .as_ref()
            .map(|playback| playback.control().speed)
            .unwrap_or(core_speed);
        let position = {
            let core = crate::sync::lock_or_recover(&self.core);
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
                let mut core = crate::sync::lock_or_recover(&self.core);
                core.fallback_base = fallback_position(&core);
                core.pause = true;
                core.last_time_pos_emitted_at = None;
                if let Some(progress) = core.stream_retry_recovery.as_mut() {
                    progress.pause_tracking();
                }
                let cache_was_paused = core.paused_for_cache;
                core.paused_for_cache = false;
                self.window_link.set_session_paused_for_cache(false);
                cache_was_paused
            };
            if cache_was_paused {
                events.extend(
                    self.observer_events(ObservableProperty::PausedForCache, Value::Bool(false)),
                );
            }
            self.window_link.set_paused(true);
            self.sync_window_overlay_snapshot();
            if let Some(playback) = &playback {
                playback.set_paused(true);
            }
            events.extend(self.observer_events(ObservableProperty::Pause, Value::Bool(true)));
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
        // ライブ配信でも表示キューにデコード済みの次フレームがあれば前進表示を許可する。
        // この経路は frame_cache_enabled を変更しないためゼロコピー契約を維持する。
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
                    let eof_was_reached = {
                        let mut core = crate::sync::lock_or_recover(&self.core);
                        let eof_was_reached = core.eof_reached;
                        core.seek_seq = core.seek_seq.wrapping_add(1);
                        core.eof_reached = false;
                        core.last_time_pos = Some(frame_position);
                        core.last_time_pos_emitted_at = None;
                        core.fallback_base = frame_position;
                        core.fallback_started = Instant::now();
                        eof_was_reached
                    };
                    if let Some(playback) = &playback {
                        playback.finish_seek(frame_position);
                    }
                    self.window_link.set_session_eof_reached(false);
                    self.window_link.notify_seek(frame_position, generation);
                    if eof_was_reached {
                        events.extend(
                            self.observer_events(
                                ObservableProperty::EofReached,
                                Value::Bool(false),
                            ),
                        );
                    }
                    events.extend(self.observer_events(
                        ObservableProperty::TimePos,
                        serde_json::json!(frame_position),
                    ));
                    video.shared().present_step_frame(frame);
                    self.notify_state_change();
                    return Some(CommandOutcome {
                        response: CommandResponse::success(None, request_id),
                        events,
                        shutdown: false,
                    });
                }
            }
        }
        // 再生中（!was_paused）の単発逆コマ送りでは常駐キャッシュも先行フレーム蓄積も有効化せず、
        // 一時停止中の連続操作からオンデマンドで有効化する。
        let keep_cache = !is_live && was_paused;
        if keep_cache {
            video.shared().set_frame_cache_enabled(true);
        }
        let seek_outcome = self.seek_to_locked(target, request_id, keep_cache);
        let seek_failed =
            seek_outcome.response.error != "success" || video.shared().error().is_some();
        let rollback_frame_cache = {
            let core = crate::sync::lock_or_recover(&self.core);
            should_rollback_frame_cache(seek_failed, generation, core.generation, core.pause)
        };
        if rollback_frame_cache {
            video.shared().disable_and_clear_frame_cache();
        }
        events.extend(seek_outcome.events);
        if !rollback_frame_cache {
            if let Some(frame) = cache_hit {
                video.shared().present_step_frame(frame);
            }
        }
        self.notify_state_change();
        Some(CommandOutcome {
            response: seek_outcome.response,
            events,
            shutdown: false,
        })
    }

    /// A-B ループ発火時のシーク。ロック取得後に世代・pause・ループ設定を
    /// 再検証し、競合する操作（loadfile・手動シーク・ループ解除）を上書きしない。
    /// 戻り値はシークを実行したかどうか。偽の場合、呼び出し側は
    /// EOF 確定などのフォールバックを行う。
    pub(super) fn loop_seek_if_still_valid(
        self: &Arc<Self>,
        a: f64,
        b: f64,
        generation: u64,
        expected_seek_seq: u64,
    ) -> bool {
        let _operation = crate::sync::lock_or_recover(&self.playback_operation);
        {
            let core = crate::sync::lock_or_recover(&self.core);
            // seek_seq の一致も確認する。発火後に手動シークが完了していると
            // generation・pause・ループ値は変わらないため、これがないと
            // ユーザーの手動シーク結果をループで上書きしてしまう。
            let still_valid = core.generation == generation
                && core.seek_seq == expected_seek_seq
                && !core.pause
                && !core.is_live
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

    #[cfg(test)]
    pub(super) fn emit_time_position_if_changed(self: &Arc<Self>) {
        if let Some(action) = self.step_position_notifier() {
            self.execute_position_notifier_action(action);
        }
    }

    pub(super) fn execute_position_notifier_action(
        self: &Arc<Self>,
        action: PositionNotifierAction,
    ) {
        match action {
            PositionNotifierAction::FailActiveStream {
                generation,
                failure,
            } => {
                self.fail_active_stream(generation, failure);
            }
            PositionNotifierAction::RetryFailedStream {
                url,
                position,
                generation,
                resume_paused,
                failure,
            } => {
                self.retry_failed_stream(url, position, generation, resume_paused, failure);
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

    #[cfg(test)]
    pub(super) fn trigger_fallback_reload_for_test(
        self: &Arc<Self>,
        url: String,
        generation: u64,
        resumed_from_pause: bool,
        cache_was_paused: bool,
    ) -> CommandOutcome {
        self.finish_jump_to_live_action(
            Some(99),
            JumpToLiveAction::FallbackReload {
                url,
                generation,
                resumed_from_pause,
                cache_was_paused,
            },
        )
    }

    /// 定常の再生位置・observer 通知を非ブロッキングに処理し、スレッド合流や再解決を伴う
    /// 稀なブロッキング操作（エラー終了・403 リトライ・A-B ループシーク・映像のみ EOF）のみ
    /// 呼び出し元へ返して `spawn_blocking` へ委譲する。
    pub(super) fn step_active_stream_failure_check(&self) -> Option<PositionNotifierAction> {
        let mut core = crate::sync::lock_or_recover(&self.core);
        self.step_active_stream_failure_check_locked(&mut core)
    }

    fn step_active_stream_failure_check_locked(
        &self,
        core: &mut super::SessionCore,
    ) -> Option<PositionNotifierAction> {
        if core.seek_in_progress {
            return None;
        }
        let audio_failure = core
            .playback
            .as_ref()
            .and_then(|playback| playback.stream_failure());
        let video_failure = core
            .video
            .as_ref()
            .and_then(|video| video.shared().failure());
        let current_position = core
            .playback
            .as_ref()
            .map(|playback| playback.position_seconds())
            .unwrap_or_else(|| fallback_position(core));
        let has_active_stream = core.playback.is_some() || core.video.is_some();
        let render_failure = has_active_stream
            .then(|| self.window_link.render_failure())
            .flatten()
            .map(|failure| ActiveStreamFailure {
                source: "render",
                stage: failure.stage,
                position: current_position,
                message: failure.message,
            });
        if let Some(failure) =
            combine_active_stream_failure(audio_failure, video_failure, current_position)
                .or(render_failure)
        {
            if let Some(progress) = core.stream_retry_recovery.as_mut() {
                progress.pause_tracking();
            }
            if failure.stage == StreamErrorStage::Demux
                && !core.stream_retry_used
                && core.stream_retry_count < MAX_STREAM_RETRIES_PER_MEDIA
            {
                if let Some(url) = core
                    .source_url
                    .as_ref()
                    .filter(|url| should_resolve_with_ytdl(url, self.ytdl_options.enabled))
                {
                    let url = url.clone();
                    let resume_position = if core.is_live { 0.0 } else { current_position };
                    return Some(PositionNotifierAction::RetryFailedStream {
                        url,
                        position: resume_position,
                        generation: core.generation,
                        resume_paused: core.pause,
                        failure,
                    });
                }
            }
            return Some(PositionNotifierAction::FailActiveStream {
                generation: core.generation,
                failure,
            });
        }
        None
    }

    pub(super) fn step_position_notifier(self: &Arc<Self>) -> Option<PositionNotifierAction> {
        let mut video_eof_generation = None;
        let mut cache_event = None;
        let mut frame_drop_event = None;
        let mut pixel_format_changed = false;
        let (position, time_pos_changed, audio_clock_offset_changed) = {
            let mut core = crate::sync::lock_or_recover(&self.core);
            if core.seek_in_progress {
                return None;
            }
            if let Some(action) = self.step_active_stream_failure_check_locked(&mut core) {
                return Some(action);
            }
            let current_position = core
                .playback
                .as_ref()
                .map(|playback| playback.position_seconds())
                .unwrap_or_else(|| fallback_position(&core));
            let active_healthy_playback = (core.playback.is_some() || core.video.is_some())
                && !core.pause
                && !core.eof_reached
                && !paused_for_cache(&core);
            if active_healthy_playback
                && core.stream_retry_used
                && core.stream_retry_count < MAX_STREAM_RETRIES_PER_MEDIA
            {
                let speed = core.speed;
                let is_live = core.is_live;
                if let Some(progress) = core.stream_retry_recovery.as_mut() {
                    if progress.note_active_tick(Instant::now(), current_position, speed, is_live) {
                        core.stream_retry_used = false;
                        core.stream_retry_recovery = None;
                    }
                }
            } else if let Some(progress) = core.stream_retry_recovery.as_mut() {
                progress.pause_tracking();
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
            if let Some(anchor) = &core.live_pts_anchor {
                anchor.update_master_seconds(position);
            }
            if let Some(video) = &core.video {
                // 映像枯渇中は音声マスタークロックが進行し続けるため追いつき制御を停止しない。
                let clock_paused = core.pause || audio_starved(&core) || core.eof_reached;
                video.shared().update_master_clock(position, clock_paused);
            }
            // A-B ループは終端処理より先に判定する。B と終端へ同じ監視周期で
            // 達した映像 only 入力でも終了せず A へ戻るため。
            // pause 中およびライブ配信中は発火させない（ライブは seek が no-op のため
            // LoopSeek で早期リターンすると後続のプロパティ通知が永久停止する）。
            if !core.pause && !core.is_live {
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
                self.window_link.set_session_paused_for_cache(cache_paused);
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
            let mut audio_clock_offset_changed = false;
            if let Some(playback) = &core.playback {
                let offset_ns = playback.clock.discontinuity_offset_ns();
                if core
                    .last_audio_clock_offset_ns
                    .is_some_and(|prev| prev != offset_ns)
                {
                    audio_clock_offset_changed = true;
                }
                core.last_audio_clock_offset_ns = Some(offset_ns);
            } else {
                core.last_audio_clock_offset_ns = None;
            }
            let now = Instant::now();
            let time_pos_throttled = core.last_time_pos_emitted_at.is_some_and(|last_at| {
                now.saturating_duration_since(last_at) < TIME_POS_EMIT_MIN_INTERVAL
            });
            let time_pos_changed = !time_pos_throttled
                && !core
                    .last_time_pos
                    .is_some_and(|last| (last - position).abs() < 0.01);
            if !time_pos_changed
                && video_eof_generation.is_none()
                && cache_event.is_none()
                && frame_drop_event.is_none()
                && !pixel_format_changed
                && !audio_clock_offset_changed
            {
                return None;
            }
            if time_pos_changed {
                core.last_time_pos = Some(position);
                core.last_time_pos_emitted_at = Some(now);
            }
            (position, time_pos_changed, audio_clock_offset_changed)
        };
        if audio_clock_offset_changed {
            // WaitUntil 設定後に前方クロックジャンプが消費された場合も窓イベントループを再起床させる。
            self.window_link.notify_window_state_change();
        }
        let mut events = Vec::new();
        if let Some(value) = cache_event {
            events.extend(self.observer_events(ObservableProperty::PausedForCache, value));
        }
        if let Some(value) = frame_drop_event {
            events.extend(self.observer_events(ObservableProperty::FrameDropCount, value));
        }
        if pixel_format_changed {
            for property in [
                ObservableProperty::VideoParams,
                ObservableProperty::VideoOutParams,
            ] {
                if let Some(value) = property.read_value(self) {
                    events.extend(self.observer_events(property, value));
                }
            }
        }
        if time_pos_changed {
            events.extend(
                self.observer_events(ObservableProperty::TimePos, serde_json::json!(position)),
            );
        }
        if !events.is_empty() {
            self.emit_events(events);
        }
        video_eof_generation.map(|generation| PositionNotifierAction::VideoEof { generation })
    }
}

pub(super) enum PositionNotifierAction {
    FailActiveStream {
        generation: u64,
        failure: ActiveStreamFailure,
    },
    RetryFailedStream {
        url: String,
        position: f64,
        generation: u64,
        resume_paused: bool,
        failure: ActiveStreamFailure,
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

fn combine_active_stream_failure(
    audio: Option<StreamFailure>,
    video: Option<StreamFailure>,
    position: f64,
) -> Option<ActiveStreamFailure> {
    match (audio, video) {
        (Some(audio), Some(video)) => {
            // 片側の Demux 切断に起因して他方が Decode 失敗したときに再解決機会を失わないよう、
            // どちらかが Demux であれば Demux 扱いとし、両方 Decode のみ Decode とする。
            let stage = if audio.stage == StreamErrorStage::Demux
                || video.stage == StreamErrorStage::Demux
            {
                StreamErrorStage::Demux
            } else {
                StreamErrorStage::Decode
            };
            Some(ActiveStreamFailure {
                source: "audio+video",
                stage,
                position,
                message: format!("audio: {}; video: {}", audio.message, video.message),
            })
        }
        (Some(audio), None) => Some(ActiveStreamFailure {
            source: "audio",
            stage: audio.stage,
            position,
            message: audio.message,
        }),
        (None, Some(video)) => Some(ActiveStreamFailure {
            source: "video",
            stage: video.stage,
            position,
            message: video.message,
        }),
        (None, None) => None,
    }
}

/// 分離 DASH の映像/音声シークを `std::thread::scope` で並列実行する。
pub(super) fn seek_split_streams_in_parallel<V, A, RV, RA>(
    video_seek: V,
    audio_seek: A,
) -> (Option<RV>, Option<RA>)
where
    V: FnOnce() -> RV + Send,
    A: FnOnce() -> RA + Send,
    RV: Send,
    RA: Send,
{
    std::thread::scope(|scope| {
        let video_task = scope.spawn(video_seek);
        let audio_task = scope.spawn(audio_seek);
        let video_result = video_task.join().ok().or_else(|| {
            tracing::error!("映像シークスレッドが異常終了しました");
            None
        });
        let audio_result = audio_task.join().ok().or_else(|| {
            tracing::error!("音声シークスレッドが異常終了しました");
            None
        });
        (video_result, audio_result)
    })
}

pub(super) fn record_split_seek_outcome(
    video_ok: bool,
    audio_ok: bool,
    on_video_panic: impl FnOnce(&'static str),
    on_audio_panic: impl FnOnce(&'static str),
) {
    if !video_ok {
        on_video_panic("映像シークスレッドが異常終了しました");
    }
    if !audio_ok {
        on_audio_panic("音声シークスレッドが異常終了しました");
    }
}

pub(super) fn position_notifier_active(paused: bool, loaded: bool) -> bool {
    !paused && loaded
}

/// コマ送りの目標時刻を算出する。
/// 画面へ提示済みのフレーム PTS（内挿ペーシングで確定音声位置より先行した場合を含む）が
/// 有効範囲にあれば、前進・後退とも表示中フレームを起点に ±1 フレームだけ進める。
pub(super) fn compute_frame_step_target(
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

/// 逆コマ送り後のフレームキャッシュ維持可否を判定し、失敗・世代不一致・再生復帰時は即ロールバックする。
pub(super) fn should_rollback_frame_cache(
    seek_failed: bool,
    expected_generation: u64,
    current_generation: u64,
    current_pause: bool,
) -> bool {
    seek_failed || current_generation != expected_generation || !current_pause
}

fn commit_split_dash_live_jumps(
    v_prepared: crate::demux::PreparedLiveJump,
    a_prepared: crate::demux::PreparedLiveJump,
) -> (Result<u64, YtbError>, Result<u64, YtbError>) {
    std::thread::scope(|scope| {
        let vc = scope.spawn(|| v_prepared.commit());
        let ac = scope.spawn(|| a_prepared.commit());
        (
            vc.join().unwrap_or_else(|_| {
                Err(YtbError::Ffmpeg(
                    "映像ライブ復帰確定スレッドが異常終了しました".into(),
                ))
            }),
            ac.join().unwrap_or_else(|_| {
                Err(YtbError::Ffmpeg(
                    "音声ライブ復帰確定スレッドが異常終了しました".into(),
                ))
            }),
        )
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use super::{record_split_seek_outcome, seek_split_streams_in_parallel};

    #[test]
    fn split_dash_seek_runs_video_and_audio_in_parallel() {
        // Barrier(2) は映像/音声シークが同時に進行しないと解放されないため、並列実行を検証できる。
        let barrier = Arc::new(Barrier::new(2));
        let b_video = Arc::clone(&barrier);
        let b_audio = Arc::clone(&barrier);
        let started = Instant::now();
        let (video_done, audio_done) = seek_split_streams_in_parallel(
            move || {
                b_video.wait();
                std::thread::sleep(Duration::from_millis(40));
                "video"
            },
            move || {
                b_audio.wait();
                std::thread::sleep(Duration::from_millis(40));
                "audio"
            },
        );
        assert_eq!((video_done, audio_done), (Some("video"), Some("audio")));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "分離 DASH シークが直列化または異常遅延していないこと"
        );
    }

    /// SEEK-PANIC-01: 分離 DASH 並列シークで片側がパニックした際にエラー記録コールバックが発火すること。
    #[test]
    fn split_dash_seek_reports_panic_for_failed_stream_only() {
        let (video_ok, audio_ok) =
            seek_split_streams_in_parallel(|| panic!("intentional video seek panic"), || "audio");
        assert!(video_ok.is_none());
        assert_eq!(audio_ok, Some("audio"));

        let mut video_error = None;
        let mut audio_error = None;
        record_split_seek_outcome(
            video_ok.is_some(),
            audio_ok.is_some(),
            |msg| video_error = Some(msg),
            |msg| audio_error = Some(msg),
        );
        assert!(video_error.is_some());
        assert!(audio_error.is_none());
    }
}
