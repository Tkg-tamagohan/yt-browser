use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use crate::model::{StreamManifest, StreamSource, SubtitleStream};
use crate::protocol::{end_file_event, simple_event, CommandRequest, CommandResponse};
use crate::ytdl::{redact_manifest_error_text, validate_stream_manifest_security, YtdlDiagnostic};

use super::media_load::should_resolve_with_ytdl;
use super::{outcome, CommandOutcome, PlayerSession, SessionEvent, SidSelection};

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
}

#[cfg(test)]
mod tests {
    use super::parse_ipc_stream_manifest;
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
}
