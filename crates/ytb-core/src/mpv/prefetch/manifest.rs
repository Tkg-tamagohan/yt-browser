use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::PrefetchError;
use crate::mpv::manifest_cache::{
    is_vod_cacheable_manifest, IpcManifestPayload, IpcManifestStreamSource,
    IpcManifestSubtitleSource, PrefetchKey, PrefetchedManifest, MANIFEST_CACHE_MAX_TTL,
};

/// `load-manifest` の字幕トラック数上限（`ytb-player` 側の受信上限と一致）。
pub(crate) const MAX_IPC_MANIFEST_SUBTITLE_TRACKS: usize = 128;
/// `ytb-player` の IPC 1 行長上限（256 KiB）。送信側は厳密にこれ未満に抑える。
pub(crate) const MAX_IPC_LINE_BYTES: usize = 256 * 1024;
/// IPC 封筒（`{"command":...,"request_id":...}\n`）の安全余裕バイト数。
pub(super) const IPC_ENVELOPE_OVERHEAD_BYTES: usize = 64;
/// URL クエリ `expire` から差し引く安全マージン（秒）。
const EXPIRE_SAFETY_MARGIN_SECS: u64 = 300;
/// `expire` 非含有時の保守的固定 TTL（15 分）。
const FALLBACK_TTL_SECS: u64 = 15 * 60;

// ---------------------------------------------------------------------------
// 最小スキーマ JSON デシリアライズ（`serde_json::Value` 全量 DOM 構築を回避）
// ---------------------------------------------------------------------------

fn deserialize_string_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_vec_default<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_headers_map<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<BTreeMap<String, Value>>::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    if let Some(map) = opt {
        for (k, v) in map {
            if let Some(s) = v.as_str() {
                out.insert(k, s.to_string());
            }
        }
    }
    Ok(out)
}

fn deserialize_subtitle_map<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, Vec<RawYtDlpSubtitle>>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<BTreeMap<String, Option<Vec<RawYtDlpSubtitle>>>>::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    if let Some(map) = opt {
        for (lang, list) in map {
            if let Some(entries) = list {
                out.insert(lang, entries);
            }
        }
    }
    Ok(out)
}

#[derive(Deserialize)]
struct RawYtDlpJson {
    #[serde(default, deserialize_with = "deserialize_string_default")]
    title: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    is_live: Option<bool>,
    #[serde(default)]
    live_status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_headers_map")]
    http_headers: BTreeMap<String, String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    vcodec: Option<String>,
    #[serde(default)]
    acodec: Option<String>,
    #[serde(default)]
    ext: Option<String>,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    fps: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_vec_default")]
    requested_formats: Vec<RawYtDlpFormat>,
    #[serde(default, deserialize_with = "deserialize_subtitle_map")]
    subtitles: BTreeMap<String, Vec<RawYtDlpSubtitle>>,
    #[serde(default, deserialize_with = "deserialize_subtitle_map")]
    automatic_captions: BTreeMap<String, Vec<RawYtDlpSubtitle>>,
}

#[derive(Deserialize)]
struct RawYtDlpFormat {
    #[serde(default)]
    url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_headers_map")]
    http_headers: BTreeMap<String, String>,
    #[serde(default)]
    vcodec: Option<String>,
    #[serde(default)]
    acodec: Option<String>,
    #[serde(default)]
    ext: Option<String>,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    fps: Option<f64>,
}

#[derive(Deserialize)]
struct RawYtDlpSubtitle {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    ext: Option<String>,
    #[serde(default, deserialize_with = "deserialize_headers_map")]
    http_headers: BTreeMap<String, String>,
}

fn codec_is_present(codec: Option<&str>) -> bool {
    codec.is_some_and(|c| !c.is_empty() && c != "none")
}

/// 本番経路は `https://` 限定（`ytb-player` 側検証と合わせ小文字厳格一致）。
/// テスト専用フック下のみ `http://` を許可する。
fn validate_stream_url(url: &str, allow_http_for_test: bool) -> Result<(), PrefetchError> {
    if url.is_empty() || url.chars().any(char::is_control) {
        return Err(PrefetchError::SecurityRejected(
            "URL に制御文字または空文字が含まれています".to_string(),
        ));
    }
    let rest = if let Some(rest) = url.strip_prefix("https://") {
        rest
    } else if allow_http_for_test {
        url.strip_prefix("http://").ok_or_else(|| {
            PrefetchError::SecurityRejected("許可されていない URL スキームです".to_string())
        })?
    } else {
        return Err(PrefetchError::SecurityRejected(
            "許可されていない URL スキームです".to_string(),
        ));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(PrefetchError::SecurityRejected(
            "URL のホスト部が空です".to_string(),
        ));
    }
    Ok(())
}

/// RFC 7230 `tchar`（`ytb-player/src/subtitle.rs::is_valid_header` と同一契約）。
fn is_http_header_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// HTTP ヘッダ名が RFC 7230 `tchar` のみで構成され、ヘッダ値に制御文字（`\r`, `\n`, `\0` 等）が
/// 含まれていないことを検証する（`ytb-player` 側検証契約および `subtitle.rs` と一致させる）。
fn validate_headers(headers: &BTreeMap<String, String>) -> Result<(), PrefetchError> {
    for (name, value) in headers {
        if name.is_empty()
            || !name.bytes().all(is_http_header_tchar)
            || value.chars().any(char::is_control)
        {
            return Err(PrefetchError::SecurityRejected(
                "HTTP ヘッダに制御文字または不正なヘッダ名が含まれています".to_string(),
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_stream_source(
    url: Option<&str>,
    fallback_headers: &BTreeMap<String, String>,
    own_headers: &BTreeMap<String, String>,
    vcodec: Option<&str>,
    acodec: Option<&str>,
    ext: Option<&str>,
    protocol: Option<&str>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f64>,
    allow_http_for_test: bool,
) -> Result<IpcManifestStreamSource, PrefetchError> {
    let url = url
        .filter(|u| !u.is_empty())
        .ok_or_else(|| PrefetchError::Malformed("format に url がありません".to_string()))?;
    validate_stream_url(url, allow_http_for_test)?;
    let mut headers = fallback_headers.clone();
    headers.extend(own_headers.iter().map(|(k, v)| (k.clone(), v.clone())));
    validate_headers(&headers)?;
    let codec = vcodec
        .filter(|c| !c.is_empty() && *c != "none")
        .or_else(|| acodec.filter(|c| !c.is_empty() && *c != "none"))
        .unwrap_or_default()
        .to_string();
    Ok(IpcManifestStreamSource {
        url: url.to_string(),
        headers,
        ext: ext.unwrap_or_default().to_string(),
        protocol: protocol.unwrap_or_default().to_string(),
        codec,
        width: width.filter(|&w| w > 0),
        height: height.filter(|&h| h > 0),
        fps: fps.filter(|f| f.is_finite() && *f > 0.0),
    })
}

fn is_webvtt_subtitle(ext: Option<&str>, url: &str) -> bool {
    if ext.is_some_and(|e| e.eq_ignore_ascii_case("vtt")) {
        return true;
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.to_ascii_lowercase().ends_with(".vtt")
}

fn has_tlang_query(url: &str) -> bool {
    let Some((_, query)) = url.split_once('?') else {
        return false;
    };
    let query = query.split('#').next().unwrap_or(query);
    query.split('&').any(|pair| {
        let key = pair.split('=').next().unwrap_or("");
        key.eq_ignore_ascii_case("tlang")
    })
}

fn subtitle_lang_priority(language: &str) -> u8 {
    let lower = language.to_ascii_lowercase();
    if lower == "ja" || lower.starts_with("ja-") || lower.starts_with("ja_") {
        0
    } else if lower == "en" || lower.starts_with("en-") || lower.starts_with("en_") {
        1
    } else {
        2
    }
}

fn collect_normalized_subtitles(
    manual: &BTreeMap<String, Vec<RawYtDlpSubtitle>>,
    automatic: &BTreeMap<String, Vec<RawYtDlpSubtitle>>,
    fallback_headers: &BTreeMap<String, String>,
    allow_http_for_test: bool,
) -> Vec<IpcManifestSubtitleSource> {
    let mut seen: HashSet<(String, bool)> = HashSet::new();
    let mut collected = Vec::new();
    for (is_auto, map) in [(false, manual), (true, automatic)] {
        for (language, entries) in map {
            if language.trim().is_empty() || language.chars().any(char::is_control) {
                continue;
            }
            let dedup_key = (language.to_ascii_lowercase(), is_auto);
            if seen.contains(&dedup_key) {
                continue;
            }
            for entry in entries {
                let Some(url) = entry.url.as_deref().filter(|u| !u.is_empty()) else {
                    continue;
                };
                if !is_webvtt_subtitle(entry.ext.as_deref(), url) {
                    continue;
                }
                if is_auto && has_tlang_query(url) {
                    continue;
                }
                if validate_stream_url(url, allow_http_for_test).is_err() {
                    continue;
                }
                let mut merged_headers = fallback_headers.clone();
                merged_headers.extend(
                    entry
                        .http_headers
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone())),
                );
                if validate_headers(&merged_headers).is_err() {
                    continue;
                }
                seen.insert(dedup_key.clone());
                collected.push(IpcManifestSubtitleSource {
                    url: url.to_string(),
                    language: language.clone(),
                    extension: "vtt".to_string(),
                    automatic: is_auto,
                    headers: merged_headers,
                });
                break;
            }
        }
    }
    collected.sort_by(|a, b| {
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
    collected.truncate(MAX_IPC_MANIFEST_SUBTITLE_TRACKS);
    collected
}

/// ストリーム URL の `expire=<UNIX秒>` クエリを抽出する。
pub(crate) fn extract_expire_unix(url: &str) -> Option<u64> {
    let (_, query) = url.split_once('?')?;
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k.eq_ignore_ascii_case("expire") {
                if let Ok(ts) = v.parse::<u64>() {
                    return Some(ts);
                }
            }
        }
    }
    None
}

/// 映像・音声 URL の `expire` クエリと現在 UNIX 時刻から先読みキャッシュの TTL を算出する。
/// `expire` 含有時は `expire - 300s`、非含有時は固定 15 分 TTL とし、いずれも
/// `MANIFEST_CACHE_MAX_TTL`（45 分）でクランプする。
pub(crate) fn compute_prefetch_ttl(
    video_url: &str,
    audio_url: Option<&str>,
    now_unix_secs: u64,
) -> Duration {
    let min_expire = [Some(video_url), audio_url]
        .into_iter()
        .flatten()
        .filter_map(extract_expire_unix)
        .min();
    let ttl = match min_expire {
        Some(expire_unix) => {
            let safe_deadline = expire_unix.saturating_sub(EXPIRE_SAFETY_MARGIN_SECS);
            Duration::from_secs(safe_deadline.saturating_sub(now_unix_secs))
        }
        None => Duration::from_secs(FALLBACK_TTL_SECS),
    };
    ttl.min(MANIFEST_CACHE_MAX_TTL)
}

/// `yt-dlp --dump-single-json` の標準出力バイト列を型付き最小スキーマで解析し、
/// セキュリティ検証と WebVTT 字幕正規化を行った `PrefetchedManifest` を生成する。
pub(crate) fn parse_ytdlp_manifest_bytes(
    stdout: &[u8],
    now_unix_secs: u64,
    now_instant: Instant,
    allow_http_for_test: bool,
) -> Result<PrefetchedManifest, PrefetchError> {
    let raw: RawYtDlpJson =
        serde_json::from_slice(stdout).map_err(|e| PrefetchError::Json(e.to_string()))?;

    let mut video: Option<IpcManifestStreamSource> = None;
    let mut audio: Option<IpcManifestStreamSource> = None;

    for fmt in &raw.requested_formats {
        if video.is_none() && codec_is_present(fmt.vcodec.as_deref()) {
            video = Some(build_stream_source(
                fmt.url.as_deref(),
                &raw.http_headers,
                &fmt.http_headers,
                fmt.vcodec.as_deref(),
                fmt.acodec.as_deref(),
                fmt.ext.as_deref(),
                fmt.protocol.as_deref(),
                fmt.width,
                fmt.height,
                fmt.fps,
                allow_http_for_test,
            )?);
        }
        if audio.is_none() && codec_is_present(fmt.acodec.as_deref()) {
            audio = Some(build_stream_source(
                fmt.url.as_deref(),
                &raw.http_headers,
                &fmt.http_headers,
                fmt.vcodec.as_deref(),
                fmt.acodec.as_deref(),
                fmt.ext.as_deref(),
                fmt.protocol.as_deref(),
                fmt.width,
                fmt.height,
                fmt.fps,
                allow_http_for_test,
            )?);
        }
    }

    if video.is_none() && audio.is_none() && raw.url.as_deref().is_some_and(|u| !u.is_empty()) {
        let empty = BTreeMap::new();
        let src = build_stream_source(
            raw.url.as_deref(),
            &empty,
            &raw.http_headers,
            raw.vcodec.as_deref(),
            raw.acodec.as_deref(),
            raw.ext.as_deref(),
            raw.protocol.as_deref(),
            raw.width,
            raw.height,
            raw.fps,
            allow_http_for_test,
        )?;
        let has_v = codec_is_present(raw.vcodec.as_deref());
        let has_a = codec_is_present(raw.acodec.as_deref());
        let codecs_unspecified = raw.vcodec.is_none() && raw.acodec.is_none();
        // muxed 単一 URL で vcodec/acodec が両方省略された場合は video/audio 同一 URL とし、
        // ytb-player の `same_media_input` 経路で映像・音声の双方を開けるようにする。
        if has_v || codecs_unspecified || !has_a {
            video = Some(src.clone());
        }
        if has_a || codecs_unspecified {
            audio = Some(src);
        }
    }

    let video = video.ok_or_else(|| {
        PrefetchError::Malformed("yt-dlp JSON に再生可能な映像ストリームがありません".to_string())
    })?;

    let duration_seconds = raw.duration.filter(|d| d.is_finite() && *d >= 0.0);
    let is_live = if raw.is_live == Some(true) || raw.live_status.as_deref() == Some("is_live") {
        Some(true)
    } else if raw.is_live.is_some() || raw.live_status.is_some() {
        Some(false)
    } else {
        None
    };
    let subtitles = collect_normalized_subtitles(
        &raw.subtitles,
        &raw.automatic_captions,
        &raw.http_headers,
        allow_http_for_test,
    );
    let ttl = compute_prefetch_ttl(
        &video.url,
        audio.as_ref().map(|a| a.url.as_str()),
        now_unix_secs,
    );
    let expires_at = now_instant.checked_add(ttl).ok_or_else(|| {
        PrefetchError::Malformed("先読み URL の有効期限計算が上限を超過しました".to_string())
    })?;
    let vod_cacheable = is_vod_cacheable_manifest(
        raw.is_live,
        raw.live_status.as_deref(),
        duration_seconds,
        &video,
        audio.as_ref(),
    );

    Ok(PrefetchedManifest {
        manifest: IpcManifestPayload {
            video,
            audio,
            duration_seconds,
            is_live,
            subtitles,
            title: raw.title,
            source_url: None,
        },
        expires_at,
        vod_cacheable,
        evicted: Arc::default(),
    })
}

/// `IpcManifestPayload` を複製せず直接 JSON 直列化するための借用ビュー。
#[derive(Serialize)]
struct BorrowedManifestPayload<'a> {
    video: &'a IpcManifestStreamSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio: Option<&'a IpcManifestStreamSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_live: Option<bool>,
    subtitles: &'a [IpcManifestSubtitleSource],
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_url: Option<&'a str>,
}

/// `load-manifest` コマンド配列を借用ビューから直接 JSON 配列文字列へ直列化し、
/// IPC 1 行長が `MAX_IPC_LINE_BYTES`（256 KiB）未満に収まることを保証する。
/// 超過時は字幕を 64 件 → 0 件へ段階縮小し、なお超過する場合は `None` を返す。
pub(crate) fn build_load_manifest_command_raw(
    manifest: &IpcManifestPayload,
    start_sec: f64,
    source_url: Option<&str>,
) -> Option<String> {
    let resolved_source_url = manifest.source_url.as_deref().or(source_url);
    let start_opt = if start_sec.is_finite() && start_sec > 0.0 {
        Some(format!("{start_sec}"))
    } else {
        None
    };

    let mut bytes = Vec::with_capacity(4096);
    let mut prev_sub_len = None;
    for cap in [MAX_IPC_MANIFEST_SUBTITLE_TRACKS, 64, 0] {
        let sub_len = manifest.subtitles.len().min(cap);
        if prev_sub_len == Some(sub_len) {
            continue;
        }
        prev_sub_len = Some(sub_len);
        let payload = BorrowedManifestPayload {
            video: &manifest.video,
            audio: manifest.audio.as_ref(),
            duration_seconds: manifest.duration_seconds,
            is_live: manifest.is_live,
            subtitles: &manifest.subtitles[..sub_len],
            title: manifest.title.as_str(),
            source_url: resolved_source_url,
        };
        bytes.clear();
        bytes.extend_from_slice(br#"["load-manifest","#);
        serde_json::to_writer(&mut bytes, &payload).ok()?;
        bytes.extend_from_slice(br#","replace""#);
        if let Some(start_str) = start_opt.as_deref() {
            bytes.extend_from_slice(br#",{"start":"#);
            serde_json::to_writer(&mut bytes, start_str).ok()?;
            bytes.push(b'}');
        }
        bytes.push(b']');
        if bytes.len() + IPC_ENVELOPE_OVERHEAD_BYTES < MAX_IPC_LINE_BYTES {
            return String::from_utf8(bytes).ok();
        }
    }
    None
}

/// 既存単体テスト互換用の `Value` 配列ラッパー。本番経路は `build_load_manifest_command_raw` を使う。
#[cfg(test)]
pub(crate) fn build_load_manifest_command(
    manifest: &IpcManifestPayload,
    start_sec: f64,
    source_url: Option<&str>,
) -> Option<Vec<Value>> {
    let raw = build_load_manifest_command_raw(manifest, start_sec, source_url)?;
    serde_json::from_str(&raw).ok()
}

#[derive(Deserialize)]
struct RawFeedbackStreamSource {
    url: String,
    #[serde(default, deserialize_with = "deserialize_headers_map")]
    headers: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_string_default")]
    ext: String,
    #[serde(default, deserialize_with = "deserialize_string_default")]
    protocol: String,
    #[serde(default, deserialize_with = "deserialize_string_default")]
    codec: String,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    fps: Option<f64>,
}

#[derive(Deserialize)]
struct RawFeedbackSubtitleSource {
    url: String,
    #[serde(default, deserialize_with = "deserialize_string_default")]
    language: String,
    #[serde(default, deserialize_with = "deserialize_string_default")]
    extension: String,
    #[serde(default)]
    automatic: bool,
    #[serde(default, deserialize_with = "deserialize_headers_map")]
    headers: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct RawFeedbackManifest {
    video: RawFeedbackStreamSource,
    #[serde(default)]
    audio: Option<RawFeedbackStreamSource>,
    #[serde(default)]
    duration_seconds: Option<f64>,
    #[serde(default)]
    raw_is_live: Option<bool>,
    #[serde(default)]
    raw_live_status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_vec_default")]
    subtitles: Vec<RawFeedbackSubtitleSource>,
    #[serde(default, deserialize_with = "deserialize_string_default")]
    title: String,
    #[serde(default)]
    source_url: Option<String>,
}

#[derive(Deserialize)]
struct RawManifestResolvedEvent {
    source_url: String,
    format_expression: String,
    manifest: RawFeedbackManifest,
}

fn validate_feedback_source(
    src: RawFeedbackStreamSource,
    allow_http_for_test: bool,
) -> Result<IpcManifestStreamSource, PrefetchError> {
    validate_stream_url(&src.url, allow_http_for_test)?;
    validate_headers(&src.headers)?;
    Ok(IpcManifestStreamSource {
        url: src.url,
        headers: src.headers,
        ext: src.ext,
        protocol: src.protocol,
        codec: src.codec,
        width: src.width.filter(|&w| w > 0),
        height: src.height.filter(|&h| h > 0),
        fps: src.fps.filter(|f| f.is_finite() && *f > 0.0),
    })
}

/// `ytb-player` が送出した `manifest-resolved` IPC イベントを厳格検証し、
/// `(source_url, format_expression, PrefetchedManifest)` へ変換する。
pub(crate) fn parse_manifest_resolved_event(
    data: &Value,
    now_unix_secs: u64,
    now_instant: Instant,
) -> Result<(String, String, PrefetchedManifest), PrefetchError> {
    parse_manifest_resolved_event_inner(data, now_unix_secs, now_instant, false)
}

pub(super) fn parse_manifest_resolved_event_inner(
    data: &Value,
    now_unix_secs: u64,
    now_instant: Instant,
    allow_http_for_test: bool,
) -> Result<(String, String, PrefetchedManifest), PrefetchError> {
    let encoded_len = serde_json::to_vec(data)
        .map(|b| b.len())
        .unwrap_or(usize::MAX);
    if encoded_len >= MAX_IPC_LINE_BYTES {
        return Err(PrefetchError::SecurityRejected(
            "manifest-resolved ペイロードが 256 KiB 上限を超えています".to_string(),
        ));
    }
    let raw: RawManifestResolvedEvent =
        serde_json::from_value(data.clone()).map_err(|e| PrefetchError::Json(e.to_string()))?;
    let source_url = raw.source_url.trim().to_string();
    if !(source_url.starts_with("https://") || source_url.starts_with("http://"))
        || source_url.chars().any(char::is_control)
    {
        return Err(PrefetchError::SecurityRejected(
            "manifest-resolved の source_url が不正です".to_string(),
        ));
    }
    let format_expr = raw.format_expression.trim().to_string();
    if format_expr.is_empty() {
        return Err(PrefetchError::Malformed(
            "manifest-resolved の format_expression が空です".to_string(),
        ));
    }
    let video = validate_feedback_source(raw.manifest.video, allow_http_for_test)?;
    let audio = raw
        .manifest
        .audio
        .map(|a| validate_feedback_source(a, allow_http_for_test))
        .transpose()?;
    if raw.manifest.subtitles.len() > MAX_IPC_MANIFEST_SUBTITLE_TRACKS {
        return Err(PrefetchError::SecurityRejected(
            "manifest-resolved の字幕数が上限を超えています".to_string(),
        ));
    }
    let mut subtitles = Vec::with_capacity(raw.manifest.subtitles.len());
    for sub in raw.manifest.subtitles {
        validate_stream_url(&sub.url, allow_http_for_test)?;
        validate_headers(&sub.headers)?;
        subtitles.push(IpcManifestSubtitleSource {
            url: sub.url,
            language: sub.language,
            extension: sub.extension,
            automatic: sub.automatic,
            headers: sub.headers,
        });
    }
    let duration_seconds = raw
        .manifest
        .duration_seconds
        .filter(|d| d.is_finite() && *d > 0.0);
    if !is_vod_cacheable_manifest(
        raw.manifest.raw_is_live,
        raw.manifest.raw_live_status.as_deref(),
        duration_seconds,
        &video,
        audio.as_ref(),
    ) {
        return Err(PrefetchError::Malformed(
            "manifest-resolved が VOD キャッシュ条件を満たしていません".to_string(),
        ));
    }
    let ttl = compute_prefetch_ttl(
        &video.url,
        audio.as_ref().map(|a| a.url.as_str()),
        now_unix_secs,
    );
    if ttl.is_zero() {
        return Err(PrefetchError::Malformed(
            "manifest-resolved の URL が既に期限切れです".to_string(),
        ));
    }
    let expires_at = now_instant.checked_add(ttl).ok_or_else(|| {
        PrefetchError::Malformed("manifest-resolved の有効期限計算が上限を超過しました".to_string())
    })?;
    let payload = IpcManifestPayload {
        video,
        audio,
        duration_seconds,
        is_live: Some(false),
        subtitles,
        title: raw.manifest.title,
        source_url: raw
            .manifest
            .source_url
            .map(|s| s.trim().to_string())
            .filter(|s| {
                !s.is_empty()
                    && (s.starts_with("https://") || s.starts_with("http://"))
                    && !s.chars().any(char::is_control)
            })
            .or_else(|| Some(source_url.clone())),
    };
    if build_load_manifest_command_raw(&payload, 0.0, Some(&source_url)).is_none() {
        return Err(PrefetchError::Malformed(
            "manifest-resolved を 256 KiB 未満の load-manifest へ直列化できません".to_string(),
        ));
    }
    Ok((
        source_url,
        format_expr,
        PrefetchedManifest {
            manifest: payload,
            expires_at,
            vod_cacheable: true,
            evicted: Arc::default(),
        },
    ))
}

/// `yt-dlp` 起動引数を組み立てる。`network_timeout_ms > 0` の場合は `--socket-timeout` を反映する。
pub(crate) fn build_prefetch_ytdlp_args(key: &PrefetchKey, network_timeout_ms: u64) -> Vec<String> {
    let mut args = vec![
        "--dump-single-json".to_string(),
        "--no-playlist".to_string(),
        "--no-warnings".to_string(),
    ];
    let fmt = key.ytdl_format.trim();
    if !fmt.is_empty() {
        args.push("-f".to_string());
        args.push(fmt.to_string());
    }
    if network_timeout_ms > 0 {
        let secs = network_timeout_ms.div_ceil(1000).max(1);
        args.push("--socket-timeout".to_string());
        args.push(secs.to_string());
    }
    let po_token = crate::mpv::effective_po_token_for_video(&key.video_id, key.po_token.as_deref());
    args.extend(crate::yt::po_token_args(po_token.as_deref()));
    args.extend(crate::yt::js_runtime_args(key.js_runtime_deno.as_deref()));
    args.push("--".to_string());
    args.push(crate::mpv::watch_url_for_playback(&key.video_id));
    args
}
