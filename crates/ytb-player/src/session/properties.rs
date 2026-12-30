use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;

use crate::hdr::{HdrTransfer, ToneMapping, YuvColorSpace};
use crate::model::HwDecodeMode;
use crate::protocol::{property_change_event, CommandResponse};
use crate::subtitle::SubtitleTrack;
use crate::window::{parse_geometry, WindowPropertyValue};
use crate::ytdl::YtdlDiagnostic;

use super::{
    fallback_position, outcome, paused_for_cache, take_changed_time_pos_locked, CommandOutcome,
    PlayerSession, SessionCore, SessionEvent, SidSelection,
};

macro_rules! define_observable_properties {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        /// `observe_property` / `get_property` で扱う観測可能プロパティの単一定義テーブル。
        ///
        /// バリアントと IPC 名を 1 箇所で定義して `ALL`・`as_str`・`from_name` を一括生成し、
        /// `read_value` の網羅 `match` と合わせて登録漏れ・重複名・値取得漏れをコンパイル時に防ぐ。
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum ObservableProperty {
            $($variant,)+
        }

        impl ObservableProperty {
            /// 全観測可能プロパティの一覧。
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// IPC プロトコル上のプロパティ名を返す。
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }

            /// IPC プロトコル上のプロパティ名から列挙子へ変換する。
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

define_observable_properties! {
    MpvVersion => "mpv-version",
    TimePos => "time-pos",
    Duration => "duration",
    Pause => "pause",
    Volume => "volume",
    Mute => "mute",
    EofReached => "eof-reached",
    AudioDevice => "audio-device",
    Speed => "speed",
    PausedForCache => "paused-for-cache",
    MediaTitle => "media-title",
    VideoParams => "video-params",
    VideoOutParams => "video-out-params",
    VideoCodec => "video-codec",
    TrackList => "track-list",
    Sid => "sid",
    YtdlFormat => "ytdl-format",
    AbLoopA => "ab-loop-a",
    AbLoopB => "ab-loop-b",
    Fullscreen => "fullscreen",
    WindowMaximized => "window-maximized",
    WindowId => "window-id",
    Geometry => "geometry",
    Ontop => "ontop",
    Border => "border",
    ToneMapping => "tone-mapping",
    HdrComputePeak => "hdr-compute-peak",
    Hwdec => "hwdec",
    FrameDropCount => "frame-drop-count",
    IsLive => "is-live",
}

impl ObservableProperty {
    /// セッションの現在状態からこのプロパティの値を読み出す。
    pub fn read_value(self, session: &PlayerSession) -> Option<Value> {
        let core = crate::sync::lock_or_recover(&session.core);
        match self {
            Self::MpvVersion => Some(Value::String(format!(
                "ytb-player {}",
                crate::engine_version()
            ))),
            Self::TimePos => core
                .playback
                .as_ref()
                .map(|playback| serde_json::json!(playback.position_seconds()))
                .or_else(|| {
                    core.video
                        .as_ref()
                        .map(|_| serde_json::json!(fallback_position(&core)))
                }),
            Self::Duration => core.duration.map(serde_json::Value::from),
            Self::IsLive => Some(Value::Bool(core.is_live)),
            Self::Pause => Some(Value::Bool(core.pause)),
            Self::Volume => Some(serde_json::json!(core.volume)),
            Self::Mute => Some(Value::Bool(core.mute)),
            Self::EofReached => Some(Value::Bool(core.eof_reached)),
            Self::AudioDevice => Some(Value::String(core.audio_device.clone())),
            Self::Speed => Some(serde_json::json!(core.speed)),
            Self::PausedForCache => Some(Value::Bool(paused_for_cache(&core))),
            Self::MediaTitle => core
                .title
                .as_ref()
                .map(|title| Value::String(title.clone())),
            Self::YtdlFormat => Some(Value::String(core.ytdl_format.clone())),
            Self::AbLoopA => Some(match core.ab_loop_a {
                Some(value) => serde_json::json!(value),
                None => Value::String("no".to_string()),
            }),
            Self::AbLoopB => Some(match core.ab_loop_b {
                Some(value) => serde_json::json!(value),
                None => Value::String("no".to_string()),
            }),
            Self::TrackList => Some(track_list_json(&core)),
            Self::Sid => Some(sid_json(core.sid)),
            Self::Fullscreen => Some(Value::Bool(
                session.window_link.window_control_state().fullscreen,
            )),
            Self::WindowMaximized => Some(Value::Bool(
                session.window_link.window_control_state().maximized,
            )),
            Self::WindowId => session.window_link.window_id().map(serde_json::Value::from),
            Self::Geometry => Some(Value::String(
                session
                    .window_link
                    .window_control_state()
                    .geometry
                    .unwrap_or_default(),
            )),
            Self::Ontop => Some(Value::Bool(
                session.window_link.window_control_state().ontop,
            )),
            Self::Border => Some(Value::Bool(
                session.window_link.window_control_state().border,
            )),
            Self::ToneMapping => Some(Value::String(core.tone_mapping.as_mpv_name().to_string())),
            Self::HdrComputePeak => Some(Value::Bool(core.hdr_compute_peak)),
            Self::Hwdec => Some(Value::String(core.hwdec.as_mpv_name().to_string())),
            Self::FrameDropCount => core
                .video
                .as_ref()
                .map(|video| serde_json::json!(video.shared().dropped_frames())),
            Self::VideoCodec => core.video.as_ref().and_then(|video| {
                let codec = video.shared().codec_name();
                (!codec.is_empty()).then(|| Value::String(codec.to_string()))
            }),
            Self::VideoParams | Self::VideoOutParams => core.video.as_ref().map(|video| {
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
        }
    }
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

impl PlayerSession {
    pub(super) fn property_value(&self, property: &str) -> Option<Value> {
        ObservableProperty::from_name(property).and_then(|property| property.read_value(self))
    }

    pub(super) fn observe_property(
        &self,
        client_id: u64,
        id: u64,
        property: &str,
        request_id: Option<u64>,
    ) -> CommandOutcome {
        let Some(observable) = ObservableProperty::from_name(property) else {
            return outcome(CommandResponse::property_unavailable(request_id));
        };
        {
            let mut core = crate::sync::lock_or_recover(&self.core);
            let entries = core.observers.entry(client_id).or_default();
            entries.retain(|(existing_id, _)| *existing_id != id);
            entries.push((id, observable));
        }
        let mut events = Vec::new();
        if let Some(value) = observable.read_value(self) {
            events.push(SessionEvent::Targeted {
                client_id,
                value: property_change_event(id, observable.as_str(), value),
            });
        }
        CommandOutcome {
            response: CommandResponse::success(None, request_id),
            events,
            shutdown: false,
        }
    }

    pub(super) fn unobserve_property(
        &self,
        client_id: u64,
        id: u64,
        request_id: Option<u64>,
    ) -> CommandOutcome {
        if let Some(entries) = crate::sync::lock_or_recover(&self.core)
            .observers
            .get_mut(&client_id)
        {
            entries.retain(|(existing_id, _)| *existing_id != id);
        }
        outcome(CommandResponse::success(None, request_id))
    }

    pub(super) fn request_log_messages(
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
        let mut core = crate::sync::lock_or_recover(&self.core);
        if matches!(level, "no" | "silent") {
            core.log_levels.remove(&client_id);
        } else {
            core.log_levels.insert(client_id, level.to_string());
        }
        outcome(CommandResponse::success(None, request_id))
    }

    pub(super) fn ytdl_log_events(&self, diagnostics: &[YtdlDiagnostic]) -> Vec<SessionEvent> {
        if diagnostics.is_empty() {
            return Vec::new();
        }
        let subscriptions = crate::sync::lock_or_recover(&self.core).log_levels.clone();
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

    pub(super) fn emit_ytdl_log_messages(&self, diagnostics: &[YtdlDiagnostic]) {
        let events = self.ytdl_log_events(diagnostics);
        self.emit_events(events);
    }

    /// 再生途中エラー診断行を `prefix: "ytb_player"`, `level: "error"` の `log-message` イベントへ変換する。
    pub(super) fn runtime_error_log_events(&self, lines: &[String]) -> Vec<SessionEvent> {
        if lines.is_empty() {
            return Vec::new();
        }
        let subscriptions = crate::sync::lock_or_recover(&self.core).log_levels.clone();
        let Some(error_rank) = log_level_rank("error") else {
            return Vec::new();
        };
        let mut events = Vec::new();
        for (client_id, minimum_level) in subscriptions {
            let Some(minimum_rank) = log_level_rank(&minimum_level) else {
                continue;
            };
            if error_rank > minimum_rank {
                continue;
            }
            for line in lines {
                let text = if line.ends_with('\n') {
                    line.clone()
                } else {
                    format!("{line}\n")
                };
                events.push(SessionEvent::Targeted {
                    client_id,
                    value: serde_json::json!({
                        "event": "log-message",
                        "prefix": "ytb_player",
                        "level": "error",
                        "text": text,
                    }),
                });
            }
        }
        events
    }

    pub(super) fn set_property(
        self: &Arc<Self>,
        property: &str,
        value: Value,
        request_id: Option<u64>,
    ) -> CommandOutcome {
        let Some(observable) = ObservableProperty::from_name(property) else {
            return outcome(CommandResponse::property_unavailable(request_id));
        };
        let mut transitioned_to_paused = false;
        let mut captured_notify_value: Option<Value> = None;
        let mut pause_cache_update: Option<Value> = None;
        let mut pause_time_pos_update: Option<f64> = None;
        let mut pause_cache_edge_changed = false;
        let mut synced_snapshot_locked = false;
        let valid =
            match observable {
                ObservableProperty::Pause => value.as_bool().map(|pause| {
                    let mut core = crate::sync::lock_or_recover(&self.core);
                    let became_paused = pause && !core.pause;
                    if became_paused {
                        core.fallback_base = fallback_position(&core);
                    }
                    if !pause && core.pause {
                        core.fallback_started = Instant::now();
                    }
                    if pause != core.pause {
                        if let Some(progress) = core.stream_retry_recovery.as_mut() {
                            progress.pause_tracking();
                        }
                    }
                    core.pause = pause;
                    core.last_time_pos_emitted_at = None;
                    transitioned_to_paused = became_paused;
                    if !pause {
                        core.frame_step_wheel_accum = 0.0;
                        if let Some(video) = core.video.as_ref() {
                            let video_shared = video.shared();
                            video_shared.set_frame_cache_enabled(false);
                            video_shared.clear_frame_cache();
                        }
                    }
                    self.window_link.set_paused_no_wake(pause);
                    if let Some(playback) = &core.playback {
                        playback.set_paused(pause);
                    }
                    let cache_paused = paused_for_cache(&core);
                    pause_cache_edge_changed = self
                        .window_link
                        .set_session_paused_for_cache_no_wake(cache_paused);
                    if cache_paused != core.paused_for_cache {
                        core.paused_for_cache = cache_paused;
                        pause_cache_update = Some(Value::Bool(cache_paused));
                    }
                    if transitioned_to_paused {
                        pause_time_pos_update = take_changed_time_pos_locked(&mut core);
                    }
                    self.sync_window_overlay_snapshot_locked(&core);
                    synced_snapshot_locked = true;
                    captured_notify_value = Some(Value::Bool(core.pause));
                }),
                ObservableProperty::Volume => value
                    .as_f64()
                    .filter(|volume| volume.is_finite())
                    .map(|volume| {
                        let clamped = volume.clamp(0.0, crate::model::MAX_VOLUME_PERCENT);
                        let mut core = crate::sync::lock_or_recover(&self.core);
                        core.volume = clamped;
                        if let Some(playback) = &core.playback {
                            playback.set_volume(clamped);
                        }
                        self.sync_window_overlay_snapshot_locked(&core);
                        synced_snapshot_locked = true;
                        captured_notify_value = Some(serde_json::json!(core.volume));
                    }),
                ObservableProperty::Mute => parse_mpv_bool(&value).map(|mute| {
                    let mut core = crate::sync::lock_or_recover(&self.core);
                    core.mute = mute;
                    if let Some(playback) = &core.playback {
                        playback.set_muted(mute);
                    }
                    self.sync_window_overlay_snapshot_locked(&core);
                    synced_snapshot_locked = true;
                    captured_notify_value = Some(Value::Bool(core.mute));
                }),
                ObservableProperty::AudioDevice => value
                    .as_str()
                    .filter(|device| !device.is_empty())
                    .and_then(|device| self.switch_audio_device(device).then_some(())),
                ObservableProperty::YtdlFormat => value.as_str().map(|format| {
                    crate::sync::lock_or_recover(&self.core).ytdl_format = format.to_string();
                }),
                ObservableProperty::Speed => value
                    .as_f64()
                    .filter(|speed| speed.is_finite() && *speed > 0.0)
                    .map(|speed| {
                        let clamped = speed.clamp(0.1, 16.0);
                        let mut core = crate::sync::lock_or_recover(&self.core);
                        core.fallback_base = fallback_position(&core);
                        core.fallback_started = Instant::now();
                        core.speed = clamped;
                        self.window_link.set_speed_no_wake(clamped);
                        if let Some(playback) = &core.playback {
                            playback.set_speed(clamped);
                        }
                        self.sync_window_overlay_snapshot_locked(&core);
                        synced_snapshot_locked = true;
                        captured_notify_value = Some(serde_json::json!(core.speed));
                    }),
                ObservableProperty::AbLoopA => {
                    self.set_ab_loop_value(value.clone(), true).then_some(())
                }
                ObservableProperty::AbLoopB => {
                    self.set_ab_loop_value(value.clone(), false).then_some(())
                }
                ObservableProperty::Sid => self.set_sid_value(value.clone()).then_some(()),
                ObservableProperty::Fullscreen => value.as_bool().map(|fullscreen| {
                    self.window_link.set_fullscreen(fullscreen);
                }),
                ObservableProperty::WindowMaximized => value.as_bool().map(|maximized| {
                    self.window_link.set_maximized(maximized);
                }),
                ObservableProperty::Ontop => value.as_bool().map(|ontop| {
                    self.window_link.set_ontop(ontop);
                }),
                ObservableProperty::Border => value.as_bool().map(|border| {
                    self.window_link.set_border(border);
                }),
                ObservableProperty::Geometry => value
                    .as_str()
                    .filter(|geometry| parse_geometry(geometry).is_ok())
                    .map(|geometry| {
                        self.window_link
                            .set_geometry((!geometry.is_empty()).then(|| geometry.to_string()));
                    }),
                ObservableProperty::ToneMapping => {
                    value
                        .as_str()
                        .and_then(ToneMapping::parse)
                        .map(|tone_mapping| {
                            let mut core = crate::sync::lock_or_recover(&self.core);
                            core.tone_mapping = tone_mapping;
                            let hdr_compute_peak = core.hdr_compute_peak;
                            self.window_link
                                .set_hdr_options_no_wake(tone_mapping, hdr_compute_peak);
                            if let Some(video) = core.video.as_ref() {
                                video.shared().set_hdr_compute_peak(hdr_compute_peak);
                            }
                            self.sync_window_overlay_snapshot_locked(&core);
                            synced_snapshot_locked = true;
                            captured_notify_value =
                                Some(Value::String(core.tone_mapping.as_mpv_name().to_string()));
                        })
                }
                ObservableProperty::HdrComputePeak => value.as_bool().map(|hdr_compute_peak| {
                    let mut core = crate::sync::lock_or_recover(&self.core);
                    core.hdr_compute_peak = hdr_compute_peak;
                    let tone_mapping = core.tone_mapping;
                    self.window_link
                        .set_hdr_options_no_wake(tone_mapping, hdr_compute_peak);
                    if let Some(video) = core.video.as_ref() {
                        video.shared().set_hdr_compute_peak(hdr_compute_peak);
                    }
                    self.sync_window_overlay_snapshot_locked(&core);
                    synced_snapshot_locked = true;
                    captured_notify_value = Some(Value::Bool(core.hdr_compute_peak));
                }),
                ObservableProperty::Hwdec => {
                    value.as_str().and_then(HwDecodeMode::parse).map(|hwdec| {
                        crate::sync::lock_or_recover(&self.core).hwdec = hwdec;
                    })
                }
                _ => None,
            };
        if valid.is_none() {
            return outcome(CommandResponse::invalid_parameter(request_id));
        }
        // 通知値はロック内で採取済みのクランプ・正規化後の実状態を使い、全ロック解放後に通知する。
        if !synced_snapshot_locked {
            self.sync_window_overlay_snapshot();
        }
        if pause_cache_edge_changed {
            self.window_link.notify_window_state_change();
        }
        self.notify_state_change();
        self.window_link.wake();
        let notify_value = captured_notify_value
            .or_else(|| observable.read_value(self))
            .unwrap_or(value);
        let mut events = self.observer_events(observable, notify_value);
        if observable == ObservableProperty::Pause {
            if let Some(position) = pause_time_pos_update {
                events.extend(
                    self.observer_events(ObservableProperty::TimePos, serde_json::json!(position)),
                );
            }
            if let Some(value) = pause_cache_update {
                events.extend(self.observer_events(ObservableProperty::PausedForCache, value));
            }
        }
        if observable == ObservableProperty::Sid {
            if let Some(track_list) = ObservableProperty::TrackList.read_value(self) {
                events.extend(self.observer_events(ObservableProperty::TrackList, track_list));
            }
        }
        CommandOutcome {
            response: CommandResponse::success(None, request_id),
            events,
            shutdown: false,
        }
    }

    pub(super) fn set_sid_value(&self, value: Value) -> bool {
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
        let mut core = crate::sync::lock_or_recover(&self.core);
        if let SidSelection::Track(id) = selection {
            let Some(track) = core.subtitles.iter().find(|track| track.id == id) else {
                return false;
            };
            track.reset_failed();
        }
        core.sid = selection;
        true
    }

    pub(super) fn set_ab_loop_value(&self, value: Value, is_a: bool) -> bool {
        let mut core = crate::sync::lock_or_recover(&self.core);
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

    pub(super) fn observer_events(
        &self,
        property: ObservableProperty,
        value: Value,
    ) -> Vec<SessionEvent> {
        let core = crate::sync::lock_or_recover(&self.core);
        let mut events = Vec::new();
        for (client_id, registrations) in &core.observers {
            for (id, registered_property) in registrations {
                if *registered_property == property {
                    events.push(SessionEvent::Targeted {
                        client_id: *client_id,
                        value: property_change_event(*id, property.as_str(), value.clone()),
                    });
                }
            }
        }
        events
    }

    pub(super) fn emit_window_notifications(&self) {
        let notifications = self.window_link.drain_window_notifications();
        if notifications.is_empty() {
            return;
        }
        let mut events = Vec::new();
        for (property, value) in notifications {
            let Some(observable) = ObservableProperty::from_name(property) else {
                debug_assert!(false, "unknown window notification property: {property}");
                continue;
            };
            let state = self.window_link.window_control_state();
            let current = match (observable, value) {
                (ObservableProperty::Fullscreen, WindowPropertyValue::Bool(value)) => {
                    value == state.fullscreen
                }
                (ObservableProperty::WindowMaximized, WindowPropertyValue::Bool(value)) => {
                    value == state.maximized
                }
                (ObservableProperty::Ontop, WindowPropertyValue::Bool(value)) => {
                    value == state.ontop
                }
                (ObservableProperty::WindowId, WindowPropertyValue::U64(value)) => {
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
            events.extend(self.observer_events(observable, value));
        }
        self.emit_events(events);
    }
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

pub(super) fn selected_subtitle_lines(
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

fn parse_mpv_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) if text == "yes" => Some(true),
        Value::String(text) if text == "no" => Some(false),
        _ => None,
    }
}

pub(super) fn sid_json(selection: SidSelection) -> Value {
    match selection {
        SidSelection::Auto => Value::String("auto".to_string()),
        SidSelection::No => Value::String("no".to_string()),
        SidSelection::Track(id) => serde_json::json!(id),
    }
}

pub(super) fn track_list_json(core: &SessionCore) -> Value {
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

pub(super) fn log_level_rank(level: &str) -> Option<u8> {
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
