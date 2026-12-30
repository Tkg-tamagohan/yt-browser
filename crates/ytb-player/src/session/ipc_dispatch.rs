use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use crate::model::{
    OverlayLang, OverlayLoopMode, OverlayQualityOption, OverlaySponsorSegment, StreamManifest,
    StreamSource, SubtitleStream,
};
use crate::protocol::{CommandRequest, CommandResponse};
use crate::window::WindowSmtcPatch;
use crate::ytdl::{redact_manifest_error_text, validate_stream_manifest_security, YtdlDiagnostic};

use super::media_load::should_resolve_with_ytdl;
use super::{outcome, CommandOutcome, PlayerSession};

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
    is_live: Option<bool>,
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

pub(super) fn manifest_failure_diagnostics(error: &str) -> Vec<YtdlDiagnostic> {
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

pub(super) fn parse_ipc_stream_manifest(value: &Value) -> Result<StreamManifest, String> {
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
    let duration_seconds = parsed.duration_seconds.unwrap_or(0.0);
    let is_live = parsed.is_live.unwrap_or(duration_seconds <= 0.0);
    let manifest = StreamManifest {
        original_url: validated_source_url.unwrap_or_else(|| parsed.video.url.clone()),
        title: parsed.title,
        duration_seconds,
        is_live,
        raw_is_live: parsed.is_live,
        raw_live_status: None,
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

impl PlayerSession {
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
            "jump-to-live" => self.jump_to_live(request_id),
            "set-smtc-meta" => self.handle_set_smtc_meta(&request.command, request_id),
            "set-overlay-meta" => self.handle_set_overlay_meta(&request.command, request_id),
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
                crate::sync::lock_or_recover(&self.core)
                    .ytdl_raw_options
                    .push(value.to_string());
                outcome(CommandResponse::success(None, request_id))
            }
            "set" => {
                let Some(value) = command.get(3).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                let mut core = crate::sync::lock_or_recover(&self.core);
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
                crate::sync::lock_or_recover(&self.core)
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
        let (_had_file, generation) = self.stop_current_playback_for_load_and_start(url, false);
        let resume_paused = crate::sync::lock_or_recover(&self.core).pause;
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
        // load-manifest は replace だけを受け付けるため、前動画の字幕選択を残さない。
        let (_had_file, generation) =
            self.stop_current_playback_for_load_and_start("load-manifest", true);
        let manifest = match parse_ipc_stream_manifest(manifest_value) {
            Ok(manifest) => manifest,
            Err(error) => {
                let diagnostics = manifest_failure_diagnostics(&error);
                self.fail_load(generation, error, diagnostics);
                return outcome(CommandResponse::invalid_parameter(request_id));
            }
        };
        if should_resolve_with_ytdl(&manifest.original_url, self.ytdl_options.enabled) {
            let mut core = crate::sync::lock_or_recover(&self.core);
            if core.generation == generation {
                core.source_url = Some(manifest.original_url.clone());
            }
        }
        let resume_paused = crate::sync::lock_or_recover(&self.core).pause;
        self.spawn_manifest_load(generation, manifest, start, resume_paused);
        outcome(CommandResponse::success(None, request_id))
    }

    fn handle_set_smtc_meta(&self, command: &[Value], request_id: Option<u64>) -> CommandOutcome {
        let Some(patch) = parse_set_smtc_meta(command) else {
            return outcome(CommandResponse::invalid_parameter(request_id));
        };
        self.window_link.update_smtc_state(patch);
        outcome(CommandResponse::success(None, request_id))
    }

    fn handle_set_overlay_meta(
        &self,
        command: &[Value],
        request_id: Option<u64>,
    ) -> CommandOutcome {
        let Some(patch) = parse_set_overlay_meta(command) else {
            return outcome(CommandResponse::invalid_parameter(request_id));
        };
        if !patch.is_empty() {
            self.window_link
                .update_overlay_snapshot_state_changed(|snap| {
                    if let Some(lang) = patch.lang {
                        snap.lang = lang;
                    }
                    if let Some(opts) = patch.quality_options {
                        // 実変化があるときだけ rev を進め、他フィールド更新で開いている
                        // Quality サブメニューの正当なクリックが stale 扱いになるのを防ぐ。
                        if snap.quality_options != opts {
                            snap.quality_options = opts;
                            snap.quality_options_rev = snap.quality_options_rev.wrapping_add(1);
                        }
                    }
                    if let Some(loop_mode) = patch.loop_mode {
                        snap.loop_mode = loop_mode;
                    }
                    if let Some(can_bookmark) = patch.can_bookmark {
                        snap.can_bookmark = can_bookmark;
                    }
                    if let Some(sponsor_segments) = patch.sponsor_segments {
                        snap.sponsor_segments = sponsor_segments;
                    }
                    if let Some(can_chat_popout) = patch.can_chat_popout {
                        snap.can_chat_popout = can_chat_popout;
                    }
                });
        }
        outcome(CommandResponse::success(None, request_id))
    }
}

const MAX_OVERLAY_QUALITY_OPTIONS: usize = 64;
const MAX_OVERLAY_QUALITY_FORMAT_LEN: usize = 16 * 1024;
const MAX_OVERLAY_QUALITY_LABEL_LEN: usize = 256;
const MAX_OVERLAY_SPONSOR_SEGMENTS: usize = 256;
const MAX_OVERLAY_SPONSOR_LABEL_LEN: usize = 256;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct OverlayMetaPatch {
    pub(super) lang: Option<OverlayLang>,
    pub(super) quality_options: Option<Vec<OverlayQualityOption>>,
    pub(super) loop_mode: Option<OverlayLoopMode>,
    pub(super) can_bookmark: Option<bool>,
    pub(super) sponsor_segments: Option<Vec<OverlaySponsorSegment>>,
    pub(super) can_chat_popout: Option<bool>,
}

impl OverlayMetaPatch {
    fn is_empty(&self) -> bool {
        self.lang.is_none()
            && self.quality_options.is_none()
            && self.loop_mode.is_none()
            && self.can_bookmark.is_none()
            && self.sponsor_segments.is_none()
            && self.can_chat_popout.is_none()
    }
}

fn parse_overlay_sponsor_segments(value: &Value) -> Option<Vec<OverlaySponsorSegment>> {
    let items = value.as_array()?;
    if items.len() > MAX_OVERLAY_SPONSOR_SEGMENTS {
        return None;
    }
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object()?;
        let start = obj.get("start")?.as_f64()?;
        let end = obj.get("end")?.as_f64()?;
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
            return None;
        }
        let color_u64 = obj.get("color_rgb")?.as_u64()?;
        if color_u64 > 0x00FF_FFFF {
            return None;
        }
        let raw_label = obj.get("label")?.as_str()?;
        let label = raw_label.trim();
        if label.is_empty()
            || label.len() > MAX_OVERLAY_SPONSOR_LABEL_LEN
            || raw_label.chars().any(char::is_control)
        {
            return None;
        }
        parsed.push(OverlaySponsorSegment {
            start: if start == 0.0 { 0.0 } else { start },
            end,
            color_rgb: color_u64 as u32,
            label: label.to_string(),
        });
    }
    Some(parsed)
}

fn parse_overlay_quality_options(value: &Value) -> Option<Vec<OverlayQualityOption>> {
    let items = value.as_array()?;
    if items.len() > MAX_OVERLAY_QUALITY_OPTIONS {
        return None;
    }
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object()?;
        let raw_format = obj.get("format")?.as_str()?;
        let format = raw_format.trim();
        if format.is_empty()
            || format.len() > MAX_OVERLAY_QUALITY_FORMAT_LEN
            || raw_format.chars().any(char::is_control)
        {
            return None;
        }
        let raw_label = obj.get("label")?.as_str()?;
        let label = raw_label.trim();
        if label.is_empty()
            || label.len() > MAX_OVERLAY_QUALITY_LABEL_LEN
            || raw_label.chars().any(char::is_control)
        {
            return None;
        }
        let selected = obj.get("selected")?.as_bool()?;
        parsed.push(OverlayQualityOption {
            format: format.to_string(),
            label: label.to_string(),
            selected,
        });
    }
    Some(parsed)
}

pub(super) fn parse_set_overlay_meta(command: &[Value]) -> Option<OverlayMetaPatch> {
    if command.len() != 2 {
        return None;
    }
    let payload = command.get(1)?.as_object()?;
    let mut patch = OverlayMetaPatch::default();
    if let Some(value) = payload.get("lang") {
        let lang = value.as_str().and_then(OverlayLang::parse)?;
        patch.lang = Some(lang);
    }
    if let Some(value) = payload.get("quality_options") {
        patch.quality_options = Some(parse_overlay_quality_options(value)?);
    }
    if let Some(value) = payload.get("loop_mode") {
        let loop_mode = value.as_str().and_then(OverlayLoopMode::parse)?;
        patch.loop_mode = Some(loop_mode);
    }
    if let Some(value) = payload.get("can_bookmark") {
        patch.can_bookmark = Some(value.as_bool()?);
    }
    if let Some(value) = payload.get("sponsor_segments") {
        patch.sponsor_segments = Some(parse_overlay_sponsor_segments(value)?);
    }
    if let Some(value) = payload.get("can_chat_popout") {
        patch.can_chat_popout = Some(value.as_bool()?);
    }
    Some(patch)
}

fn normalize_optional_smtc_text(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn parse_optional_smtc_string_field(value: &Value) -> Option<Option<String>> {
    match value {
        Value::String(text) => Some(normalize_optional_smtc_text(text)),
        Value::Null => Some(None),
        _ => None,
    }
}

pub(super) fn parse_set_smtc_meta(command: &[Value]) -> Option<WindowSmtcPatch> {
    if command.len() != 2 {
        return None;
    }
    let payload = command.get(1)?.as_object()?;
    let mut patch = WindowSmtcPatch::default();
    if let Some(value) = payload.get("title") {
        patch.title = Some(parse_optional_smtc_string_field(value)?);
    }
    if let Some(value) = payload.get("artist") {
        patch.artist = Some(parse_optional_smtc_string_field(value)?);
    }
    if let Some(value) = payload.get("can_next") {
        patch.can_next = Some(value.as_bool()?);
    }
    if let Some(value) = payload.get("can_previous") {
        patch.can_previous = Some(value.as_bool()?);
    }
    if let Some(value) = payload.get("enabled") {
        patch.enabled = Some(value.as_bool()?);
    }
    Some(patch)
}

#[cfg(test)]
mod tests {
    use super::{parse_ipc_stream_manifest, parse_set_smtc_meta};
    use crate::window::WindowSmtcPatch;
    use serde_json::json;

    #[test]
    fn parse_ipc_stream_manifest_propagates_is_live_with_duration_fallback() {
        let explicit_live = json!({
            "video": { "url": "https://manifest.example/live.m3u8" },
            "duration_seconds": 7200.0,
            "is_live": true,
            "title": "Live with DVR"
        });
        let parsed = parse_ipc_stream_manifest(&explicit_live).expect("valid live manifest");
        assert!(parsed.is_live);

        let explicit_vod = json!({
            "video": { "url": "https://video.example/vod.mp4" },
            "duration_seconds": 0.0,
            "is_live": false,
            "title": "VOD"
        });
        let parsed = parse_ipc_stream_manifest(&explicit_vod).expect("valid vod manifest");
        assert!(!parsed.is_live);

        let omitted_zero = json!({
            "video": { "url": "https://manifest.example/live2.m3u8" },
            "duration_seconds": 0.0,
            "title": "Legacy Live"
        });
        let parsed = parse_ipc_stream_manifest(&omitted_zero).expect("valid legacy live manifest");
        assert!(parsed.is_live);

        let omitted_positive = json!({
            "video": { "url": "https://video.example/vod2.mp4" },
            "duration_seconds": 120.0,
            "title": "Legacy VOD"
        });
        let parsed =
            parse_ipc_stream_manifest(&omitted_positive).expect("valid legacy vod manifest");
        assert!(!parsed.is_live);
    }

    #[test]
    fn parse_set_smtc_meta_supports_partial_updates_and_rejects_invalid_types() {
        let full = parse_set_smtc_meta(&[
            json!("set-smtc-meta"),
            json!({
                "title": "  Video Title  ",
                "artist": "Channel Name",
                "can_next": true,
                "can_previous": false,
                "enabled": true,
            }),
        ])
        .expect("full payload should parse");
        assert_eq!(
            full,
            WindowSmtcPatch {
                title: Some(Some("Video Title".to_string())),
                artist: Some(Some("Channel Name".to_string())),
                can_next: Some(true),
                can_previous: Some(false),
                enabled: Some(true),
            }
        );

        // 部分更新と null / 空文字クリア。
        let partial = parse_set_smtc_meta(&[
            json!("set-smtc-meta"),
            json!({
                "title": null,
                "artist": "   ",
                "can_previous": true,
            }),
        ])
        .expect("partial payload should parse");
        assert_eq!(
            partial,
            WindowSmtcPatch {
                title: Some(None),
                artist: Some(None),
                can_next: None,
                can_previous: Some(true),
                enabled: None,
            }
        );

        // 引数数不正・非オブジェクト・型不正は拒否されること。
        for invalid in [
            vec![json!("set-smtc-meta")],
            vec![json!("set-smtc-meta"), json!({}), json!("extra")],
            vec![json!("set-smtc-meta"), json!("not-object")],
            vec![json!("set-smtc-meta"), json!({ "title": 123 })],
            vec![json!("set-smtc-meta"), json!({ "artist": false })],
            vec![json!("set-smtc-meta"), json!({ "can_next": "yes" })],
            vec![json!("set-smtc-meta"), json!({ "can_previous": 1 })],
            vec![json!("set-smtc-meta"), json!({ "enabled": "no" })],
        ] {
            assert!(
                parse_set_smtc_meta(&invalid).is_none(),
                "invalid command should be rejected: {invalid:?}"
            );
        }
    }

    /// OVM-IPC-01: `set-overlay-meta` が既知キーを厳格検証し、未知キーを無視することを検証する。
    #[test]
    fn ovm_ipc_01_parse_set_overlay_meta_accepts_known_ignores_unknown_and_rejects_invalid() {
        use super::{parse_set_overlay_meta, OverlayMetaPatch, MAX_OVERLAY_QUALITY_OPTIONS};
        use crate::model::{OverlayLang, OverlayLoopMode, OverlayQualityOption};

        assert_eq!(
            parse_set_overlay_meta(&[json!("set-overlay-meta"), json!({ "lang": "ja" })]),
            Some(OverlayMetaPatch {
                lang: Some(OverlayLang::Ja),
                ..OverlayMetaPatch::default()
            })
        );
        assert_eq!(
            parse_set_overlay_meta(&[
                json!("set-overlay-meta"),
                json!({
                    "lang": " EN ",
                    "quality_options": [
                        { "format": " bv*+ba/b ", "label": " Best ", "selected": true, "extra": 1 },
                        { "format": "bv*[height<=1080]+ba", "label": "1080p", "selected": false },
                    ],
                    "loop_mode": " ONE ",
                    "can_bookmark": true,
                    "future_key": [1, 2, 3],
                })
            ]),
            Some(OverlayMetaPatch {
                lang: Some(OverlayLang::En),
                quality_options: Some(vec![
                    OverlayQualityOption {
                        format: "bv*+ba/b".to_string(),
                        label: "Best".to_string(),
                        selected: true,
                    },
                    OverlayQualityOption {
                        format: "bv*[height<=1080]+ba".to_string(),
                        label: "1080p".to_string(),
                        selected: false,
                    },
                ]),
                loop_mode: Some(OverlayLoopMode::One),
                can_bookmark: Some(true),
                sponsor_segments: None,
                can_chat_popout: None,
            })
        );
        assert_eq!(
            parse_set_overlay_meta(&[json!("set-overlay-meta"), json!({ "unknown": true })]),
            Some(OverlayMetaPatch::default())
        );
        assert_eq!(
            parse_set_overlay_meta(&[json!("set-overlay-meta"), json!({ "quality_options": [] })]),
            Some(OverlayMetaPatch {
                quality_options: Some(Vec::new()),
                ..OverlayMetaPatch::default()
            })
        );
        let too_many_opts: Vec<serde_json::Value> = (0..=MAX_OVERLAY_QUALITY_OPTIONS)
            .map(|i| json!({ "format": format!("f{i}"), "label": format!("L{i}"), "selected": false }))
            .collect();
        let too_long_label = "x".repeat(super::MAX_OVERLAY_QUALITY_LABEL_LEN + 1);
        for invalid in [
            vec![json!("set-overlay-meta")],
            vec![json!("set-overlay-meta"), json!({}), json!("extra")],
            vec![json!("set-overlay-meta"), json!("not-object")],
            vec![json!("set-overlay-meta"), json!({ "lang": 123 })],
            vec![json!("set-overlay-meta"), json!({ "lang": null })],
            vec![json!("set-overlay-meta"), json!({ "lang": "fr" })],
            vec![json!("set-overlay-meta"), json!({ "lang": "" })],
            vec![json!("set-overlay-meta"), json!({ "loop_mode": "repeat" })],
            vec![json!("set-overlay-meta"), json!({ "loop_mode": 1 })],
            vec![json!("set-overlay-meta"), json!({ "can_bookmark": "yes" })],
            vec![
                json!("set-overlay-meta"),
                json!({ "quality_options": "invalid" }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "quality_options": [{ "format": "", "label": "1080p", "selected": false }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "quality_options": [{ "format": "bv*\n+ba", "label": "1080p", "selected": false }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "quality_options": [{ "format": "bv*+ba", "label": "  ", "selected": false }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "quality_options": [{ "format": "bv*+ba", "label": "1080p\t", "selected": false }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "quality_options": [{ "format": "bv*+ba", "label": too_long_label, "selected": false }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "quality_options": [{ "format": "bv*+ba", "label": "1080p" }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "quality_options": [{ "format": "bv*+ba", "label": "1080p", "selected": 1 }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "quality_options": too_many_opts }),
            ],
        ] {
            assert!(
                parse_set_overlay_meta(&invalid).is_none(),
                "invalid set-overlay-meta should be rejected: {invalid:?}"
            );
        }
    }

    /// P4-IPC-01: `set-overlay-meta` の `sponsor_segments`（256件境界・不正値拒否・`-0.0`正規化）
    /// および `can_chat_popout`（非bool拒否）を検証する。
    #[test]
    fn p4_ipc_01_parse_set_overlay_meta_sponsor_segments_and_chat_popout() {
        use super::{
            parse_set_overlay_meta, OverlayMetaPatch, MAX_OVERLAY_SPONSOR_LABEL_LEN,
            MAX_OVERLAY_SPONSOR_SEGMENTS,
        };
        use crate::model::OverlaySponsorSegment;

        assert_eq!(
            parse_set_overlay_meta(&[
                json!("set-overlay-meta"),
                json!({
                    "sponsor_segments": [
                        { "start": -0.0, "end": 12.5, "color_rgb": 0x00D400, "label": " スポンサー (スキップ) " }
                    ],
                    "can_chat_popout": true,
                })
            ]),
            Some(OverlayMetaPatch {
                sponsor_segments: Some(vec![OverlaySponsorSegment {
                    start: 0.0,
                    end: 12.5,
                    color_rgb: 0x00D400,
                    label: "スポンサー (スキップ)".to_string(),
                }]),
                can_chat_popout: Some(true),
                ..OverlayMetaPatch::default()
            })
        );
        // -0.0 が +0.0 に正規化されていること
        let parsed = parse_set_overlay_meta(&[
            json!("set-overlay-meta"),
            json!({
                "sponsor_segments": [
                    { "start": -0.0, "end": 1.0, "color_rgb": 0, "label": "A" }
                ]
            }),
        ])
        .unwrap();
        assert_eq!(
            parsed.sponsor_segments.unwrap()[0].start.to_bits(),
            0.0f64.to_bits()
        );

        // 256 件ちょうど・空配列・256B ラベルちょうどは受理
        let exact_max_segs: Vec<serde_json::Value> = (0..MAX_OVERLAY_SPONSOR_SEGMENTS)
            .map(|i| {
                json!({
                    "start": i as f64,
                    "end": (i + 1) as f64,
                    "color_rgb": 0x00FF_FFFFu32,
                    "label": "S",
                })
            })
            .collect();
        assert_eq!(
            parse_set_overlay_meta(&[
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": exact_max_segs })
            ])
            .unwrap()
            .sponsor_segments
            .unwrap()
            .len(),
            MAX_OVERLAY_SPONSOR_SEGMENTS
        );
        let max_label = "a".repeat(MAX_OVERLAY_SPONSOR_LABEL_LEN);
        assert!(parse_set_overlay_meta(&[
            json!("set-overlay-meta"),
            json!({ "sponsor_segments": [{ "start": 0.0, "end": 1.0, "color_rgb": 0, "label": max_label }] })
        ])
        .is_some());
        assert_eq!(
            parse_set_overlay_meta(&[json!("set-overlay-meta"), json!({ "sponsor_segments": [] })]),
            Some(OverlayMetaPatch {
                sponsor_segments: Some(Vec::new()),
                ..OverlayMetaPatch::default()
            })
        );

        let too_many_segs: Vec<serde_json::Value> = (0..=MAX_OVERLAY_SPONSOR_SEGMENTS)
            .map(|i| json!({ "start": i as f64, "end": (i + 1) as f64, "color_rgb": 0, "label": "S" }))
            .collect();
        let too_long_label = "x".repeat(MAX_OVERLAY_SPONSOR_LABEL_LEN + 1);
        for invalid in [
            vec![
                json!("set-overlay-meta"),
                json!({ "can_chat_popout": "true" }),
            ],
            vec![json!("set-overlay-meta"), json!({ "can_chat_popout": 1 })],
            vec![
                json!("set-overlay-meta"),
                json!({ "can_chat_popout": null }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": "bad" }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": too_many_segs }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": null, "end": 2.0, "color_rgb": 0, "label": "A" }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": -0.1, "end": 2.0, "color_rgb": 0, "label": "A" }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": 2.0, "end": 2.0, "color_rgb": 0, "label": "A" }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": 3.0, "end": 2.0, "color_rgb": 0, "label": "A" }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": 0.0, "end": 2.0, "color_rgb": 0x0100_0000u32, "label": "A" }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": 0.0, "end": 2.0, "color_rgb": -1, "label": "A" }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": 0.0, "end": 2.0, "color_rgb": 0, "label": "" }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": 0.0, "end": 2.0, "color_rgb": 0, "label": "   " }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": 0.0, "end": 2.0, "color_rgb": 0, "label": "A\nB" }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": 0.0, "end": 2.0, "color_rgb": 0, "label": "A\0B" }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": 0.0, "end": 2.0, "color_rgb": 0, "label": too_long_label }] }),
            ],
            vec![
                json!("set-overlay-meta"),
                json!({ "sponsor_segments": [{ "start": 0.0, "end": 2.0, "color_rgb": 0 }] }),
            ],
        ] {
            assert!(
                parse_set_overlay_meta(&invalid).is_none(),
                "invalid set-overlay-meta should be rejected: {invalid:?}"
            );
        }
    }
}
