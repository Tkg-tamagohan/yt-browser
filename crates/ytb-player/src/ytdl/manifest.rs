//! yt-dlp 生オプション展開、JSON マニフェスト正規化、字幕・URL・ヘッダ検証。

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use crate::error::YtbError;
use crate::model::{StreamManifest, StreamSource, SubtitleStream};
use crate::subtitle::{
    is_valid_header, is_valid_subtitle_http_url, is_webvtt_stream, subtitle_lang_priority,
    MAX_SUBTITLE_TRACKS,
};

/// mpv の `--ytdl-raw-options=key=value,...` を yt-dlp 引数へ展開する。
/// PO Token は `extractor-args=youtube:po_token=<値>` として `--extractor-args <値>` へ写像する。
pub fn expand_ytdl_raw_options(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    for item in split_mpv_list(input) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (key, value) = match item.split_once('=') {
            Some((key, value)) => (key.trim(), unquote_mpv_value(value)),
            None => (item, String::new()),
        };
        if key.is_empty() {
            continue;
        }
        let flag = format!("--{}", key.replace('_', "-"));
        if value.is_empty() {
            args.push(flag);
        } else {
            args.push(flag);
            args.push(value);
        }
    }
    args
}

pub(crate) fn split_mpv_list(input: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut characters = input.chars().peekable();
    while let Some(character) = characters.next() {
        // 引用符内は mpv のキー値リスト解析と同じく終端の引用符まで生の文字列として扱い、
        // Windows パスのバックスラッシュ（UNC の `\\` を含む）やカンマをそのまま保つ（Issue #513）
        if let Some(active) = quote {
            if character == active {
                quote = None;
            } else {
                current.push(character);
            }
            continue;
        }
        if character == '\\' {
            if let Some(escaped) = characters.next_if(|c| matches!(c, ',' | '\\')) {
                current.push(escaped);
            } else {
                current.push(character);
            }
            continue;
        }
        if character == '"' || character == '\'' {
            quote = Some(character);
        } else if character == ',' {
            items.push(std::mem::take(&mut current));
        } else {
            current.push(character);
        }
    }
    items.push(current);
    items
}

fn unquote_mpv_value(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let mut chars = trimmed.chars();
        let first = chars.next().unwrap_or_default();
        let last = trimmed.chars().last().unwrap_or_default();
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            return trimmed[1..trimmed.len() - 1].to_string();
        }
    }
    trimmed.to_string()
}

pub(super) fn validate_resolved_manifest_urls(manifest: &StreamManifest) -> Result<(), YtbError> {
    validate_stream_manifest_security(manifest)
}

/// 解決済みマニフェストが FFmpeg へ安全に渡せるかを検証する。
/// load-manifest は yt-dlp を介さないため、ここで URL スキームと
/// HTTP ヘッダの制御文字を厳格に拒否する。
pub fn validate_stream_manifest_security(manifest: &StreamManifest) -> Result<(), YtbError> {
    for source in [&manifest.video, &manifest.audio].into_iter().flatten() {
        validate_http_url(&source.url, "ストリーム")?;
        validate_http_headers(&source.headers)?;
    }
    for subtitle in &manifest.subtitles {
        validate_http_url(&subtitle.url, "字幕")?;
        validate_http_headers(&subtitle.headers)?;
    }
    Ok(())
}

fn validate_http_url(url: &str, label: &str) -> Result<(), YtbError> {
    if !is_valid_subtitle_http_url(url) {
        return Err(YtbError::StreamResolution(format!(
            "{label} URL は制御文字を含まない http/https である必要があります"
        )));
    }
    Ok(())
}

fn validate_http_headers(
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<(), YtbError> {
    for (name, value) in headers {
        if name.is_empty()
            || name
                .chars()
                .any(|ch| ch.is_control() || ch == ':' || ch.is_whitespace())
            || value.chars().any(char::is_control)
        {
            return Err(YtbError::StreamResolution(
                "HTTP ヘッダに不正な制御文字または名前があります".to_string(),
            ));
        }
    }
    Ok(())
}

/// yt-dlp `--dump-single-json` の JSON を内部マニフェストへ正規化する。
pub fn parse_stream_manifest(
    json_bytes: &[u8],
    original_url: &str,
    format_expression: &str,
    resolution_args: Vec<String>,
) -> Result<StreamManifest, YtbError> {
    let root: Value = serde_json::from_slice(json_bytes).map_err(|error| {
        YtbError::StreamResolution(format!("yt-dlp JSON を解釈できません: {error}"))
    })?;
    let mut video = None;
    let mut audio = None;
    let root_headers = headers_of(&root);
    if let Some(formats) = root.get("requested_formats").and_then(Value::as_array) {
        for format in formats {
            if video.is_none() && codec_present(format, "vcodec") {
                video = Some(stream_source(format, &root_headers)?);
            }
            if audio.is_none() && codec_present(format, "acodec") {
                audio = Some(stream_source(format, &root_headers)?);
            }
        }
    }
    if video.is_none() && audio.is_none() && root.get("url").and_then(Value::as_str).is_some() {
        let source = stream_source(&root, &BTreeMap::new())?;
        let has_video = codec_present(&root, "vcodec");
        let has_audio = codec_present(&root, "acodec");
        if has_video && has_audio {
            video = Some(source.clone());
            audio = Some(source);
        } else if has_video {
            video = Some(source);
        } else if has_audio {
            audio = Some(source);
        } else if codec_missing_or_null(&root, "vcodec") && codec_missing_or_null(&root, "acodec") {
            // Twitch クリップのように単一 URL で vcodec/acodec 双方が欠落または null の場合のみ
            // muxed とみなし、ストーリーボード等の明示的 "none" は誤受理しない。
            video = Some(source.clone());
            audio = Some(source);
        }
    }
    let selected_format_id = root
        .get("format_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            let ids = [
                video.as_ref().map(|source| source.format_id.as_str()),
                audio.as_ref().map(|source| source.format_id.as_str()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            (!ids.is_empty()).then(|| ids.join("+"))
        })
        .unwrap_or_default();
    let expires_at_unix = [video.as_ref(), audio.as_ref()]
        .into_iter()
        .flatten()
        .filter_map(|source| expire_query_value(&source.url))
        .min();
    let subtitles = parse_subtitles(&root);
    let duration_seconds = root.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    let raw_is_live = root.get("is_live").and_then(Value::as_bool);
    let raw_live_status = root
        .get("live_status")
        .and_then(Value::as_str)
        .map(str::to_string);
    let is_live = derive_is_live(raw_is_live, raw_live_status.as_deref(), duration_seconds);
    let manifest = StreamManifest {
        original_url: original_url.to_string(),
        title: root
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        duration_seconds,
        is_live,
        raw_is_live,
        raw_live_status,
        format_expression: format_expression.to_string(),
        selected_format_id,
        video,
        audio,
        subtitles,
        expires_at_unix,
        resolution_args,
    };
    if !manifest.has_media() {
        return Err(YtbError::StreamResolution(
            "yt-dlp JSON に再生可能な映像または音声 URL がありません".to_string(),
        ));
    }
    Ok(manifest)
}

fn derive_is_live(
    is_live_flag: Option<bool>,
    live_status: Option<&str>,
    duration_seconds: f64,
) -> bool {
    if is_live_flag == Some(true) || live_status == Some("is_live") {
        true
    } else if is_live_flag.is_some() || live_status.is_some() {
        false
    } else {
        duration_seconds <= 0.0
    }
}

fn codec_present(format: &Value, key: &str) -> bool {
    format
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|codec| !codec.is_empty() && codec != "none")
}

fn codec_missing_or_null(format: &Value, key: &str) -> bool {
    matches!(format.get(key), None | Some(Value::Null))
}

fn stream_source(
    format: &Value,
    fallback_headers: &BTreeMap<String, String>,
) -> Result<StreamSource, YtbError> {
    let url = format
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            YtbError::StreamResolution("yt-dlp format に url がありません".to_string())
        })?;
    Ok(StreamSource {
        url: url.to_string(),
        format_id: format
            .get("format_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        protocol: format
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        extension: format
            .get("ext")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        headers: {
            let mut headers = fallback_headers.clone();
            headers.extend(headers_of(format));
            headers
        },
        codec: format
            .get("vcodec")
            .and_then(Value::as_str)
            .filter(|codec| *codec != "none")
            .or_else(|| format.get("acodec").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string(),
        width: format
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        height: format
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        fps: format.get("fps").and_then(Value::as_f64),
    })
}

fn headers_of(value: &Value) -> BTreeMap<String, String> {
    value
        .get("http_headers")
        .and_then(Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .as_str()
                        .map(|value| (name.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_subtitles(root: &Value) -> Vec<SubtitleStream> {
    let fallback_headers = headers_of(root);
    let mut seen = HashSet::<(String, bool)>::new();
    let mut output = Vec::new();
    for (key, automatic) in [("subtitles", false), ("automatic_captions", true)] {
        let Some(languages) = root.get(key).and_then(Value::as_object) else {
            continue;
        };
        // ワークスペースの feature 統合で serde_json/preserve_order が有効化されても
        // ytb-core/prefetch.rs (BTreeMap) と同一の ASCII 辞書順で先勝ち重複排除する。
        let mut sorted_languages: Vec<(&String, &Value)> = languages.iter().collect();
        sorted_languages.sort_by_key(|(a, _)| *a);
        for (language, tracks) in sorted_languages {
            if language.trim().is_empty() || language.chars().any(char::is_control) {
                continue;
            }
            let dedup_key = (language.to_ascii_lowercase(), automatic);
            if seen.contains(&dedup_key) {
                continue;
            }
            let Some(tracks) = tracks.as_array() else {
                continue;
            };
            for track in tracks {
                let Some(url) = track
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                else {
                    continue;
                };
                if automatic && is_auto_translated_caption_url(url) {
                    continue;
                }
                let mut headers = fallback_headers.clone();
                headers.extend(headers_of(track));
                let candidate = SubtitleStream {
                    url: url.to_string(),
                    language: language.clone(),
                    extension: track
                        .get("ext")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    automatic,
                    headers,
                };
                if !is_webvtt_stream(&candidate)
                    || !is_valid_subtitle_http_url(&candidate.url)
                    || !candidate
                        .headers
                        .iter()
                        .all(|(name, value)| is_valid_header(name, value))
                {
                    continue;
                }
                seen.insert(dedup_key);
                output.push(candidate);
                break;
            }
        }
    }
    output.sort_by(|a, b| {
        a.automatic
            .cmp(&b.automatic)
            .then_with(|| {
                subtitle_lang_priority(&a.language).cmp(&subtitle_lang_priority(&b.language))
            })
            .then_with(|| {
                a.language
                    .to_ascii_lowercase()
                    .cmp(&b.language.to_ascii_lowercase())
            })
    });
    output.truncate(MAX_SUBTITLE_TRACKS);
    output
}

fn is_auto_translated_caption_url(url: &str) -> bool {
    let Some((_, query_and_fragment)) = url.split_once('?') else {
        return false;
    };
    let query = query_and_fragment.split('#').next().unwrap_or_default();
    query.split('&').any(|pair| {
        let key = pair.split('=').next().unwrap_or_default();
        key.eq_ignore_ascii_case("tlang")
    })
}

fn expire_query_value(url: &str) -> Option<u64> {
    let query = url.split_once('?')?.1.split('#').next()?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "expire").then(|| value.parse::<u64>().ok())?
    })
}
