use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use serde_json::Value;

use crate::error::YtbError;
use crate::model::{StreamManifest, StreamSource, SubtitleStream};
use crate::subtitle::{
    is_valid_header, is_valid_subtitle_http_url, is_webvtt_stream, subtitle_lang_priority,
    MAX_SUBTITLE_TRACKS,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// yt-dlp 呼び出し設定。`raw_options` は mpv `--ytdl-raw-options` の値を保持する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtdlOptions {
    pub enabled: bool,
    pub executable: String,
    pub format_expression: String,
    pub raw_options: Vec<String>,
    pub lavf_options: BTreeMap<String, String>,
}

impl Default for YtdlOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            executable: "yt-dlp".to_string(),
            format_expression: String::new(),
            raw_options: Vec::new(),
            lavf_options: BTreeMap::new(),
        }
    }
}

/// yt-dlp stderr から抽出した診断ログ行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtdlDiagnostic {
    pub level: String,
    pub text: String,
}

/// yt-dlp 解決器の境界。テストではプロセスを使わない偽解決器を注入する。
pub trait StreamResolver: Send + Sync {
    fn resolve(&self, url: &str, format_expression: &str) -> Result<StreamManifest, YtbError>;

    fn take_diagnostics(&self) -> Vec<YtdlDiagnostic> {
        Vec::new()
    }
}

/// クロスプラットフォームの軽量キャンセル通知トークン（`AtomicBool` + `Condvar`）。
#[derive(Clone, Debug)]
pub struct CancelToken {
    inner: Arc<CancelTokenInner>,
}

#[derive(Debug)]
struct CancelTokenInner {
    cancelled: Arc<AtomicBool>,
    external_flag: bool,
    wait_lock: Mutex<u64>,
    wait_cv: Condvar,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelTokenInner {
                cancelled: Arc::new(AtomicBool::new(false)),
                external_flag: false,
                wait_lock: Mutex::new(0),
                wait_cv: Condvar::new(),
            }),
        }
    }

    /// 既存の `Arc<AtomicBool>` キャンセルフラグをラップする。
    pub fn from_atomic(flag: Arc<AtomicBool>) -> Self {
        Self {
            inner: Arc::new(CancelTokenInner {
                cancelled: flag,
                external_flag: true,
                wait_lock: Mutex::new(0),
                wait_cv: Condvar::new(),
            }),
        }
    }

    /// キャンセル状態を設定し、待機中スレッドを即座に起床させる。
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        self.notify_state_change();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    pub fn as_atomic(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner.cancelled)
    }

    /// キャンセルされるまで `Condvar` で待機する。
    pub fn wait_cancelled(&self) {
        let mut epoch = crate::sync::lock_or_recover(&self.inner.wait_lock);
        while !self.is_cancelled() {
            if self.inner.external_flag {
                let (next_epoch, _) = crate::sync::wait_timeout_or_recover(
                    &self.inner.wait_cv,
                    epoch,
                    Duration::from_millis(20),
                );
                epoch = next_epoch;
            } else {
                epoch = crate::sync::wait_or_recover(&self.inner.wait_cv, epoch);
            }
        }
    }

    /// キャンセルまたはタイムアウトまで待機し、キャンセル済みなら `true` を返す。
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        if self.is_cancelled() {
            return true;
        }
        let deadline = Instant::now() + timeout;
        let mut epoch = crate::sync::lock_or_recover(&self.inner.wait_lock);
        while !self.is_cancelled() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait_for = if self.inner.external_flag {
                remaining.min(Duration::from_millis(20))
            } else {
                remaining
            };
            let (next_epoch, _) =
                crate::sync::wait_timeout_or_recover(&self.inner.wait_cv, epoch, wait_for);
            epoch = next_epoch;
        }
        self.is_cancelled()
    }

    fn epoch(&self) -> u64 {
        *crate::sync::lock_or_recover(&self.inner.wait_lock)
    }

    fn notify_state_change(&self) {
        let mut epoch = crate::sync::lock_or_recover(&self.inner.wait_lock);
        *epoch = epoch.wrapping_add(1);
        self.inner.wait_cv.notify_all();
    }

    fn wait_for_change_or_timeout(&self, observed_epoch: u64, timeout: Duration) {
        let epoch = crate::sync::lock_or_recover(&self.inner.wait_lock);
        if *epoch != observed_epoch || self.is_cancelled() {
            return;
        }
        let _ = crate::sync::wait_timeout_or_recover(&self.inner.wait_cv, epoch, timeout);
    }
}

struct PipeCloseGuard {
    open_pipes: Arc<AtomicUsize>,
    cancel: Option<CancelToken>,
}

impl Drop for PipeCloseGuard {
    fn drop(&mut self) {
        if self.open_pipes.fetch_sub(1, Ordering::AcqRel) == 1 {
            if let Some(cancel) = &self.cancel {
                cancel.notify_state_change();
            }
        }
    }
}

/// 実際の yt-dlp プロセスを呼ぶ解決器。
pub struct YtdlResolver {
    options: YtdlOptions,
    cancel: Option<CancelToken>,
    diagnostics: Mutex<Vec<YtdlDiagnostic>>,
}

impl YtdlResolver {
    pub fn new(options: YtdlOptions) -> Self {
        Self {
            options,
            cancel: None,
            diagnostics: Mutex::new(Vec::new()),
        }
    }

    pub fn with_cancel(options: YtdlOptions, cancel: Arc<AtomicBool>) -> Self {
        Self::with_cancel_token(options, CancelToken::from_atomic(cancel))
    }

    pub fn with_cancel_token(options: YtdlOptions, cancel: CancelToken) -> Self {
        Self {
            options,
            cancel: Some(cancel),
            diagnostics: Mutex::new(Vec::new()),
        }
    }

    pub fn resolution_args(&self, url: &str, format_expression: &str) -> Vec<String> {
        let mut args = vec![
            "--dump-single-json".to_string(),
            "--no-playlist".to_string(),
            "--no-warnings".to_string(),
        ];
        if !format_expression.trim().is_empty() {
            args.push("-f".to_string());
            args.push(format_expression.trim().to_string());
        }
        for raw in &self.options.raw_options {
            args.extend(expand_ytdl_raw_options(raw));
        }
        args.push("--".to_string());
        args.push(url.to_string());
        args
    }
}

impl StreamResolver for YtdlResolver {
    fn take_diagnostics(&self) -> Vec<YtdlDiagnostic> {
        std::mem::take(&mut crate::sync::lock_or_recover(&self.diagnostics))
    }

    fn resolve(&self, url: &str, format_expression: &str) -> Result<StreamManifest, YtbError> {
        if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(YtbError::StreamResolution(
                "yt-dlp 解決がキャンセルされました".to_string(),
            ));
        }
        let args = self.resolution_args(url, format_expression);
        let mut command = Command::new(&self.options.executable);
        command
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn().map_err(|error| {
            YtbError::StreamResolution(format!(
                "yt-dlp を起動できません（{}）: {error}",
                self.options.executable
            ))
        })?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            YtbError::StreamResolution("yt-dlp stdout pipe を取得できません".to_string())
        })?;
        let mut stderr = child.stderr.take().ok_or_else(|| {
            YtbError::StreamResolution("yt-dlp stderr pipe を取得できません".to_string())
        })?;
        let open_pipes = Arc::new(AtomicUsize::new(2));
        let stdout_guard = PipeCloseGuard {
            open_pipes: Arc::clone(&open_pipes),
            cancel: self.cancel.clone(),
        };
        let stderr_guard = PipeCloseGuard {
            open_pipes: Arc::clone(&open_pipes),
            cancel: self.cancel.clone(),
        };
        let stdout_reader = std::thread::spawn(move || {
            let _guard = stdout_guard;
            let mut output = Vec::new();
            stdout.read_to_end(&mut output).map(|_| output)
        });
        let stderr_reader = std::thread::spawn(move || {
            let _guard = stderr_guard;
            let mut output = Vec::new();
            stderr.read_to_end(&mut output).map(|_| output)
        });
        let status = wait_for_child_exit(&mut child, &open_pipes, self.cancel.as_ref())?;
        let stdout = stdout_reader
            .join()
            .map_err(|_| {
                YtbError::StreamResolution("yt-dlp stdout 読み取りに失敗しました".to_string())
            })?
            .map_err(|error| {
                YtbError::StreamResolution(format!("yt-dlp stdout を読めません: {error}"))
            })?;
        let stderr = stderr_reader
            .join()
            .map_err(|_| {
                YtbError::StreamResolution("yt-dlp stderr 読み取りに失敗しました".to_string())
            })?
            .map_err(|error| {
                YtbError::StreamResolution(format!("yt-dlp stderr を読めません: {error}"))
            })?;
        let output = std::process::Output {
            status,
            stdout,
            stderr,
        };
        *crate::sync::lock_or_recover(&self.diagnostics) = extract_ytdl_diagnostics(&output.stderr);
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail =
                if stderr.contains("403") || stderr.to_ascii_lowercase().contains("forbidden") {
                    "HTTP 403"
                } else {
                    "yt-dlp 側エラー"
                };
            return Err(YtbError::StreamResolution(format!(
                "ストリーム解決に失敗しました（{detail}、exit status: {}）",
                output.status
            )));
        }
        let manifest = parse_stream_manifest(&output.stdout, url, format_expression, args)?;
        validate_resolved_manifest_urls(&manifest)?;
        Ok(manifest)
    }
}

fn wait_for_child_exit(
    child: &mut Child,
    open_pipes: &AtomicUsize,
    cancel: Option<&CancelToken>,
) -> Result<ExitStatus, YtbError> {
    let Some(token) = cancel else {
        return child.wait().map_err(|error| {
            let _ = child.kill();
            let _ = child.wait();
            YtbError::StreamResolution(format!("yt-dlp の終了状態を取得できません: {error}"))
        });
    };
    loop {
        let observed_epoch = token.epoch();
        if token.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(YtbError::StreamResolution(
                "yt-dlp 解決がキャンセルされました".to_string(),
            ));
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                // パイプ EOF 到達後はカーネル側の終了反映まで極短待機し、通常時はパイプ EOF または
                // CancelToken::cancel() で即起床する。外部 AtomicBool 互換のため上限 20ms で再点検する。
                let wait_slice = if open_pipes.load(Ordering::Acquire) == 0 {
                    Duration::from_millis(2)
                } else {
                    Duration::from_millis(20)
                };
                token.wait_for_change_or_timeout(observed_epoch, wait_slice);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(YtbError::StreamResolution(format!(
                    "yt-dlp の終了状態を取得できません: {error}"
                )));
            }
        }
    }
}

fn extract_ytdl_diagnostics(stderr: &[u8]) -> Vec<YtdlDiagnostic> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter_map(|line| {
            let level = if line.contains("ERROR:") {
                "error"
            } else if line.contains("WARNING:") {
                "warn"
            } else {
                return None;
            };
            let mut text = redact_ytdl_sensitive_text(line);
            text.push('\n');
            Some(YtdlDiagnostic {
                level: level.to_string(),
                text,
            })
        })
        .collect()
}

pub(crate) use crate::error::{redact_manifest_error_text, redact_ytdl_sensitive_text};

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

fn split_mpv_list(input: &str) -> Vec<String> {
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

fn validate_resolved_manifest_urls(manifest: &StreamManifest) -> Result<(), YtbError> {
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
        if codec_present(&root, "vcodec") {
            video = Some(source.clone());
        }
        if codec_present(&root, "acodec") {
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
    let is_live = derive_is_live(
        root.get("is_live").and_then(Value::as_bool),
        root.get("live_status").and_then(Value::as_str),
        duration_seconds,
    );
    let manifest = StreamManifest {
        original_url: original_url.to_string(),
        title: root
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        duration_seconds,
        is_live,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p3_ytdl_001_raw_options_expand_extractor_args_and_verbose() {
        assert_eq!(
            expand_ytdl_raw_options("extractor-args=youtube:po_token=TOKEN_VALUE"),
            vec![
                "--extractor-args".to_string(),
                "youtube:po_token=TOKEN_VALUE".to_string()
            ]
        );
        assert_eq!(expand_ytdl_raw_options("verbose="), vec!["--verbose"]);
        assert_eq!(
            expand_ytdl_raw_options("cookies=C:\\\\tmp\\\\cookies.txt,extractor-args=youtube:x=1"),
            vec![
                "--cookies",
                "C:\\tmp\\cookies.txt",
                "--extractor-args",
                "youtube:x=1"
            ]
        );
    }

    #[test]
    fn p3_ytdl_002_requested_formats_become_separated_manifest() {
        let json = serde_json::json!({
            "title": "video title",
            "duration": 12.5,
            "format_id": "137+140",
            "http_headers": {"User-Agent": "UA"},
            "requested_formats": [
                {
                    "url": "https://video.example/expire=10?x=1",
                    "format_id": "137",
                    "protocol": "https",
                    "ext": "mp4",
                    "vcodec": "avc1",
                    "acodec": "none",
                    "width": 1920,
                    "height": 1080,
                    "fps": 30.0,
                    "http_headers": {"User-Agent": "UA", "X-Test": "video"}
                },
                {
                    "url": "https://audio.example/?expire=9",
                    "format_id": "140",
                    "protocol": "https",
                    "ext": "m4a",
                    "vcodec": "none",
                    "acodec": "mp4a.40.2",
                    "http_headers": {"User-Agent": "UA", "X-Test": "audio"}
                }
            ],
            "subtitles": {"en": [{"url": "https://caption.example/en.vtt", "ext": "vtt"}]},
            "automatic_captions": {"ja": [{"url": "https://caption.example/ja.vtt", "ext": "vtt"}]}
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=test",
            "bestvideo+bestaudio",
            vec!["--safe".to_string()],
        )
        .unwrap();
        assert_eq!(manifest.title, "video title");
        assert_eq!(manifest.selected_format_id, "137+140");
        assert_eq!(manifest.video.unwrap().height, Some(1080));
        assert_eq!(manifest.audio.unwrap().format_id, "140");
        assert_eq!(manifest.expires_at_unix, Some(9));
        assert_eq!(manifest.subtitles.len(), 2);
        assert!(manifest.subtitles.iter().any(|track| track.automatic));
    }
    #[test]
    fn p3_sec_001_resolution_args_end_options_before_url() {
        let resolver = YtdlResolver::new(YtdlOptions::default());
        let args = resolver.resolution_args("https://youtu.be/-abc", "best");
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(args[separator + 1], "https://youtu.be/-abc");
    }

    /// ytb-core が組み立てる `js-runtimes="deno:<path>"` 要素が、空白・カンマ・バックスラッシュ・
    /// コロンを含む Windows パス（UNC 含む）でも 1 引数のまま `--js-runtimes` へ往復展開されること（Issue #513）。
    #[test]
    fn issue_513_raw_options_round_trip_js_runtimes_windows_paths() {
        let raw = r#"extractor-args=youtube:po_token=web.gvs+TOKEN,js-runtimes="deno:C:\Program Files\a,b\deno dir\deno.exe""#;
        assert_eq!(
            expand_ytdl_raw_options(raw),
            vec![
                "--extractor-args",
                "youtube:po_token=web.gvs+TOKEN",
                "--js-runtimes",
                r"deno:C:\Program Files\a,b\deno dir\deno.exe",
            ]
        );
        assert_eq!(
            expand_ytdl_raw_options(r#"js-runtimes="deno:\\server\share\x\,y\deno.exe""#),
            vec!["--js-runtimes", r"deno:\\server\share\x\,y\deno.exe"]
        );
        assert_eq!(
            expand_ytdl_raw_options(r#"js-runtimes="deno:/opt/deno dir/a,b:c/deno""#),
            vec!["--js-runtimes", "deno:/opt/deno dir/a,b:c/deno"]
        );

        // resolution_args でも 1 引数のまま URL 区切り `--` より前へ並ぶ
        let resolver = YtdlResolver::new(YtdlOptions {
            raw_options: vec![raw.to_string()],
            ..YtdlOptions::default()
        });
        let args = resolver.resolution_args("https://youtu.be/abc", "best");
        let pos = args.iter().position(|a| a == "--js-runtimes").unwrap();
        assert_eq!(
            args[pos + 1],
            r"deno:C:\Program Files\a,b\deno dir\deno.exe"
        );
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        assert!(pos < separator);
    }

    #[test]
    fn p3_sec_002_non_http_stream_manifest_is_rejected() {
        let json = serde_json::json!({
            "title": "bad", "duration": 1.0, "url": "file:///etc/passwd",
            "vcodec": "none", "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=test",
            "best",
            vec![],
        )
        .unwrap();
        assert!(validate_resolved_manifest_urls(&manifest).is_err());
    }

    #[test]
    fn p9_ytdl_001_error_and_warning_lines_become_diagnostics() {
        let diagnostics = extract_ytdl_diagnostics(
            b"WARNING: unable to download\nERROR: [youtube] abc: Private video\nINFO: ignored\n",
        );
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].level, "warn");
        assert_eq!(diagnostics[0].text, "WARNING: unable to download\n");
        assert_eq!(diagnostics[1].level, "error");
        assert_eq!(diagnostics[1].text, "ERROR: [youtube] abc: Private video\n");
    }

    #[test]
    fn p9_sec_ytdl_001_sensitive_query_and_header_values_are_redacted() {
        let redacted = redact_ytdl_sensitive_text(
            "ERROR: https://x.test/v?po_token=SECRET_TOKEN&id=1 Cookie: SESSION=SECRET authorization: Bearer SECRET",
        );
        assert!(!redacted.contains("SECRET_TOKEN"));
        assert!(!redacted.contains("SESSION=SECRET"));
        assert!(!redacted.contains("Bearer SECRET"));
        assert!(redacted.contains("po_token=<redacted>"));
    }

    #[test]
    fn p9_sec_ytdl_002_quoted_dictionary_bearer_and_userinfo_values_are_redacted() {
        let quoted = redact_ytdl_sensitive_text("ERROR: po_token=\"SECRET\" id=1");
        assert_eq!(quoted, "ERROR: po_token=\"<redacted>\" id=1");

        let dictionary =
            redact_ytdl_sensitive_text("WARNING: {'Cookie': 'SID=SECRET; __Secure-1PSID=SECRET'}");
        assert_eq!(dictionary, "WARNING: {'Cookie': '<redacted>'}");

        let authorization =
            redact_ytdl_sensitive_text("ERROR: {\"Authorization\": \"Bearer ya29.SECRET\"}");
        assert_eq!(authorization, "ERROR: {\"Authorization\": \"<redacted>\"}");

        let userinfo =
            redact_ytdl_sensitive_text("ERROR: https://user:SECRET@proxy.example.com:8080/path");
        assert_eq!(
            userinfo,
            "ERROR: https://user:<redacted>@proxy.example.com:8080/path"
        );
    }

    #[test]
    fn p9_sec_ytdl_003_diagnostic_reason_text_is_not_over_redacted() {
        let unauthorized = redact_ytdl_sensitive_text(
            "ERROR: [youtube] abc123: HTTP Error 401: Unauthorized: Private video",
        );
        assert_eq!(
            unauthorized,
            "ERROR: [youtube] abc123: HTTP Error 401: Unauthorized: Private video"
        );
        let po_token_notice =
            redact_ytdl_sensitive_text("WARNING: [youtube] abc123: GVS PO Token: fallback");
        assert_eq!(
            po_token_notice,
            "WARNING: [youtube] abc123: GVS PO Token: fallback"
        );
    }

    #[test]
    fn p9_ytdl_002_auto_translated_captions_with_tlang_are_filtered_out() {
        let json = serde_json::json!({
            "title": "video",
            "duration": 10.0,
            "url": "https://video.example/v.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "subtitles": {
                "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=en&fmt=vtt", "ext": "vtt"}],
                "ja": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja&tlang=ja&fmt=vtt", "ext": "vtt"}]
            },
            "automatic_captions": {
                "en-orig": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&fmt=vtt", "ext": "vtt"}],
                "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&fmt=vtt", "ext": "vtt"}],
                "ab": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang=ab&fmt=vtt", "ext": "vtt"}],
                "zu": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang=zu&fmt=vtt", "ext": "vtt"}]
            }
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=abc",
            "best",
            vec![],
        )
        .unwrap();
        let langs: Vec<(&str, bool)> = manifest
            .subtitles
            .iter()
            .map(|s| (s.language.as_str(), s.automatic))
            .collect();
        assert_eq!(
            langs,
            vec![
                ("ja", false),
                ("en", false),
                ("en", true),
                ("en-orig", true)
            ]
        );
    }

    #[test]
    fn issue_439_parse_subtitles_matches_prefetch_order_and_filtering() {
        let json = serde_json::json!({
            "title": "video",
            "duration": 10.0,
            "url": "https://video.example/v.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "subtitles": {
                "": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=empty&fmt=vtt", "ext": "vtt"}],
                "es\n": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=es&fmt=vtt", "ext": "vtt"}],
                "de": [{"url": "", "ext": "vtt"}],
                "fr": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=fr&fmt=vtt", "ext": "vtt"}],
                "en-US": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=en-US&fmt=vtt", "ext": "vtt"}],
                "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=en&fmt=vtt", "ext": "vtt"}],
                "ja-JP": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja-JP&fmt=vtt", "ext": "vtt"}],
                "ja": [{"url": "https://www.youtube.com/api/timedtext?v=abc&lang=ja&tlang=ja&fmt=vtt", "ext": "vtt"}]
            },
            "automatic_captions": {
                "fr": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=fr&fmt=vtt", "ext": "vtt"}],
                "en": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&fmt=vtt", "ext": "vtt"}],
                "ja": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=ja&fmt=vtt", "ext": "vtt"}],
                "ko": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang=&fmt=vtt", "ext": "vtt"}],
                "zh": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&TLANG=zh&fmt=vtt", "ext": "vtt"}],
                "ru": [{"url": "https://www.youtube.com/api/timedtext?v=abc&caps=asr&lang=en&tlang#frag", "ext": "vtt"}]
            }
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=abc",
            "best",
            vec![],
        )
        .unwrap();
        let langs: Vec<(&str, bool)> = manifest
            .subtitles
            .iter()
            .map(|s| (s.language.as_str(), s.automatic))
            .collect();
        assert_eq!(
            langs,
            vec![
                ("ja", false),
                ("ja-JP", false),
                ("en", false),
                ("en-US", false),
                ("fr", false),
                ("ja", true),
                ("en", true),
                ("fr", true),
            ]
        );
        let tracks = crate::subtitle::subtitle_tracks_from_streams(&manifest.subtitles);
        let track_summary: Vec<(u64, &str, bool)> = tracks
            .iter()
            .map(|t| (t.id, t.language.as_str(), t.automatic))
            .collect();
        assert_eq!(
            track_summary,
            vec![
                (1, "ja", false),
                (2, "ja-JP", false),
                (3, "en", false),
                (4, "en-US", false),
                (5, "fr", false),
                (6, "ja", true),
                (7, "en", true),
                (8, "fr", true),
            ]
        );
    }

    #[test]
    fn issue_439_parse_validate_and_tracks_fallback_and_ascii_key_order() {
        // 生の JSON 文字列で "en" を "EN" より先、さらに非 WebVTT の非 HTTP URL・不正ヘッダ・空ホストを混在させる
        let raw_json = r#"{
            "title": "video",
            "duration": 10.0,
            "url": "https://video.example/v.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "subtitles": {
                "live_chat": [
                    {"url": "file:///unused-live-chat.json3", "ext": "json3", "http_headers": {"Bad Header": "x"}}
                ],
                "ja": [
                    {"url": "file:///ja.srv3", "ext": "srv3"},
                    {"url": "https://caption.example/ja-bad-hdr.vtt", "ext": "vtt", "http_headers": {"Bad Header": "x"}},
                    {"url": "https://caption.example/ja-crlf.vtt", "ext": "vtt", "http_headers": {"X-Test": "bad\r\nval"}},
                    {"url": "https://caption.example/ja-ok.vtt", "ext": "vtt", "http_headers": {"User-Agent": "ytb-test"}}
                ],
                "en": [
                    {"url": "https://caption.example/en-lower.vtt", "ext": "vtt"}
                ],
                "EN": [
                    {"url": "https://caption.example/EN-upper.vtt", "ext": "vtt"}
                ],
                "FR": [
                    {"url": "https:///broken-upper.vtt", "ext": "vtt"}
                ],
                "fr": [
                    {"url": "https://caption.example/fr-fallback.vtt", "ext": "vtt"}
                ],
                "de": [
                    {"url": "https:///broken.vtt", "ext": "vtt"},
                    {"url": "file:///de-local.vtt", "ext": "vtt"}
                ]
            }
        }"#;
        let manifest = parse_stream_manifest(
            raw_json.as_bytes(),
            "https://www.youtube.com/watch?v=abc",
            "best",
            vec![],
        )
        .unwrap();
        // parse_subtitles 段階で不正候補が個別除外済みのため loadfile 全体検証が成功する
        validate_resolved_manifest_urls(&manifest)
            .expect("正常な第 2 候補へのフォールバック後に検証通過すること");

        let manifest_summary: Vec<(&str, &str)> = manifest
            .subtitles
            .iter()
            .map(|s| (s.language.as_str(), s.url.as_str()))
            .collect();
        assert_eq!(
            manifest_summary,
            vec![
                ("ja", "https://caption.example/ja-ok.vtt"),
                // ASCII 辞書順（BTreeMap 相当）により "EN" が "en" より先勝ち採用されること
                ("EN", "https://caption.example/EN-upper.vtt"),
                // "FR" が空ホスト URL で全候補失敗した場合は "fr" へフォールバックすること（"de" 除外で ID ずれなし）
                ("fr", "https://caption.example/fr-fallback.vtt"),
            ]
        );

        let tracks = crate::subtitle::subtitle_tracks_from_streams(&manifest.subtitles);
        let summary: Vec<(u64, &str)> =
            tracks.iter().map(|t| (t.id, t.language.as_str())).collect();
        assert_eq!(summary, vec![(1, "ja"), (2, "EN"), (3, "fr")]);

        // 空ホスト URL の動画本体は validate_resolved_manifest_urls で拒否されること
        let bad_host_video = serde_json::json!({
            "title": "bad",
            "duration": 1.0,
            "url": "https:///broken.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a"
        });
        let bad_manifest = parse_stream_manifest(
            serde_json::to_vec(&bad_host_video).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=bad",
            "best",
            vec![],
        )
        .unwrap();
        assert!(validate_resolved_manifest_urls(&bad_manifest).is_err());

        // 128 件を超える字幕言語が JSON に含まれても MAX_SUBTITLE_TRACKS で切り詰められること
        let mut many_subs = serde_json::Map::new();
        for idx in 0..(MAX_SUBTITLE_TRACKS + 10) {
            many_subs.insert(
                format!("lang-{idx:03}"),
                serde_json::json!([{
                    "url": format!("https://caption.example/{idx}.vtt"),
                    "ext": "vtt"
                }]),
            );
        }
        let many_json = serde_json::json!({
            "title": "many",
            "duration": 10.0,
            "url": "https://video.example/v.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "subtitles": many_subs
        });
        let many_manifest = parse_stream_manifest(
            serde_json::to_vec(&many_json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=many",
            "best",
            vec![],
        )
        .unwrap();
        assert_eq!(many_manifest.subtitles.len(), MAX_SUBTITLE_TRACKS);
        assert_eq!(
            many_manifest.subtitles.first().unwrap().language,
            "lang-000"
        );
        assert_eq!(
            many_manifest.subtitles.last().unwrap().language,
            format!("lang-{:03}", MAX_SUBTITLE_TRACKS - 1)
        );
    }

    #[test]
    fn live_01_stream_manifest_derives_is_live_from_ytdlp_metadata() {
        // 1. DVR 窓尺（duration > 0）があっても is_live == true ならライブ扱い
        let dvr_live = serde_json::json!({
            "title": "DVR Live",
            "duration": 7200.0,
            "is_live": true,
            "url": "https://manifest.example/live.m3u8",
            "vcodec": "avc1",
            "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&dvr_live).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=live1",
            "best",
            vec![],
        )
        .unwrap();
        assert!(manifest.is_live);

        // 2. is_live フィールドがなくても live_status == "is_live" ならライブ扱い
        let status_live = serde_json::json!({
            "title": "Status Live",
            "duration": 3600.0,
            "live_status": "is_live",
            "url": "https://manifest.example/live2.m3u8",
            "vcodec": "avc1",
            "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&status_live).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=live2",
            "best",
            vec![],
        )
        .unwrap();
        assert!(manifest.is_live);

        // 3. 明示的に was_live / is_live=false なら duration=0 でも非ライブ
        let was_live = serde_json::json!({
            "title": "Archive",
            "duration": 0.0,
            "is_live": false,
            "live_status": "was_live",
            "url": "https://video.example/vod.mp4",
            "vcodec": "avc1",
            "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&was_live).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=vod1",
            "best",
            vec![],
        )
        .unwrap();
        assert!(!manifest.is_live);

        // 4. 両者未指定時は duration_seconds <= 0.0 へフォールバック
        let fallback_live = serde_json::json!({
            "title": "Unknown Duration",
            "url": "https://manifest.example/live3.m3u8",
            "vcodec": "avc1",
            "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&fallback_live).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=live3",
            "best",
            vec![],
        )
        .unwrap();
        assert!(manifest.is_live);
    }

    #[test]
    fn cancel_token_wakes_waiters_immediately_and_supports_external_atomic() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());
        assert!(!token.wait_timeout(Duration::from_millis(15)));

        let trigger = token.clone();
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            trigger.cancel();
        });
        assert!(token.wait_timeout(Duration::from_secs(2)));
        assert!(token.is_cancelled());
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "CancelToken::cancel() で Condvar 待機が即起床すること"
        );
        handle.join().unwrap();

        // 既にキャンセル済みなら wait_cancelled は即座に戻る
        token.wait_cancelled();

        // 外部 Arc<AtomicBool> ラップ時も cancel 反映を検知して起床できる
        let external = Arc::new(AtomicBool::new(false));
        let wrapped = CancelToken::from_atomic(Arc::clone(&external));
        let ext_trigger = Arc::clone(&external);
        let ext_handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            ext_trigger.store(true, Ordering::Release);
        });
        assert!(wrapped.wait_timeout(Duration::from_secs(2)));
        assert!(wrapped.is_cancelled());
        assert!(Arc::ptr_eq(&wrapped.as_atomic(), &external));
        ext_handle.join().unwrap();
    }

    #[test]
    fn ytdl_resolver_pre_cancelled_token_returns_before_spawning() {
        let token = CancelToken::new();
        token.cancel();
        let resolver = YtdlResolver::with_cancel_token(
            YtdlOptions {
                enabled: true,
                executable: "nonexistent-yt-dlp-binary-for-cancel-test".to_string(),
                ..YtdlOptions::default()
            },
            token,
        );
        let err = resolver
            .resolve("https://www.youtube.com/watch?v=test", "best")
            .unwrap_err();
        assert!(
            err.to_string().contains("キャンセル"),
            "事前キャンセル時はプロセス起動せずキャンセルエラーになること: {err}"
        );
    }

    #[test]
    fn wait_for_child_exit_completes_with_wait_and_cancels_promptly() {
        // 1. キャンセルなし経路（child.wait() 直接待機）
        #[cfg(windows)]
        let mut quick_child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("quick child spawn");
        #[cfg(not(windows))]
        let mut quick_child = Command::new("true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("quick child spawn");
        let open_pipes = AtomicUsize::new(0);
        let status = wait_for_child_exit(&mut quick_child, &open_pipes, None).expect("child wait");
        assert!(status.success());

        // 2. CancelToken 経路での即座のキャンセル・プロセス終了
        #[cfg(windows)]
        let mut slow_child = Command::new("ping")
            .args(["-n", "10", "127.0.0.1"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("slow child spawn");
        #[cfg(not(windows))]
        let mut slow_child = Command::new("sleep")
            .arg("10")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("slow child spawn");
        let token = CancelToken::new();
        let cancel_trigger = token.clone();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel_trigger.cancel();
        });
        let started = Instant::now();
        let slow_open_pipes = AtomicUsize::new(2);
        let err = wait_for_child_exit(&mut slow_child, &slow_open_pipes, Some(&token)).unwrap_err();
        cancel_thread.join().unwrap();
        assert!(err.to_string().contains("キャンセル"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "CancelToken で長時間プロセスが即座に打ち切られること"
        );
    }
}
