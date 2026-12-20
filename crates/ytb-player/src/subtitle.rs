use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use ffmpeg_next as ffmpeg;
use fontdue::{Font, FontSettings, Metrics};

use crate::error::YtbError;
use crate::model::{RgbaFrame, SubtitleStream};

const MAX_SUBTITLE_BYTES: u64 = 8 * 1024 * 1024;
/// `ytb-core` 側の `MAX_IPC_MANIFEST_SUBTITLE_TRACKS` と揃えた字幕トラック数上限。
pub const MAX_SUBTITLE_TRACKS: usize = 128;

/// WebVTT の 1 キュー。テキストは表示行へ分解済みとする。
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleCue {
    pub start_seconds: f64,
    pub end_seconds: f64,
    pub lines: Vec<String>,
}

impl SubtitleCue {
    pub fn contains(&self, seconds: f64) -> bool {
        self.start_seconds <= seconds && seconds < self.end_seconds
    }
}

#[derive(Debug)]
enum SubtitleTrackState {
    NotLoaded,
    Loading,
    Loaded(Vec<SubtitleCue>),
    Failed,
}

/// 再生中に選択できる WebVTT 字幕トラック。
/// 本文は選択時だけ取得し、取得結果を全複製で共有する。
#[derive(Debug, Clone)]
pub struct SubtitleTrack {
    pub id: u64,
    pub language: String,
    pub automatic: bool,
    source: SubtitleStream,
    state: Arc<(Mutex<SubtitleTrackState>, Condvar)>,
}

impl SubtitleTrack {
    pub(crate) fn new(id: u64, source: SubtitleStream) -> Self {
        Self {
            id,
            language: source.language.clone(),
            automatic: source.automatic,
            source,
            state: Arc::new((Mutex::new(SubtitleTrackState::NotLoaded), Condvar::new())),
        }
    }

    /// 必要なトラックだけを取得して検証する。成功したかを返し、
    /// 取得失敗と不正な WebVTT は後続の自動選択対象から外す。
    pub fn ensure_loaded(&self) -> bool {
        self.ensure_loaded_with_cancel(None)
    }

    pub fn ensure_loaded_with_cancel(&self, cancel: Option<&Arc<AtomicBool>>) -> bool {
        let (state_lock, state_changed) = &*self.state;
        let mut state = crate::sync::lock_or_recover(state_lock);
        loop {
            match &*state {
                SubtitleTrackState::Loaded(_) => return true,
                SubtitleTrackState::Failed => return false,
                SubtitleTrackState::NotLoaded => {
                    *state = SubtitleTrackState::Loading;
                    break;
                }
                SubtitleTrackState::Loading => {
                    if is_cancelled(cancel) {
                        return false;
                    }
                    let (next_state, _) = crate::sync::wait_timeout_or_recover(
                        state_changed,
                        state,
                        Duration::from_millis(20),
                    );
                    state = next_state;
                }
            }
        }
        drop(state);

        if is_cancelled(cancel) {
            self.reset_not_loaded();
            return false;
        }
        let result = std::thread::scope(|scope| {
            let source = self.source.clone();
            match scope
                .spawn(move || {
                    fetch_subtitle_text(&source, cancel).and_then(|text| parse_webvtt(&text))
                })
                .join()
            {
                Ok(result) => result,
                Err(panic) => {
                    self.finish_load(SubtitleTrackState::Failed);
                    std::panic::resume_unwind(panic)
                }
            }
        });
        if is_cancelled(cancel) {
            self.reset_not_loaded();
            return false;
        }
        match result {
            Ok(cues) => {
                self.finish_load(SubtitleTrackState::Loaded(cues));
                true
            }
            Err(error) => {
                tracing::warn!(%error, language = %self.language, "WebVTT 字幕を読み込めません");
                self.finish_load(SubtitleTrackState::Failed);
                false
            }
        }
    }

    fn finish_load(&self, next_state: SubtitleTrackState) {
        let (state_lock, state_changed) = &*self.state;
        *crate::sync::lock_or_recover(state_lock) = next_state;
        state_changed.notify_all();
    }

    fn reset_not_loaded(&self) {
        self.finish_load(SubtitleTrackState::NotLoaded);
    }

    pub fn is_failed(&self) -> bool {
        matches!(
            &*crate::sync::lock_or_recover(&self.state.0),
            SubtitleTrackState::Failed
        )
    }

    /// 明示的な再選択に備えて失敗状態だけを未取得へ戻す。
    pub fn reset_failed(&self) {
        let mut state = crate::sync::lock_or_recover(&self.state.0);
        if matches!(*state, SubtitleTrackState::Failed) {
            *state = SubtitleTrackState::NotLoaded;
        }
    }

    /// 指定時刻に有効な全キューの表示行を返す。未取得または失敗時は空列を返す。
    pub fn lines_at(&self, seconds: f64) -> Vec<String> {
        let state = crate::sync::lock_or_recover(&self.state.0);
        let SubtitleTrackState::Loaded(cues) = &*state else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        for cue in cues.iter().filter(|cue| cue.contains(seconds)) {
            for line in &cue.lines {
                if lines.last() != Some(line) {
                    lines.push(line.clone());
                }
            }
        }
        lines
    }
}

fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire))
}

/// `ytb-core` の `load-manifest` 側と一致する字幕言語優先度（`ja` < `en` < その他）。
pub(crate) fn subtitle_lang_priority(language: &str) -> u8 {
    let lower = language.to_ascii_lowercase();
    if lower == "ja" || lower.starts_with("ja-") || lower.starts_with("ja_") {
        0
    } else if lower == "en" || lower.starts_with("en-") || lower.starts_with("en_") {
        1
    } else {
        2
    }
}

/// 字幕 URL が制御文字を含まない `http://` または `https://` であり、ホスト部（authority）が
/// 非空であることを検証する（`ytb-core/src/mpv/prefetch.rs::validate_stream_url` のホスト判定と一致）。
pub(crate) fn is_valid_subtitle_http_url(url: &str) -> bool {
    if url.chars().any(char::is_control) {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    !authority.is_empty()
}

/// yt-dlp / load-manifest の字幕候補から WebVTT だけを選び、正規化・重複排除・整列・上限適用して
/// 再生用トラックへ変換する。ネットワーク取得はここでは行わず、選択されたトラックの `ensure_loaded` で行う。
pub fn subtitle_tracks_from_streams(streams: &[SubtitleStream]) -> Vec<SubtitleTrack> {
    let mut seen = HashSet::<(String, bool)>::new();
    let mut selected = Vec::<&SubtitleStream>::new();
    for stream in streams {
        if stream.language.trim().is_empty() || stream.language.chars().any(char::is_control) {
            continue;
        }
        if !is_valid_subtitle_http_url(&stream.url) || !is_webvtt_stream(stream) {
            continue;
        }
        let dedup_key = (stream.language.to_ascii_lowercase(), stream.automatic);
        if seen.contains(&dedup_key) {
            continue;
        }
        if !stream
            .headers
            .iter()
            .all(|(name, value)| is_valid_header(name, value))
        {
            continue;
        }
        seen.insert(dedup_key);
        selected.push(stream);
    }
    selected.sort_by(|a, b| {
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
    selected.truncate(MAX_SUBTITLE_TRACKS);
    selected
        .into_iter()
        .enumerate()
        .map(|(index, stream)| SubtitleTrack::new((index + 1) as u64, stream.clone()))
        .collect()
}

pub(crate) fn is_webvtt_stream(stream: &SubtitleStream) -> bool {
    stream.extension.eq_ignore_ascii_case("vtt")
        || stream
            .url
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .ends_with(".vtt")
}

struct AvDictionaryGuard {
    ptr: *mut ffmpeg::sys::AVDictionary,
}

impl AvDictionaryGuard {
    fn new() -> Self {
        Self {
            ptr: ptr::null_mut(),
        }
    }

    fn set(&mut self, key: &str, value: &str) -> Result<(), YtbError> {
        let key = CString::new(key).map_err(|error| {
            YtbError::StreamResolution(format!("字幕 HTTP オプション名が不正です: {error}"))
        })?;
        let value = CString::new(value).map_err(|error| {
            YtbError::StreamResolution(format!("字幕 HTTP オプション値が不正です: {error}"))
        })?;
        // SAFETY: `&mut self.ptr` は有効な `AVDictionary*` 格納先、`key` / `value` は NUL 終端済み `CString`
        // （FFmpeg 側で内部複製されるため呼び出し後解放可）。確保された辞書は `Drop` で必ず `av_dict_free` する。
        let result =
            unsafe { ffmpeg::sys::av_dict_set(&mut self.ptr, key.as_ptr(), value.as_ptr(), 0) };
        if result < 0 {
            return Err(avio_error("字幕 HTTP オプションを設定できません", result));
        }
        Ok(())
    }

    fn as_mut_ptr(&mut self) -> *mut *mut ffmpeg::sys::AVDictionary {
        &mut self.ptr
    }
}

impl Drop for AvDictionaryGuard {
    fn drop(&mut self) {
        // SAFETY: `&mut self.ptr` は本ガード所有の `AVDictionary*`（NULL を含む）であり、
        // `av_dict_free` は NULL を安全に無視し、非 NULL を解放後 NULL クリアする。
        unsafe {
            ffmpeg::sys::av_dict_free(&mut self.ptr);
        }
    }
}

struct AvioContextGuard {
    ptr: *mut ffmpeg::sys::AVIOContext,
}

impl AvioContextGuard {
    fn new(ptr: *mut ffmpeg::sys::AVIOContext) -> Self {
        Self { ptr }
    }
}

impl Drop for AvioContextGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` は `avio_open2` で開いた本ガード所有の非 null `AVIOContext*` であり、
            // `Drop` で 1 回だけ閉じて NULL クリアする。
            unsafe {
                ffmpeg::sys::avio_closep(&mut self.ptr);
            }
        }
    }
}

fn avio_error(message: &str, code: i32) -> YtbError {
    YtbError::StreamResolution(format!("{message}: {}", ffmpeg::Error::from(code)))
}

fn cancelled_error() -> YtbError {
    YtbError::StreamResolution("WebVTT 字幕の読み込みがキャンセルされました".to_string())
}

fn fetch_subtitle_text(
    stream: &SubtitleStream,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<String, YtbError> {
    if !(stream.url.starts_with("https://") || stream.url.starts_with("http://")) {
        return Err(YtbError::StreamResolution(
            "字幕 URL は http/https だけを受理します".to_string(),
        ));
    }
    for (name, value) in &stream.headers {
        if !is_valid_header(name, value) {
            return Err(YtbError::StreamResolution(format!(
                "字幕 HTTP ヘッダ {name} が不正です"
            )));
        }
    }

    ffmpeg::init()?;
    let url = CString::new(stream.url.as_str()).map_err(|error| {
        YtbError::StreamResolution(format!("字幕 URL に NUL 文字が含まれています: {error}"))
    })?;
    let mut options = AvDictionaryGuard::new();
    options.set("rw_timeout", "10000000")?;
    let headers = stream
        .headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect::<String>();
    if !headers.is_empty() {
        options.set("headers", &headers)?;
    }

    let interrupt = cancel.map(|cancel| {
        let cancel = Arc::clone(cancel);
        ffmpeg::util::interrupt::new(Box::new(move || cancel.load(Ordering::Acquire)))
    });
    let interrupt_ptr = interrupt.as_ref().map_or(ptr::null(), |interrupt| {
        &interrupt.interrupt as *const ffmpeg::sys::AVIOInterruptCB
    });
    let mut avio_ptr = ptr::null_mut();
    // SAFETY: `&mut avio_ptr` は有効な出力先、`url` は NUL 終端済み `CString`、
    // `interrupt_ptr` は `interrupt`（本関数終了まで生存）または NULL、`options` は有効な `AVDictionary**`。
    // 成功時に得た `avio_ptr` の所有権は直後に `AvioContextGuard` へ移して必ず解放する。
    let open_result = unsafe {
        ffmpeg::sys::avio_open2(
            &mut avio_ptr,
            url.as_ptr(),
            ffmpeg::sys::AVIO_FLAG_READ,
            interrupt_ptr,
            options.as_mut_ptr(),
        )
    };
    if open_result < 0 {
        if is_cancelled(cancel) {
            return Err(cancelled_error());
        }
        return Err(avio_error("WebVTT 字幕を取得できません", open_result));
    }
    let avio = AvioContextGuard::new(avio_ptr);

    let http_code_key = c"http_code";
    let mut http_code = 0_i64;
    // SAFETY: `avio.ptr` は `avio_open2` 成功済みの有効な `AVIOContext*`（先頭 `AVClass` あり）、
    // `http_code_key` は NUL 終端済み `CString`、`&mut http_code` は有効な出力先。
    let http_code_result = unsafe {
        ffmpeg::sys::av_opt_get_int(avio.ptr.cast(), http_code_key.as_ptr(), 0, &mut http_code)
    };
    if http_code_result >= 0 && http_code >= 400 {
        return Err(YtbError::StreamResolution(format!(
            "WebVTT 字幕の HTTP ステータスがエラーです: {http_code}"
        )));
    }

    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        if is_cancelled(cancel) {
            return Err(cancelled_error());
        }
        // SAFETY: `avio.ptr` は `avio` ガードが生存する有効な `AVIOContext*`、
        // `chunk` は 8192 バイトの書き込み可能バッファで長さは `i32` に収まる。
        let read =
            unsafe { ffmpeg::sys::avio_read(avio.ptr, chunk.as_mut_ptr(), chunk.len() as i32) };
        if read == 0 || read == ffmpeg::sys::AVERROR_EOF {
            break;
        }
        if read < 0 {
            if is_cancelled(cancel) {
                return Err(cancelled_error());
            }
            return Err(avio_error("WebVTT 字幕を読めません", read));
        }
        if bytes.len() as u64 + read as u64 > MAX_SUBTITLE_BYTES {
            return Err(YtbError::StreamResolution(
                "WebVTT 字幕がサイズ上限を超えています".to_string(),
            ));
        }
        bytes.extend_from_slice(&chunk[..read as usize]);
    }
    if is_cancelled(cancel) {
        return Err(cancelled_error());
    }
    String::from_utf8(bytes).map_err(|error| {
        YtbError::StreamResolution(format!("WebVTT 字幕が UTF-8 ではありません: {error}"))
    })
}

pub(crate) fn is_valid_header(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        && !value.chars().any(char::is_control)
}

/// WebVTT 本文をキュー列へ変換する。cue settings と inline tag は表示へ使わない。
pub fn parse_webvtt(input: &str) -> Result<Vec<SubtitleCue>, YtbError> {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    if !text.starts_with("WEBVTT") {
        return Err(YtbError::InvalidInput(
            "WebVTT ヘッダがありません".to_string(),
        ));
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in normalized.split("\n\n").skip(1) {
        parse_cue_block(block, &mut cues);
    }
    if cues.is_empty() {
        return Err(YtbError::InvalidInput(
            "WebVTT に表示可能なキューがありません".to_string(),
        ));
    }
    Ok(cues)
}

fn parse_cue_block(block: &str, cues: &mut Vec<SubtitleCue>) {
    let mut lines = block.lines().filter(|line| !line.trim().is_empty());
    let Some(mut first) = lines.next() else {
        return;
    };
    if first.starts_with("NOTE") || first == "STYLE" || first == "REGION" {
        return;
    }
    if !first.contains("-->") {
        let Some(timing) = lines.next() else {
            return;
        };
        first = timing;
    }
    let Some((start_seconds, end_seconds)) = parse_timing_line(first) else {
        return;
    };
    let text_lines = lines
        .map(|line| decode_entities(&strip_tags(line)))
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if text_lines.is_empty() || end_seconds <= start_seconds {
        return;
    }
    cues.push(SubtitleCue {
        start_seconds,
        end_seconds,
        lines: text_lines,
    });
}

fn parse_timing_line(line: &str) -> Option<(f64, f64)> {
    let mut parts = line.split_whitespace();
    let start = parse_timestamp(parts.next()?)?;
    if parts.next()? != "-->" {
        return None;
    }
    let end = parse_timestamp(parts.next()?)?;
    Some((start, end))
}

fn parse_timestamp(input: &str) -> Option<f64> {
    let parts = input.split(':').collect::<Vec<_>>();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    let hours = if parts.len() == 3 {
        parse_ascii_digits(parts[0])?
    } else {
        0
    };
    let minutes_index = usize::from(parts.len() == 3);
    if parts[minutes_index].len() != 2 {
        return None;
    }
    let minutes = parse_ascii_digits(parts[minutes_index])?;
    let seconds_part = parts[minutes_index + 1];
    let (seconds_text, fraction_text) = seconds_part.split_once('.')?;
    if seconds_text.len() != 2 || fraction_text.len() != 3 {
        return None;
    }
    let seconds = parse_ascii_digits(seconds_text)?;
    let millis = parse_ascii_digits(fraction_text)?;
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    let whole_seconds = hours
        .checked_mul(3600)?
        .checked_add(minutes * 60)?
        .checked_add(seconds)?;
    Some(whole_seconds as f64 + millis as f64 / 1000.0)
}

fn parse_ascii_digits(input: &str) -> Option<u64> {
    if input.is_empty() || !input.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    input.parse().ok()
}

fn strip_tags(line: &str) -> String {
    let mut output = String::new();
    let mut in_tag = false;
    for character in line.chars() {
        match character {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => output.push(character),
            _ => {}
        }
    }
    output
}

fn decode_entities(input: &str) -> String {
    let mut output = String::new();
    let mut rest = input;
    while let Some(ampersand) = rest.find('&') {
        output.push_str(&rest[..ampersand]);
        let entity_start = &rest[ampersand..];
        let Some(semicolon) = entity_start.find(';') else {
            output.push('&');
            rest = &entity_start[1..];
            continue;
        };
        if semicolon > 32 {
            output.push('&');
            rest = &entity_start[1..];
            continue;
        }
        let entity = &entity_start[1..semicolon];
        if let Some(decoded) = decode_entity(entity) {
            output.push_str(&decoded);
            rest = &entity_start[semicolon + 1..];
        } else {
            output.push('&');
            rest = &entity_start[1..];
        }
    }
    output.push_str(rest);
    output
}

fn decode_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => return Some("&".to_string()),
        "lt" => return Some("<".to_string()),
        "gt" => return Some(">".to_string()),
        "quot" => return Some("\"".to_string()),
        "apos" => return Some("'".to_string()),
        "nbsp" => return Some("\u{a0}".to_string()),
        "lrm" => return Some("\u{200e}".to_string()),
        "rlm" => return Some("\u{200f}".to_string()),
        _ => {}
    }
    let (digits, radix) = if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        (hex, 16)
    } else {
        (entity.strip_prefix('#')?, 10)
    };
    if digits.is_empty() || !digits.chars().all(|character| character.is_digit(radix)) {
        return None;
    }
    let value = u32::from_str_radix(digits, radix).ok()?;
    char::from_u32(value).map(|character| character.to_string())
}

/// システムフォントを使う簡易字幕レンダラー。
/// 動画下部へ白文字・黒縁で中央揃え合成する。
pub struct SubtitleRenderer {
    font: Arc<Font>,
}

impl SubtitleRenderer {
    pub fn system_default() -> Result<Self, YtbError> {
        Ok(Self {
            font: shared_system_font()?,
        })
    }

    /// システムフォントを用いて字幕テキストを指定幅で折り返す。
    pub fn wrap_lines(&self, lines: &[String], font_size: f32, max_width: f32) -> Vec<String> {
        wrap_lines(&self.font, lines, font_size, max_width)
    }

    pub fn render(&self, frame: &mut RgbaFrame, lines: &[String]) -> Result<(), YtbError> {
        if lines.is_empty() || frame.width == 0 || frame.height == 0 {
            return Ok(());
        }
        let font_size = (frame.height as f32 / 15.0).clamp(14.0, 42.0);
        let line_metrics = self
            .font
            .horizontal_line_metrics(font_size)
            .ok_or_else(|| YtbError::Render("字幕フォントに行メトリクスがありません".into()))?;
        let max_width = (frame.width as f32 * 0.9).max(1.0);
        let wrapped = wrap_lines(&self.font, lines, font_size, max_width);
        if wrapped.is_empty() {
            return Ok(());
        }
        let line_height = line_metrics.new_line_size.max(font_size * 1.15);
        let bottom_margin = (frame.height as f32 * 0.05).max(4.0);
        let mut baseline = frame.height as f32 - bottom_margin + line_metrics.descent.min(0.0)
            - line_height * (wrapped.len().saturating_sub(1) as f32);
        for line in wrapped {
            let sprites = rasterize_line(&self.font, &line, font_size);
            let width = sprites
                .iter()
                .map(|sprite| sprite.glyph.metrics.advance_width)
                .sum::<f32>();
            let mut pen_x = ((frame.width as f32 - width) / 2.0).max(0.0);
            for sprite in &sprites {
                draw_glyph(frame, sprite, pen_x, baseline, true);
                pen_x += sprite.glyph.metrics.advance_width;
            }
            let mut pen_x = ((frame.width as f32 - width) / 2.0).max(0.0);
            for sprite in &sprites {
                draw_glyph(frame, sprite, pen_x, baseline, false);
                pen_x += sprite.glyph.metrics.advance_width;
            }
            baseline += line_height;
        }
        Ok(())
    }
}

/// `shared_system_font()` 専用のグリフキャッシュ上限エントリ数（512〜1,024 帯）。
const SHARED_GLYPH_CACHE_CAPACITY: usize = 1024;

type FontWakeCallback = Box<dyn FnOnce() + Send>;

/// ラスタライズ済みグリフのメトリクスとカバレッジビットマップ。
#[derive(Debug)]
pub(crate) struct CachedGlyph {
    pub(crate) metrics: Metrics,
    pub(crate) bitmap: Arc<[u8]>,
}

type GlyphCacheKey = (char, u32);

#[inline]
fn canonical_font_size_bits(font_size: f32) -> u32 {
    if font_size == 0.0 {
        0.0_f32.to_bits()
    } else {
        font_size.to_bits()
    }
}

struct GlyphLruSlot {
    key: GlyphCacheKey,
    value: Arc<CachedGlyph>,
    prev: Option<usize>,
    next: Option<usize>,
}

/// 共有システムフォント専用の有界 LRU グリフキャッシュ。
struct GlyphLruCache {
    capacity: usize,
    map: HashMap<GlyphCacheKey, usize>,
    slots: Vec<GlyphLruSlot>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl GlyphLruCache {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            map: HashMap::with_capacity(capacity),
            slots: Vec::with_capacity(capacity),
            head: None,
            tail: None,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }

    fn detach(&mut self, idx: usize) {
        let prev = self.slots[idx].prev.take();
        let next = self.slots[idx].next.take();
        match prev {
            Some(p) => self.slots[p].next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.slots[n].prev = prev,
            None => self.tail = prev,
        }
    }

    fn attach_front(&mut self, idx: usize) {
        self.slots[idx].prev = None;
        self.slots[idx].next = self.head;
        if let Some(old_head) = self.head {
            self.slots[old_head].prev = Some(idx);
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn get(&mut self, key: GlyphCacheKey) -> Option<Arc<CachedGlyph>> {
        let &idx = self.map.get(&key)?;
        if self.head != Some(idx) {
            self.detach(idx);
            self.attach_front(idx);
        }
        Some(Arc::clone(&self.slots[idx].value))
    }

    fn insert(&mut self, key: GlyphCacheKey, value: Arc<CachedGlyph>) {
        if self.capacity == 0 {
            return;
        }
        if let Some(&idx) = self.map.get(&key) {
            self.slots[idx].value = value;
            if self.head != Some(idx) {
                self.detach(idx);
                self.attach_front(idx);
            }
            return;
        }
        if self.slots.len() < self.capacity {
            let idx = self.slots.len();
            self.slots.push(GlyphLruSlot {
                key,
                value,
                prev: None,
                next: None,
            });
            self.map.insert(key, idx);
            self.attach_front(idx);
        } else if let Some(evict_idx) = self.tail {
            self.detach(evict_idx);
            let old_key = self.slots[evict_idx].key;
            self.map.remove(&old_key);
            self.slots[evict_idx].key = key;
            self.slots[evict_idx].value = value;
            self.map.insert(key, evict_idx);
            self.attach_front(evict_idx);
        }
    }
}

/// 共有システムフォントの同期/非同期ロード状態と完了通知コールバックを管理する。
struct FontPrewarmState {
    cell: OnceLock<Result<Arc<Font>, String>>,
    prewarm_active: AtomicBool,
    prewarm_started: AtomicBool,
    wakers: Mutex<Vec<FontWakeCallback>>,
}

impl FontPrewarmState {
    const fn new() -> Self {
        Self {
            cell: OnceLock::new(),
            prewarm_active: AtomicBool::new(false),
            prewarm_started: AtomicBool::new(false),
            wakers: Mutex::new(Vec::new()),
        }
    }

    fn get_loaded(&self) -> Option<&Result<Arc<Font>, String>> {
        self.cell.get()
    }

    fn finish_load(&self) {
        self.prewarm_active.store(false, Ordering::Release);
        let callbacks = {
            let mut guard = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for cb in callbacks {
            cb();
        }
    }

    fn get_blocking<F>(&self, loader: F) -> Result<Arc<Font>, YtbError>
    where
        F: FnOnce() -> Result<Arc<Font>, String>,
    {
        let res = self.cell.get_or_init(loader);
        if self.prewarm_active.load(Ordering::Acquire) {
            self.finish_load();
        }
        res.as_ref()
            .map(Arc::clone)
            .map_err(|error| YtbError::Render(error.clone()))
    }

    fn get_for_overlay<F>(&self, loader: F) -> Option<Arc<Font>>
    where
        F: FnOnce() -> Result<Arc<Font>, String>,
    {
        if let Some(res) = self.cell.get() {
            return res.as_ref().ok().map(Arc::clone);
        }
        if self.prewarm_active.load(Ordering::Acquire) {
            return None;
        }
        self.get_blocking(loader).ok()
    }

    /// プリウォーム用コールバックを登録し、背景ロードスレッド起動権を得た場合のみ `true` を返す。
    fn begin_prewarm(&self, on_ready: FontWakeCallback) -> bool {
        if self.cell.get().is_some() {
            return false;
        }
        self.prewarm_active.store(true, Ordering::Release);
        let already_loaded = {
            let mut guard = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
            if self.cell.get().is_some() {
                self.prewarm_active.store(false, Ordering::Release);
                true
            } else {
                guard.push(on_ready);
                false
            }
        };
        if already_loaded {
            return false;
        }
        self.prewarm_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    #[cfg(not(test))]
    fn abort_prewarm_spawn(&self) {
        self.prewarm_started.store(false, Ordering::Release);
        self.prewarm_active.store(false, Ordering::Release);
        let mut guard = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    #[cfg(not(test))]
    fn prewarm_async(&'static self, on_ready: FontWakeCallback) {
        if !self.begin_prewarm(on_ready) {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("ytb-font-prewarm".to_string())
            .spawn(move || {
                let _ = self.cell.get_or_init(load_system_font_uncached);
                self.finish_load();
            });
        if spawned.is_err() {
            self.abort_prewarm_spawn();
        }
    }
}

static SHARED_SYSTEM_FONT: FontPrewarmState = FontPrewarmState::new();

fn load_system_font_uncached() -> Result<Arc<Font>, String> {
    let Some(path) = default_font_path() else {
        return Err("字幕描画に使えるシステムフォントが見つかりません".to_string());
    };
    let bytes = std::fs::read(&path)
        .map_err(|error| format!("字幕フォント {} を読めません: {error}", path.display()))?;
    Font::from_bytes(bytes, FontSettings::default())
        .map(Arc::new)
        .map_err(|error| format!("字幕フォントを解析できません: {error}"))
}

fn shared_glyph_cache() -> &'static Mutex<GlyphLruCache> {
    static CACHE: OnceLock<Mutex<GlyphLruCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(GlyphLruCache::with_capacity(SHARED_GLYPH_CACHE_CAPACITY)))
}

pub(crate) fn is_shared_system_font(font: &Font) -> bool {
    SHARED_SYSTEM_FONT
        .get_loaded()
        .and_then(|res| res.as_ref().ok())
        .is_some_and(|shared| ptr::eq(font, Arc::as_ptr(shared)))
}

/// `shared_system_font()` に限り有界 LRU キャッシュ経由でグリフをラスタライズする。
pub(crate) fn rasterize_shared_glyph(font: &Font, ch: char, font_size: f32) -> Arc<CachedGlyph> {
    if !is_shared_system_font(font) {
        let (metrics, bitmap) = font.rasterize(ch, font_size);
        return Arc::new(CachedGlyph {
            metrics,
            bitmap: Arc::from(bitmap),
        });
    }
    let key = (ch, canonical_font_size_bits(font_size));
    {
        let mut cache = shared_glyph_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = cache.get(key) {
            return hit;
        }
    }
    let (metrics, bitmap) = font.rasterize(ch, font_size);
    let glyph = Arc::new(CachedGlyph {
        metrics,
        bitmap: Arc::from(bitmap),
    });
    let mut cache = shared_glyph_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache.insert(key, Arc::clone(&glyph));
    glyph
}

pub(crate) fn shared_system_font() -> Result<Arc<Font>, YtbError> {
    SHARED_SYSTEM_FONT.get_blocking(load_system_font_uncached)
}

/// オーバーレイ用のフォント取得。窓モードの非同期プリウォーム中はブロックせず `None` を返す。
pub(crate) fn shared_system_font_for_overlay() -> Option<Arc<Font>> {
    #[cfg(not(test))]
    {
        SHARED_SYSTEM_FONT.get_for_overlay(load_system_font_uncached)
    }
    #[cfg(test)]
    {
        SHARED_SYSTEM_FONT
            .get_blocking(load_system_font_uncached)
            .ok()
    }
}

/// 窓モード限定でシステムフォントをバックグラウンド読み込みし、完了時に 1 回だけ `on_ready` を呼ぶ。
/// テストビルドでは決定性維持のため起動しない。
#[cfg(not(test))]
pub(crate) fn prewarm_system_font_async(on_ready: impl FnOnce() + Send + 'static) {
    SHARED_SYSTEM_FONT.prewarm_async(Box::new(on_ready));
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn prewarm_system_font_async(_on_ready: impl FnOnce() + Send + 'static) {}

fn default_font_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("YTB_PLAYER_FONT") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let candidates = [
        r"C:\Windows\Fonts\YuGothM.ttc",
        r"C:\Windows\Fonts\msgothic.ttc",
        r"C:\Windows\Fonts\arial.ttf",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.otf",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
        "/System/Library/Fonts/Helvetica.ttc",
    ];
    candidates
        .iter()
        .map(Path::new)
        .find(|path| path.is_file())
        .map(Path::to_path_buf)
}

struct GlyphSprite {
    glyph: Arc<CachedGlyph>,
}

fn rasterize_line(font: &Font, line: &str, font_size: f32) -> Vec<GlyphSprite> {
    line.chars()
        .filter(|character| !character.is_control())
        .map(|character| GlyphSprite {
            glyph: rasterize_shared_glyph(font, character, font_size),
        })
        .collect()
}

fn draw_glyph(
    frame: &mut RgbaFrame,
    sprite: &GlyphSprite,
    pen_x: f32,
    baseline: f32,
    outline: bool,
) {
    let metrics = sprite.glyph.metrics;
    let bitmap = &sprite.glyph.bitmap;
    let base_x = pen_x.round() as i32 + metrics.xmin;
    let base_y = baseline.round() as i32 - metrics.ymin - metrics.height as i32;
    let offsets: &[(i32, i32)] = if outline {
        &[(-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, 1)]
    } else {
        &[(0, 0)]
    };
    for (offset_x, offset_y) in offsets {
        for row in 0..metrics.height {
            for column in 0..metrics.width {
                let coverage = bitmap[row * metrics.width + column];
                if coverage == 0 {
                    continue;
                }
                let x = base_x + column as i32 + offset_x;
                let y = base_y + row as i32 + offset_y;
                if x < 0 || y < 0 || x >= frame.width as i32 || y >= frame.height as i32 {
                    continue;
                }
                let color = if outline { [0, 0, 0] } else { [255, 255, 255] };
                blend_pixel(frame, x as u32, y as u32, color, coverage);
            }
        }
    }
}

fn blend_pixel(frame: &mut RgbaFrame, x: u32, y: u32, color: [u8; 3], alpha: u8) {
    let offset = ((y * frame.width + x) * 4) as usize;
    let alpha = u16::from(alpha);
    let inverse = 255 - alpha;
    for channel in 0..3 {
        let existing = u16::from(frame.pixels[offset + channel]);
        let mixed = (u16::from(color[channel]) * alpha + existing * inverse) / 255;
        frame.pixels[offset + channel] = mixed as u8;
    }
    frame.pixels[offset + 3] = 255;
}

fn wrap_lines(font: &Font, lines: &[String], font_size: f32, max_width: f32) -> Vec<String> {
    let mut output = Vec::new();
    for line in lines {
        let mut current = String::new();
        let mut current_width = 0.0_f32;
        for character in line.chars() {
            let advance = font.metrics(character, font_size).advance_width;
            if !current.is_empty() && current_width + advance > max_width {
                output.push(std::mem::take(&mut current));
                current_width = 0.0;
            }
            current.push(character);
            current_width += advance;
        }
        if !current.is_empty() {
            output.push(current);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    const TEST_VTT: &[u8] = b"WEBVTT\n\n00:00.000 --> 00:01.000\nhello\n";

    fn read_http_request(stream: &mut TcpStream) -> Vec<u8> {
        stream
            .set_nonblocking(false)
            .expect("accepted test stream must be blocking");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("test stream read timeout must be configurable");
        let mut request = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(error) => panic!("test HTTP request read failed: {error}"),
            }
        }
        request
    }

    fn write_http_response(stream: &mut TcpStream, status: u16, reason: &str, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/vtt\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        if stream.write_all(body).is_err() {
            return;
        }
        let _ = stream.flush();
    }

    fn start_test_server(handler: impl Fn(&[u8], &mut TcpStream) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let request = read_http_request(&mut stream);
                handler(&request, &mut stream);
            }
        });
        format!("http://{address}/sub.vtt")
    }

    fn subtitle_stream(url: String, headers: BTreeMap<String, String>) -> SubtitleStream {
        SubtitleStream {
            url,
            language: "en".to_string(),
            extension: "vtt".to_string(),
            automatic: false,
            headers,
        }
    }

    #[test]
    fn p5_vtt_001_webvtt_cues_parse_timestamps_text_and_entities() {
        let input = "WEBVTT\n\n1\n00:00:01.250 --> 00:00:03.500 lineend=90%\n<b>Hello</b> &amp; world\nsecond line\n\n00:04.000 --> 00:05.000\nlater\n";
        let cues = parse_webvtt(input).unwrap();
        assert_eq!(cues.len(), 2);
        assert!((cues[0].start_seconds - 1.25).abs() < 1e-9);
        assert!((cues[0].end_seconds - 3.5).abs() < 1e-9);
        assert_eq!(cues[0].lines, vec!["Hello & world", "second line"]);
        assert!((cues[1].start_seconds - 4.0).abs() < 1e-9);
    }

    #[test]
    fn p5_vtt_002_invalid_or_empty_webvtt_is_rejected() {
        assert!(parse_webvtt("not vtt").is_err());
        assert!(parse_webvtt("WEBVTT\n\nNOTE ignored\n").is_err());
        assert!(
            parse_webvtt("WEBVTT\n\n00:NaN:00.000 --> 00:00:05.000\nbad\n")
                .unwrap_err()
                .to_string()
                .contains("表示可能")
        );
        assert!(
            parse_webvtt("WEBVTT\n\n00:60:00.000 --> 00:61:00.000\nbad\n")
                .unwrap_err()
                .to_string()
                .contains("表示可能")
        );
    }

    #[test]
    fn p5_vtt_003_entities_decode_once_and_overlapping_cues_are_combined() {
        assert_eq!(
            decode_entities("&amp;lt; &lt; &apos; &#x27; &#160;"),
            "&lt; < ' ' \u{a0}"
        );
        let cues = parse_webvtt(
            "WEBVTT\n\n00:00.000 --> 00:02.000\nfirst\n\n00:01.000 --> 00:03.000\nsecond\n",
        )
        .unwrap();
        let track = SubtitleTrack {
            id: 1,
            language: "en".to_string(),
            automatic: false,
            source: SubtitleStream {
                url: "https://example.invalid/a.vtt".to_string(),
                language: "en".to_string(),
                extension: "vtt".to_string(),
                automatic: false,
                headers: Default::default(),
            },
            state: Arc::new((Mutex::new(SubtitleTrackState::Loaded(cues)), Condvar::new())),
        };
        assert_eq!(track.lines_at(1.5), vec!["first", "second"]);
    }

    #[test]
    fn p9a_avio_001_fetches_webvtt_and_sends_custom_header() {
        let (request_sender, request_receiver) = mpsc::channel();
        let url = start_test_server(move |request, stream| {
            request_sender
                .send(String::from_utf8_lossy(request).into_owned())
                .unwrap();
            write_http_response(stream, 200, "OK", TEST_VTT);
        });
        let mut headers = BTreeMap::new();
        headers.insert("X-Test-Header".to_string(), "yes".to_string());
        let track = SubtitleTrack::new(1, subtitle_stream(url, headers));

        assert!(track.ensure_loaded());
        assert_eq!(track.lines_at(0.5), vec!["hello"]);
        let request = request_receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(request.contains("X-Test-Header: yes"), "{request}");
    }

    #[test]
    fn p9a_avio_002_http_404_and_500_are_failures() {
        for (status, reason) in [(404, "Not Found"), (500, "Internal Server Error")] {
            let url = start_test_server(move |_, stream| {
                write_http_response(stream, status, reason, TEST_VTT);
            });
            let source = subtitle_stream(url, BTreeMap::new());
            let error = fetch_subtitle_text(&source, None).unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains(&status.to_string())
                    || message.contains(&format!("{}XX", status / 100)),
                "{error}"
            );
        }
    }

    #[test]
    fn p9a_avio_003_response_over_size_limit_is_rejected() {
        let mut body = TEST_VTT.to_vec();
        body.resize(MAX_SUBTITLE_BYTES as usize + 1, b'a');
        let url = start_test_server(move |_, stream| {
            write_http_response(stream, 200, "OK", &body);
        });
        let source = subtitle_stream(url, BTreeMap::new());
        let error = fetch_subtitle_text(&source, None).unwrap_err();
        assert!(error.to_string().contains("サイズ上限"), "{error}");
    }

    #[test]
    fn p9a_avio_004_cancel_interrupts_delayed_response() {
        let (seen_sender, seen_receiver) = mpsc::channel();
        let url = start_test_server(move |_, stream| {
            seen_sender.send(()).unwrap();
            thread::sleep(Duration::from_secs(5));
            write_http_response(stream, 200, "OK", TEST_VTT);
        });
        let source = subtitle_stream(url, BTreeMap::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let started = Instant::now();
        let handle = thread::spawn(move || fetch_subtitle_text(&source, Some(&thread_cancel)));

        seen_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("test server did not receive the subtitle request");
        cancel.store(true, Ordering::Release);
        let error = handle.join().unwrap().unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(error.to_string().contains("キャンセル"), "{error}");
    }

    #[test]
    fn p9a_avio_005_parallel_ensure_waits_for_loading_track() {
        let (seen_sender, seen_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let request_count = Arc::new(AtomicUsize::new(0));
        let server_request_count = Arc::clone(&request_count);
        let url = start_test_server(move |_, stream| {
            server_request_count.fetch_add(1, Ordering::AcqRel);
            seen_sender.send(()).unwrap();
            release_receiver.recv().unwrap();
            write_http_response(stream, 200, "OK", TEST_VTT);
        });
        let track = SubtitleTrack::new(1, subtitle_stream(url, BTreeMap::new()));

        let first_track = track.clone();
        let first = thread::spawn(move || first_track.ensure_loaded_with_cancel(None));
        seen_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("first subtitle load did not reach the test server");

        let second_track = track.clone();
        let (second_done_sender, second_done_receiver) = mpsc::channel();
        let second = thread::spawn(move || {
            let loaded = second_track.ensure_loaded_with_cancel(None);
            second_done_sender.send(()).unwrap();
            loaded
        });
        assert!(matches!(
            second_done_receiver.recv_timeout(Duration::from_millis(40)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        release_sender.send(()).unwrap();

        assert!(first.join().unwrap());
        assert!(second.join().unwrap());
        assert!(track.ensure_loaded());
        assert_eq!(request_count.load(Ordering::Acquire), 1);
    }

    #[test]
    fn p9a_avio_006_waiting_cancel_leaves_loading_track_intact() {
        let (seen_sender, seen_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let url = start_test_server(move |_, stream| {
            seen_sender.send(()).unwrap();
            release_receiver.recv().unwrap();
            write_http_response(stream, 200, "OK", TEST_VTT);
        });
        let track = SubtitleTrack::new(1, subtitle_stream(url, BTreeMap::new()));

        let loader_track = track.clone();
        let loader = thread::spawn(move || loader_track.ensure_loaded_with_cancel(None));
        seen_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("first subtitle load did not reach the test server");

        let waiter_track = track.clone();
        let waiter_cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&waiter_cancel);
        let (waiter_done_sender, waiter_done_receiver) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let loaded = waiter_track.ensure_loaded_with_cancel(Some(&thread_cancel));
            waiter_done_sender.send(()).unwrap();
            loaded
        });
        assert!(matches!(
            waiter_done_receiver.recv_timeout(Duration::from_millis(40)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        waiter_cancel.store(true, Ordering::Release);
        assert!(!waiter.join().unwrap());

        release_sender.send(()).unwrap();
        assert!(loader.join().unwrap());
        assert!(track.ensure_loaded());
    }

    #[test]
    fn p9a_avio_007_control_header_is_rejected() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Test".to_string(), "bad\nvalue".to_string());
        let source = subtitle_stream("http://127.0.0.1/sub.vtt".to_string(), headers);
        let error = fetch_subtitle_text(&source, None).unwrap_err();
        assert!(error.to_string().contains("ヘッダ"), "{error}");
    }

    #[test]
    fn p9a_font_001_system_default_reuses_parsed_font() {
        let first = SubtitleRenderer::system_default().unwrap();
        let second = SubtitleRenderer::system_default().unwrap();
        assert!(Arc::ptr_eq(&first.font, &second.font));
    }

    #[test]
    fn p5_png_001_subtitle_renderer_draws_visible_glyph_pixels() {
        let mut frame = RgbaFrame {
            width: 320,
            height: 180,
            pixels: vec![0; 320 * 180 * 4],
        };
        let renderer = SubtitleRenderer::system_default().unwrap();
        renderer.render(&mut frame, &["TEST".to_string()]).unwrap();
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0] > 200),
            "白い字幕グリフが描画されていません"
        );
    }

    #[test]
    fn issue_439_subtitle_tracks_normalize_sort_dedup_header_fallback_and_cap() {
        let mut bad_headers = BTreeMap::new();
        bad_headers.insert("Bad Header".to_string(), "ok".to_string());
        let mut bad_val_headers = BTreeMap::new();
        bad_val_headers.insert("X-Test".to_string(), "bad\r\nvalue".to_string());
        let mut good_headers = BTreeMap::new();
        good_headers.insert("User-Agent".to_string(), "yt-browser-test".to_string());

        let make_stream =
            |language: &str,
             url: &str,
             extension: &str,
             automatic: bool,
             headers: BTreeMap<String, String>| SubtitleStream {
                url: url.to_string(),
                language: language.to_string(),
                extension: extension.to_string(),
                automatic,
                headers,
            };

        let streams = vec![
            // 境界外: 空/空白/制御文字言語、空 URL、非 VTT、不正ヘッダのみ
            make_stream(
                "",
                "https://example.test/empty.vtt",
                "vtt",
                false,
                BTreeMap::new(),
            ),
            make_stream(
                "   ",
                "https://example.test/ws.vtt",
                "vtt",
                false,
                BTreeMap::new(),
            ),
            make_stream(
                "ja\n",
                "https://example.test/ctrl.vtt",
                "vtt",
                false,
                BTreeMap::new(),
            ),
            make_stream("es", "", "vtt", false, BTreeMap::new()),
            make_stream("es", "file:///es.vtt", "vtt", false, BTreeMap::new()),
            make_stream("es", "https:///broken.vtt", "vtt", false, BTreeMap::new()),
            make_stream(
                "pt",
                "https://example.test/pt.srv3",
                "srv3",
                false,
                BTreeMap::new(),
            ),
            make_stream(
                "it",
                "https://example.test/it.vtt",
                "vtt",
                false,
                bad_headers.clone(),
            ),
            // 自動字幕（手動より後になること）
            make_stream(
                "en",
                "https://example.test/en-auto.vtt",
                "vtt",
                true,
                BTreeMap::new(),
            ),
            make_stream(
                "ja",
                "https://example.test/ja-auto.vtt",
                "vtt",
                true,
                BTreeMap::new(),
            ),
            make_stream(
                "de",
                "https://example.test/de-auto.vtt",
                "vtt",
                true,
                BTreeMap::new(),
            ),
            // 手動字幕: 非 HTTP / 空ホスト / 不正ヘッダ候補をスキップして次候補へフォールバック
            make_stream("en", "file:///en-local.vtt", "vtt", false, BTreeMap::new()),
            make_stream(
                "en",
                "https:///en-nohost.vtt",
                "vtt",
                false,
                BTreeMap::new(),
            ),
            make_stream(
                "en",
                "https://example.test/en-bad.vtt",
                "vtt",
                false,
                bad_val_headers,
            ),
            make_stream(
                "en",
                "https://example.test/en-good.vtt",
                "vtt",
                false,
                good_headers.clone(),
            ),
            // 大文字小文字違い重複は先勝ち 1 件採用
            make_stream(
                "EN",
                "https://example.test/en-dup.vtt",
                "vtt",
                false,
                BTreeMap::new(),
            ),
            // 大文字 .VTT URL でも拡張子空で受理されること
            make_stream(
                "fr",
                "https://example.test/FR.VTT?foo=1#top",
                "",
                false,
                BTreeMap::new(),
            ),
            // 優先度: ja / ja-JP / ja_JP < en / en-US / en_GB < その他辞書順
            make_stream(
                "en_GB",
                "https://example.test/en-gb.vtt",
                "vtt",
                false,
                BTreeMap::new(),
            ),
            make_stream(
                "ja_JP",
                "https://example.test/ja-jp-u.vtt",
                "vtt",
                false,
                BTreeMap::new(),
            ),
            make_stream(
                "ja-JP",
                "https://example.test/ja-jp.vtt",
                "vtt",
                false,
                BTreeMap::new(),
            ),
            make_stream(
                "ja",
                "https://example.test/ja.vtt",
                "vtt",
                false,
                BTreeMap::new(),
            ),
        ];

        let tracks = subtitle_tracks_from_streams(&streams);
        let summary: Vec<(u64, &str, bool, &str)> = tracks
            .iter()
            .map(|t| {
                (
                    t.id,
                    t.language.as_str(),
                    t.automatic,
                    t.source.url.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (1, "ja", false, "https://example.test/ja.vtt"),
                (2, "ja-JP", false, "https://example.test/ja-jp.vtt"),
                (3, "ja_JP", false, "https://example.test/ja-jp-u.vtt"),
                (4, "en", false, "https://example.test/en-good.vtt"),
                (5, "en_GB", false, "https://example.test/en-gb.vtt"),
                (6, "fr", false, "https://example.test/FR.VTT?foo=1#top"),
                (7, "ja", true, "https://example.test/ja-auto.vtt"),
                (8, "en", true, "https://example.test/en-auto.vtt"),
                (9, "de", true, "https://example.test/de-auto.vtt"),
            ]
        );

        // 上限 MAX_SUBTITLE_TRACKS (128) で truncate 後に 1..=128 が採番されること
        let many: Vec<SubtitleStream> = (0..(MAX_SUBTITLE_TRACKS + 10))
            .map(|idx| {
                make_stream(
                    &format!("lang-{idx:03}"),
                    &format!("https://example.test/{idx}.vtt"),
                    "vtt",
                    false,
                    BTreeMap::new(),
                )
            })
            .collect();
        let capped = subtitle_tracks_from_streams(&many);
        assert_eq!(capped.len(), MAX_SUBTITLE_TRACKS);
        assert_eq!(capped.first().unwrap().id, 1);
        assert_eq!(capped.first().unwrap().language, "lang-000");
        assert_eq!(capped.last().unwrap().id, MAX_SUBTITLE_TRACKS as u64);
        assert_eq!(
            capped.last().unwrap().language,
            format!("lang-{:03}", MAX_SUBTITLE_TRACKS - 1)
        );
    }

    fn wrap_lines_naive_ref(
        font: &Font,
        lines: &[String],
        font_size: f32,
        max_width: f32,
    ) -> Vec<String> {
        let mut output = Vec::new();
        for line in lines {
            let mut current = String::new();
            for character in line.chars() {
                let mut candidate = current.clone();
                candidate.push(character);
                let candidate_width: f32 = candidate
                    .chars()
                    .map(|ch| font.metrics(ch, font_size).advance_width)
                    .sum();
                if !current.is_empty() && candidate_width > max_width {
                    output.push(std::mem::take(&mut current));
                }
                current.push(character);
            }
            if !current.is_empty() {
                output.push(current);
            }
        }
        output
    }

    #[test]
    fn w2a7_wrap_lines_matches_naive_reference_on_ascii_cjk_and_long_lines() {
        let font = shared_system_font().expect("システムフォントが必要です");
        let long_mixed: String = "日本語とEnglish1234567890!@# ".repeat(40);
        let cases: Vec<Vec<String>> = vec![
            vec![],
            vec!["".to_string()],
            vec!["Hello, world! This is a subtitle wrapping test.".to_string()],
            vec![
                "日本語の長い字幕テキストを正確に折り返して従来の参照実装と完全一致することを確認します。"
                    .to_string(),
                "".to_string(),
                "Mixed 01:23:45 / 02:34:56 ASCII & 日本語 line!".to_string(),
            ],
            vec!["WWWWWWWWWWWW".to_string()],
            vec![long_mixed],
        ];
        for font_size in [14.0_f32, 21.5, 42.0] {
            for max_width in [1.0_f32, 24.0, 96.0, 240.0, 800.0] {
                for lines in &cases {
                    let expected = wrap_lines_naive_ref(&font, lines, font_size, max_width);
                    let actual = wrap_lines(&font, lines, font_size, max_width);
                    assert_eq!(
                        actual, expected,
                        "wrap_lines 不一致: font_size={font_size}, max_width={max_width}, lines_len={}",
                        lines.len()
                    );
                }
            }
        }
    }

    #[test]
    fn w2a7_glyph_lru_cache_enforces_bound_eviction_and_shared_font_hit() {
        let font = shared_system_font().expect("システムフォントが必要です");

        // 1) LRU 単体: 容量上限と最近利用エントリ保護
        let mut lru = GlyphLruCache::with_capacity(3);
        let make_glyph = |ch: char| {
            let (metrics, bitmap) = font.rasterize(ch, 16.0);
            Arc::new(CachedGlyph {
                metrics,
                bitmap: Arc::from(bitmap),
            })
        };
        let k_a = ('A', canonical_font_size_bits(16.0));
        let k_b = ('B', canonical_font_size_bits(16.0));
        let k_c = ('C', canonical_font_size_bits(16.0));
        let k_d = ('D', canonical_font_size_bits(16.0));
        lru.insert(k_a, make_glyph('A'));
        lru.insert(k_b, make_glyph('B'));
        lru.insert(k_c, make_glyph('C'));
        assert_eq!(lru.len(), 3);
        // 'A' を参照して先頭へ昇格 -> 次の挿入では最古の 'B' が追い出される
        assert!(lru.get(k_a).is_some());
        lru.insert(k_d, make_glyph('D'));
        assert_eq!(lru.len(), 3);
        assert!(lru.get(k_a).is_some(), "直近参照された 'A' は残ること");
        assert!(lru.get(k_b).is_none(), "最古の 'B' が追い出されること");
        assert!(lru.get(k_c).is_some());
        assert!(lru.get(k_d).is_some());

        // 2) 共有キャッシュ: 一致性とヒット再利用、上限 1024 以下維持
        assert!(is_shared_system_font(&font));
        let (ref_metrics, ref_bitmap) = font.rasterize('8', 23.0);
        let first = rasterize_shared_glyph(&font, '8', 23.0);
        let second = rasterize_shared_glyph(&font, '8', 23.0);
        assert_eq!(first.metrics, ref_metrics);
        assert_eq!(&*first.bitmap, ref_bitmap.as_slice());
        assert!(
            Arc::ptr_eq(&first, &second),
            "共有システムフォントの同一 (char, size) はキャッシュヒットすること"
        );

        // 上限超過投入しても SHARED_GLYPH_CACHE_CAPACITY を超えないこと
        for i in 0..(SHARED_GLYPH_CACHE_CAPACITY + 128) {
            let ch = char::from_u32(('!' as u32) + (i % 90) as u32).unwrap();
            let size = 10.0 + (i / 90) as f32;
            let _ = rasterize_shared_glyph(&font, ch, size);
        }
        let cache_len = shared_glyph_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        assert!(
            cache_len <= SHARED_GLYPH_CACHE_CAPACITY,
            "有界 LRU キャッシュは上限 {SHARED_GLYPH_CACHE_CAPACITY} を超えないこと: actual={cache_len}"
        );
    }

    #[test]
    fn w2a7_font_prewarm_state_non_blocking_fallback_and_single_wake() {
        let shared_font = shared_system_font().expect("システムフォントが必要です");
        let state = FontPrewarmState::new();
        let wake_count = Arc::new(AtomicUsize::new(0));
        let loader_called = Arc::new(AtomicUsize::new(0));

        let wake_clone = Arc::clone(&wake_count);
        assert!(
            state.begin_prewarm(Box::new(move || {
                wake_clone.fetch_add(1, Ordering::SeqCst);
            })),
            "初回 begin_prewarm は背景ロード起動権を得ること"
        );
        // 二重起動時は背景スレッドを増やさない
        assert!(!state.begin_prewarm(Box::new(|| {})));

        // 未完了時はブロックせず loader も呼ばず None を返す
        let lc = Arc::clone(&loader_called);
        let font_for_loader = Arc::clone(&shared_font);
        let during_prewarm = state.get_for_overlay(move || {
            lc.fetch_add(1, Ordering::SeqCst);
            Ok(font_for_loader)
        });
        assert!(during_prewarm.is_none());
        assert_eq!(loader_called.load(Ordering::SeqCst), 0);
        assert_eq!(wake_count.load(Ordering::SeqCst), 0);

        // ロード完了で wake がちょうど 1 回だけ発火する
        let _ = state.cell.get_or_init(|| Ok(Arc::clone(&shared_font)));
        state.finish_load();
        assert_eq!(wake_count.load(Ordering::SeqCst), 1);

        // 完了後は即座にフォントを返し、再プリウォームでも wake は増えない
        let after_prewarm = state.get_for_overlay(|| Err("unused".to_string()));
        assert!(after_prewarm.is_some());
        let wake_clone2 = Arc::clone(&wake_count);
        assert!(!state.begin_prewarm(Box::new(move || {
            wake_clone2.fetch_add(1, Ordering::SeqCst);
        })));
        assert_eq!(wake_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pm02_parse_timestamp_returns_none_on_hours_overflow() {
        assert_eq!(parse_timestamp(&format!("{}:00:00.000", u64::MAX)), None);
        let boundary_hours = u64::MAX / 3600;
        assert_eq!(
            parse_timestamp(&format!("{boundary_hours}:59:59.000")),
            None
        );
        assert!(parse_timestamp(&format!("{boundary_hours}:00:00.000")).is_some());
        assert_eq!(parse_timestamp("01:02:03.456"), Some(3723.456));
    }
}
