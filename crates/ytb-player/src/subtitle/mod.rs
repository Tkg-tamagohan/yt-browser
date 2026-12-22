//! WebVTT 字幕トラック管理・取得・解析・システムフォント描画。
//!
//! 兄弟モジュール間は非循環 DAG（`webvtt`・`fetch`・`render` は独立リーフ、
//! `mod.rs` から利用・再エクスポートする）とする。

mod fetch;
mod render;
#[cfg(test)]
mod tests;
mod webvtt;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::model::SubtitleStream;

use fetch::fetch_subtitle_text;
pub use render::SubtitleRenderer;
// 既存の `crate::subtitle::*` の `pub(crate)` 再エクスポート面を維持する。
#[allow(unused_imports)]
pub(crate) use render::{
    is_shared_system_font, prewarm_system_font_async, shared_system_font, CachedGlyph,
};
pub(crate) use render::{rasterize_shared_glyph, shared_system_font_for_overlay};
pub use webvtt::parse_webvtt;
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

pub(crate) fn is_valid_header(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        && !value.chars().any(char::is_control)
}
