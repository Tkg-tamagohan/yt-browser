//! Shorts HEAD プローブ結果の有界 TTL キャッシュ（CORE-OPT-06、ADR EY B-6）。
//!
//! `feed::detect_shorts`（仕様決定 V の即時判定）と `metaresolve`（遅延解決の
//! `probe_shorts_parallel` / `shorts_probe`）が同一動画へ重複して
//! `HEAD /shorts/<video_id>` を送信する無駄を排除するため、下位共有層 `util` に
//! 共有キャッシュを配置する（C-07 3 層一方向依存を維持）。
//!
//! ADR EY B-6 に従い、キャッシュ対象は `200`（short 確定）と `3xx`/`404`（非 short 確定）の
//! 確定応答のみに限定し、`429`/`5xx`/タイムアウト等の一時失敗は一切記録しない。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::lock;

/// キャッシュ最大保持件数（有界メモリ上限）。
pub const SHORTS_CACHE_MAX_ENTRIES: usize = 1_024;
/// キャッシュ有効期間（10 分）。
pub const SHORTS_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
/// `detect_shorts` / `probe_shorts_parallel` 共通の並列上限（4〜6 の範囲）。
pub const SHORTS_PROBE_CONCURRENCY: usize = 4;

/// `/shorts/<video_id>` HEAD 応答の分類結果（ADR EY B-6）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortsProbeStatus {
    /// HTTP 200: short 確定（キャッシュ対象）。
    Short,
    /// HTTP 3xx / 404: 非 short 確定（キャッシュ対象）。
    NotShort,
    /// HTTP 429 / 5xx その他: 一時失敗（キャッシュ禁止）。
    Transient { rate_limited: bool },
}

/// HTTP ステータスコードを ADR EY B-6 の 3 分類へ写像する。
pub fn classify_shorts_status(status: reqwest::StatusCode) -> ShortsProbeStatus {
    if status == reqwest::StatusCode::OK {
        ShortsProbeStatus::Short
    } else if status.is_redirection() || status == reqwest::StatusCode::NOT_FOUND {
        ShortsProbeStatus::NotShort
    } else {
        ShortsProbeStatus::Transient {
            rate_limited: status == reqwest::StatusCode::TOO_MANY_REQUESTS,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CacheEntry {
    is_short: bool,
    inserted_at: Instant,
    last_used_seq: u64,
}

#[derive(Debug, Default)]
struct CacheInner {
    entries: HashMap<String, CacheEntry>,
    seq: u64,
}

/// プロセス内で共有する有界 TTL Shorts プローブキャッシュ。
#[derive(Debug)]
pub struct ShortsProbeCache {
    max_entries: usize,
    ttl: Duration,
    inner: Mutex<CacheInner>,
}

static SHARED_CACHE: OnceLock<Arc<ShortsProbeCache>> = OnceLock::new();

impl Default for ShortsProbeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ShortsProbeCache {
    /// 既定の上限（1,024 件）と TTL（10 分）で新しいキャッシュを作る。
    pub fn new() -> Self {
        Self::with_limits(SHORTS_CACHE_MAX_ENTRIES, SHORTS_CACHE_TTL)
    }

    /// 任意の最大件数と TTL で新しいキャッシュを作る。
    pub fn with_limits(max_entries: usize, ttl: Duration) -> Self {
        Self {
            max_entries,
            ttl,
            inner: Mutex::new(CacheInner::default()),
        }
    }

    /// `FeedPoller` と `MetaResolver` で共用するプロセス内シングルトンを返す。
    pub fn shared() -> Arc<Self> {
        Arc::clone(SHARED_CACHE.get_or_init(|| Arc::new(Self::new())))
    }

    /// 有効期限内の確定判定があれば `Some(is_short)` を返す。
    pub fn get(&self, video_id: &str) -> Option<bool> {
        self.get_at(video_id, Instant::now())
    }

    /// 指定時刻 `now` 基準でキャッシュを参照し、期限切れエントリは除去して `None` を返す。
    pub fn get_at(&self, video_id: &str, now: Instant) -> Option<bool> {
        let mut inner = lock(&self.inner);
        let entry = inner.entries.get(video_id).copied()?;
        if now.saturating_duration_since(entry.inserted_at) >= self.ttl {
            inner.entries.remove(video_id);
            return None;
        }
        inner.seq = inner.seq.wrapping_add(1);
        let next_seq = inner.seq;
        if let Some(slot) = inner.entries.get_mut(video_id) {
            slot.last_used_seq = next_seq;
        }
        Some(entry.is_short)
    }

    /// HTTP ステータスを分類し、確定応答（`200` / `3xx` / `404`）のみを記録する（ADR EY B-6）。
    /// `429` / `5xx` その他は一切記録せず `ShortsProbeStatus::Transient` を返す。
    pub fn record_status(&self, video_id: &str, status: reqwest::StatusCode) -> ShortsProbeStatus {
        self.record_status_at(video_id, status, Instant::now())
    }

    /// 指定時刻 `now` 基準で HTTP ステータスを分類し、確定応答のみを記録する。
    pub fn record_status_at(
        &self,
        video_id: &str,
        status: reqwest::StatusCode,
        now: Instant,
    ) -> ShortsProbeStatus {
        let kind = classify_shorts_status(status);
        match kind {
            ShortsProbeStatus::Short => self.record_confirmed_at(video_id, true, now),
            ShortsProbeStatus::NotShort => self.record_confirmed_at(video_id, false, now),
            ShortsProbeStatus::Transient { .. } => {}
        }
        kind
    }

    /// 確定応答（`true` = short, `false` = 非 short）を記録する。
    pub fn record_confirmed(&self, video_id: &str, is_short: bool) {
        self.record_confirmed_at(video_id, is_short, Instant::now());
    }

    /// 指定時刻 `now` 基準で確定応答を記録し、上限超過時は期限切れ→最古参照（LRU）の順に追い出す。
    pub fn record_confirmed_at(&self, video_id: &str, is_short: bool, now: Instant) {
        if self.max_entries == 0 || self.ttl.is_zero() {
            return;
        }
        let mut inner = lock(&self.inner);
        if !inner.entries.contains_key(video_id) && inner.entries.len() >= self.max_entries {
            let ttl = self.ttl;
            inner
                .entries
                .retain(|_, v| now.saturating_duration_since(v.inserted_at) < ttl);
            if inner.entries.len() >= self.max_entries {
                if let Some(evict_key) = inner
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.last_used_seq)
                    .map(|(k, _)| k.clone())
                {
                    inner.entries.remove(&evict_key);
                }
            }
        }
        inner.seq = inner.seq.wrapping_add(1);
        let seq = inner.seq;
        inner.entries.insert(
            video_id.to_string(),
            CacheEntry {
                is_short,
                inserted_at: now,
                last_used_seq: seq,
            },
        );
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        lock(&self.inner).entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        lock(&self.inner).entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    #[test]
    fn record_status_caches_only_confirmed_responses() {
        let cache = ShortsProbeCache::new();
        let now = Instant::now();

        assert_eq!(
            cache.record_status_at("vid_200", StatusCode::OK, now),
            ShortsProbeStatus::Short
        );
        assert_eq!(
            cache.record_status_at("vid_303", StatusCode::SEE_OTHER, now),
            ShortsProbeStatus::NotShort
        );
        assert_eq!(
            cache.record_status_at("vid_301", StatusCode::MOVED_PERMANENTLY, now),
            ShortsProbeStatus::NotShort
        );
        assert_eq!(
            cache.record_status_at("vid_404", StatusCode::NOT_FOUND, now),
            ShortsProbeStatus::NotShort
        );
        // ADR EY B-6: 429 / 5xx / その他の一時応答はキャッシュしない
        assert_eq!(
            cache.record_status_at("vid_429", StatusCode::TOO_MANY_REQUESTS, now),
            ShortsProbeStatus::Transient { rate_limited: true }
        );
        assert_eq!(
            cache.record_status_at("vid_500", StatusCode::INTERNAL_SERVER_ERROR, now),
            ShortsProbeStatus::Transient {
                rate_limited: false
            }
        );
        assert_eq!(
            cache.record_status_at("vid_503", StatusCode::SERVICE_UNAVAILABLE, now),
            ShortsProbeStatus::Transient {
                rate_limited: false
            }
        );
        assert_eq!(
            cache.record_status_at("vid_403", StatusCode::FORBIDDEN, now),
            ShortsProbeStatus::Transient {
                rate_limited: false
            }
        );

        assert_eq!(cache.get_at("vid_200", now), Some(true));
        assert_eq!(cache.get_at("vid_303", now), Some(false));
        assert_eq!(cache.get_at("vid_301", now), Some(false));
        assert_eq!(cache.get_at("vid_404", now), Some(false));
        assert_eq!(cache.get_at("vid_429", now), None);
        assert_eq!(cache.get_at("vid_500", now), None);
        assert_eq!(cache.get_at("vid_503", now), None);
        assert_eq!(cache.get_at("vid_403", now), None);
        assert_eq!(cache.len(), 4);
    }

    #[test]
    fn ttl_expires_entries_after_10_minutes() {
        let cache = ShortsProbeCache::new();
        let t0 = Instant::now();
        cache.record_confirmed_at("v_ttl", true, t0);

        assert_eq!(
            cache.get_at("v_ttl", t0 + SHORTS_CACHE_TTL - Duration::from_secs(1)),
            Some(true)
        );
        assert_eq!(cache.get_at("v_ttl", t0 + SHORTS_CACHE_TTL), None);
        assert!(cache.is_empty());
    }

    #[test]
    fn bounded_capacity_evicts_expired_then_lru() {
        let cache = ShortsProbeCache::with_limits(2, Duration::from_secs(60));
        let t0 = Instant::now();
        cache.record_confirmed_at("a", true, t0);
        cache.record_confirmed_at("b", false, t0);
        // "a" を参照して LRU 順位を上げる
        assert_eq!(cache.get_at("a", t0 + Duration::from_secs(1)), Some(true));

        // 3 件目投入で最古参照の "b" が追い出される
        cache.record_confirmed_at("c", true, t0 + Duration::from_secs(2));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get_at("a", t0 + Duration::from_secs(3)), Some(true));
        assert_eq!(cache.get_at("b", t0 + Duration::from_secs(3)), None);
        assert_eq!(cache.get_at("c", t0 + Duration::from_secs(3)), Some(true));

        // 既定上限 1,024 件の有界性を確認
        let full = ShortsProbeCache::new();
        for i in 0..(SHORTS_CACHE_MAX_ENTRIES + 50) {
            full.record_confirmed_at(&format!("v_{i}"), i.is_multiple_of(2), t0);
        }
        assert_eq!(full.len(), SHORTS_CACHE_MAX_ENTRIES);
    }
}
