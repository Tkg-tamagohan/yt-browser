//! VOD 限定・有界 LRU のプロセス内共有マニフェストキャッシュ（CORE-OPT-09 Phase B）。
//!
//! 依存グラフの最下位（葉モジュール）として `prefetch` / `player` / `manager` を参照せず、
//! 循環依存を作らない。バックグラウンド掃除タイマーは一切起動せず、
//! 参照・挿入時の期限判定のみで期限切れエントリを回収する（M5 == 0.0 回/分維持）。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

/// 共有 `ManifestCache` の保持件数上限。
pub(crate) const MANIFEST_CACHE_CAPACITY: usize = 64;
/// 共有 `ManifestCache` に格納するエントリの TTL 上限（45 分）。
/// 個別マニフェストの期限（`expire - 300s` または非含有時 15 分）との最小値へクランプする。
pub(crate) const MANIFEST_CACHE_MAX_TTL: Duration = Duration::from_secs(45 * 60);

/// 先読み解決条件を一意に識別するキー。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PrefetchKey {
    pub(crate) video_id: String,
    pub(crate) ytdl_format: String,
    pub(crate) po_token: Option<String>,
    pub(crate) ytdlp_program: String,
    pub(crate) js_runtime_deno: Option<PathBuf>,
}

/// `ytb-player` の `IpcStreamSource` 互換ペイロード（任意メタヒント付き）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct IpcManifestStreamSource {
    pub(crate) url: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) ext: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) protocol: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) codec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fps: Option<f64>,
}

/// `ytb-player` の `IpcSubtitleSource` 互換ペイロード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct IpcManifestSubtitleSource {
    pub(crate) url: String,
    pub(crate) language: String,
    pub(crate) extension: String,
    pub(crate) automatic: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) headers: BTreeMap<String, String>,
}

/// `ytb-player` の `IpcStreamManifest` 互換ペイロード。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct IpcManifestPayload {
    pub(crate) video: IpcManifestStreamSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) audio: Option<IpcManifestStreamSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) is_live: Option<bool>,
    pub(crate) subtitles: Vec<IpcManifestSubtitleSource>,
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_url: Option<String>,
}

/// 先読み完了済みのマニフェストと有効期限・VOD キャッシュ可否。
#[derive(Debug, Clone)]
pub(crate) struct PrefetchedManifest {
    pub(crate) manifest: IpcManifestPayload,
    pub(crate) expires_at: Instant,
    /// `raw.is_live == Some(false)`・非ライブ/非予定の `live_status`・正の有限長・
    /// 非 HLS（`ytb-player` の `is_hls_stream_source` と同一 3 条件）の全条件を満たす場合のみ `true`。
    /// IPC へは直列化しない。
    pub(crate) vod_cacheable: bool,
    /// 共有キャッシュから Evict されたときに立つ失効フラグ。
    /// `Clone`（TTL クランプ複製や `PrefetchSlot::Ready` 昇格）間で `Arc` 共有する。
    pub(crate) evicted: Arc<AtomicBool>,
}

impl PrefetchedManifest {
    pub(crate) fn is_expired_at(&self, now: Instant) -> bool {
        now >= self.expires_at
    }

    pub(crate) fn is_evicted(&self) -> bool {
        self.evicted.load(Ordering::Acquire)
    }

    pub(crate) fn mark_evicted(&self) {
        self.evicted.store(true, Ordering::Release);
    }

    /// 失効済み（Evict 済み）でも期限切れでもない場合に `true` を返す。
    pub(crate) fn is_usable_at(&self, now: Instant) -> bool {
        !self.is_evicted() && !self.is_expired_at(now)
    }
}

/// 対向 `ytb-player` の `is_hls_stream_source` と同一条件で HLS ストリームか判定する。
pub(crate) fn is_hls_manifest_source(source: &IpcManifestStreamSource) -> bool {
    let proto = source.protocol.to_ascii_lowercase();
    if proto.contains("m3u8") || proto.contains("hls") {
        return true;
    }
    if source.ext.eq_ignore_ascii_case("m3u8") {
        return true;
    }
    let path_without_query = source.url.split(['?', '#']).next().unwrap_or(&source.url);
    path_without_query.to_ascii_lowercase().ends_with(".m3u8")
}

/// `yt-dlp` 生メタデータと選択済みストリームから VOD キャッシュ可否を厳格判定する。
///
/// `IpcManifestPayload.is_live` は `"is_upcoming"` 等を `Some(false)` へ畳むため、
/// 必ず生フィールド `raw_is_live` / `raw_live_status` を直接受け取って判定する。
pub(crate) fn is_vod_cacheable_manifest(
    raw_is_live: Option<bool>,
    raw_live_status: Option<&str>,
    duration_seconds: Option<f64>,
    video: &IpcManifestStreamSource,
    audio: Option<&IpcManifestStreamSource>,
) -> bool {
    let not_live_flag = raw_is_live == Some(false);
    let allowed_live_status = matches!(raw_live_status, None | Some("not_live" | "was_live"));
    let positive_finite_duration = duration_seconds.is_some_and(|d| d.is_finite() && d > 0.0);
    let video_not_hls = !is_hls_manifest_source(video);
    let audio_not_hls = audio.is_none_or(|a| !is_hls_manifest_source(a));
    not_live_flag
        && allowed_live_status
        && positive_finite_duration
        && video_not_hls
        && audio_not_hls
}

struct ManifestCacheState {
    /// 先頭が LRU（最古参照）、末尾が MRU（最新参照）。上限が 64 件と小さいため
    /// 単一 `Vec` で整合性不変条件（重複なし・上限以内・期限切れなし）を自明に保つ。
    entries: Vec<(PrefetchKey, Arc<PrefetchedManifest>)>,
}

/// プロセス内共有の VOD 限定・有界 LRU マニフェストキャッシュ。
pub(crate) struct ManifestCache {
    capacity: usize,
    max_ttl: Duration,
    inner: Mutex<ManifestCacheState>,
}

impl Default for ManifestCache {
    fn default() -> Self {
        Self::new(MANIFEST_CACHE_CAPACITY, MANIFEST_CACHE_MAX_TTL)
    }
}

impl ManifestCache {
    pub(crate) fn new(capacity: usize, max_ttl: Duration) -> Self {
        Self {
            capacity,
            max_ttl,
            inner: Mutex::new(ManifestCacheState {
                entries: Vec::new(),
            }),
        }
    }

    /// 指定時刻 `now` 時点で有効なエントリを返し、MRU 末尾へ移動する。
    /// 期限切れエントリはこのタイミングで掃除する（バックグラウンドタイマー不使用）。
    pub(crate) fn get_at(
        &self,
        key: &PrefetchKey,
        now: Instant,
    ) -> Option<Arc<PrefetchedManifest>> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.retain(|(_, entry)| entry.is_usable_at(now));
        let pos = state.entries.iter().position(|(k, _)| k == key)?;
        let (k, entry) = state.entries.remove(pos);
        let hit = Arc::clone(&entry);
        state.entries.push((k, entry));
        Some(hit)
    }

    /// `vod_cacheable == true` かつ未期限切れ・未失効のエントリのみを TTL 上限でクランプして格納する。
    /// 格納した場合 `true`、対象外または容量 0 で無視した場合 `false` を返す。
    pub(crate) fn insert_at(
        &self,
        key: PrefetchKey,
        entry: Arc<PrefetchedManifest>,
        now: Instant,
    ) -> bool {
        if self.capacity == 0 || !entry.vod_cacheable || !entry.is_usable_at(now) {
            return false;
        }
        let max_expires_at = now.checked_add(self.max_ttl).unwrap_or(entry.expires_at);
        let stored = if entry.expires_at > max_expires_at {
            let mut clamped = (*entry).clone();
            clamped.expires_at = max_expires_at;
            Arc::new(clamped)
        } else {
            entry
        };
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.retain(|(existing_key, existing_entry)| {
            existing_entry.is_usable_at(now) && existing_key != &key
        });
        while state.entries.len() >= self.capacity {
            state.entries.remove(0);
        }
        state.entries.push((key, stored));
        true
    }

    /// 特定の解決キーに一致するエントリを失効印付きで即座に破棄する。
    #[cfg(test)]
    pub(crate) fn evict_key(&self, key: &PrefetchKey) -> bool {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = state.entries.len();
        state.entries.retain(|(k, entry)| {
            if k == key {
                entry.mark_evicted();
                false
            } else {
                true
            }
        });
        state.entries.len() != before
    }

    /// 指定 `video_id` に紐づく全エントリ（画質・PO Token・`yt-dlp` パス・`deno` パス違いを含む）を
    /// 失効印付きで破棄する。配布済みの `PrefetchSlot::Ready` も即座に無効化される。
    pub(crate) fn evict_video(&self, video_id: &str) -> usize {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = state.entries.len();
        state.entries.retain(|(k, entry)| {
            if k.video_id == video_id {
                entry.mark_evicted();
                false
            } else {
                true
            }
        });
        before - state.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_key(video_id: &str, format: &str) -> PrefetchKey {
        PrefetchKey {
            video_id: video_id.to_string(),
            ytdl_format: format.to_string(),
            po_token: None,
            ytdlp_program: "yt-dlp".to_string(),
            js_runtime_deno: None,
        }
    }

    fn make_source(url: &str, ext: &str, protocol: &str) -> IpcManifestStreamSource {
        IpcManifestStreamSource {
            url: url.to_string(),
            headers: BTreeMap::new(),
            ext: ext.to_string(),
            protocol: protocol.to_string(),
            codec: "avc1".to_string(),
            width: Some(1920),
            height: Some(1080),
            fps: Some(30.0),
        }
    }

    fn make_entry(expires_at: Instant, vod_cacheable: bool) -> Arc<PrefetchedManifest> {
        Arc::new(PrefetchedManifest {
            manifest: IpcManifestPayload {
                video: make_source("https://example.invalid/video.mp4", "mp4", "https"),
                audio: None,
                duration_seconds: Some(120.0),
                is_live: Some(false),
                subtitles: Vec::new(),
                title: "test".to_string(),
                source_url: None,
            },
            expires_at,
            vod_cacheable,
            evicted: Arc::default(),
        })
    }

    #[test]
    fn mc_01_lru_evicts_least_recently_used_entry() {
        let now = Instant::now();
        let cache = ManifestCache::new(2, Duration::from_secs(600));
        let k1 = make_key("v1", "best");
        let k2 = make_key("v2", "best");
        let k3 = make_key("v3", "best");

        assert!(cache.insert_at(
            k1.clone(),
            make_entry(now + Duration::from_secs(300), true),
            now
        ));
        assert!(cache.insert_at(
            k2.clone(),
            make_entry(now + Duration::from_secs(300), true),
            now
        ));
        // k1 を参照して MRU に上げ、k2 を LRU へ落とす
        assert!(cache.get_at(&k1, now).is_some());
        assert!(cache.insert_at(
            k3.clone(),
            make_entry(now + Duration::from_secs(300), true),
            now
        ));

        assert_eq!(cache.len(), 2);
        assert!(cache.get_at(&k1, now).is_some());
        assert!(cache.get_at(&k2, now).is_none());
        assert!(cache.get_at(&k3, now).is_some());
    }

    #[test]
    fn mc_02_ttl_clamp_and_lazy_expiry_cleanup() {
        let now = Instant::now();
        let max_ttl = Duration::from_secs(45 * 60);
        let cache = ManifestCache::new(4, max_ttl);
        let k_long = make_key("v_long", "best");
        let k_short = make_key("v_short", "best");

        assert!(cache.insert_at(
            k_long.clone(),
            make_entry(now + Duration::from_secs(2 * 60 * 60), true),
            now,
        ));
        assert!(cache.insert_at(
            k_short.clone(),
            make_entry(now + Duration::from_secs(60), true),
            now,
        ));

        let hit_long = cache.get_at(&k_long, now).expect("long cached");
        assert_eq!(hit_long.expires_at, now + max_ttl);

        // 60 秒経過後は k_short のみが遅延回収される
        assert!(cache
            .get_at(&k_short, now + Duration::from_secs(60))
            .is_none());
        assert_eq!(cache.len(), 1);
        assert!(cache
            .get_at(&k_long, now + Duration::from_secs(45 * 60 - 1))
            .is_some());
        // 45 分到達で上限クランプされた k_long も失効する
        assert!(cache.get_at(&k_long, now + max_ttl).is_none());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn mc_03_rejects_non_vod_or_already_expired_entries() {
        let now = Instant::now();
        let cache = ManifestCache::default();
        assert!(!cache.insert_at(
            make_key("live", "best"),
            make_entry(now + Duration::from_secs(300), false),
            now,
        ));
        assert!(!cache.insert_at(make_key("expired", "best"), make_entry(now, true), now,));
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn mc_04_evict_key_and_evict_video_respect_key_boundaries() {
        let now = Instant::now();
        let cache = ManifestCache::default();
        let k_a_1080 = make_key("vid_a", "1080p");
        let k_a_720 = make_key("vid_a", "720p");
        let k_b_1080 = make_key("vid_b", "1080p");
        let mut k_a_po = make_key("vid_a", "1080p");
        k_a_po.po_token = Some("po-1".to_string());

        let k_a_entry = make_entry(now + Duration::from_secs(2 * 60 * 60), true);
        let k_a_clone_before = Arc::clone(&k_a_entry);
        assert!(cache.insert_at(k_a_1080.clone(), k_a_entry, now));
        let k_a_clamped = cache.get_at(&k_a_1080, now).expect("clamped cached");
        for k in [&k_a_720, &k_a_po, &k_b_1080] {
            assert!(cache.insert_at(
                k.clone(),
                make_entry(now + Duration::from_secs(300), true),
                now
            ));
        }
        assert!(cache.evict_key(&k_a_1080));
        assert!(!cache.evict_key(&k_a_1080));
        assert!(k_a_clone_before.is_evicted());
        assert!(k_a_clamped.is_evicted());
        assert!(!k_a_clamped.is_usable_at(now));
        assert!(cache.get_at(&k_a_1080, now).is_none());
        assert!(cache.get_at(&k_a_720, now).is_some());
        assert!(cache.get_at(&k_a_po, now).is_some());

        let k_a_720_entry = cache.get_at(&k_a_720, now).expect("720 cached");
        assert_eq!(cache.evict_video("vid_a"), 2);
        assert!(k_a_720_entry.is_evicted());
        assert!(cache.get_at(&k_a_720, now).is_none());
        assert!(cache.get_at(&k_a_po, now).is_none());
        assert!(cache.get_at(&k_b_1080, now).is_some());
    }

    #[test]
    fn mc_05_is_vod_cacheable_manifest_strict_four_conditions() {
        let https_mp4 = make_source("https://example.invalid/v.mp4", "mp4", "https");
        let dash_m4a = make_source("https://example.invalid/a.m4a", "m4a", "http_dash_segments");
        assert!(is_vod_cacheable_manifest(
            Some(false),
            Some("not_live"),
            Some(10.0),
            &https_mp4,
            Some(&https_mp4),
        ));
        assert!(is_vod_cacheable_manifest(
            Some(false),
            Some("was_live"),
            Some(120.5),
            &dash_m4a,
            None,
        ));
        assert!(is_vod_cacheable_manifest(
            Some(false),
            None,
            Some(1.0),
            &https_mp4,
            Some(&dash_m4a),
        ));
        // (a) is_live が None または Some(true)
        assert!(!is_vod_cacheable_manifest(
            None,
            Some("not_live"),
            Some(10.0),
            &https_mp4,
            None,
        ));
        assert!(!is_vod_cacheable_manifest(
            Some(true),
            Some("not_live"),
            Some(10.0),
            &https_mp4,
            None,
        ));
        // (b) live_status が is_upcoming / post_live / is_live / その他
        for status in ["is_live", "is_upcoming", "post_live", ""] {
            assert!(!is_vod_cacheable_manifest(
                Some(false),
                Some(status),
                Some(10.0),
                &https_mp4,
                None,
            ));
        }
        // (c) duration が欠落・0・負・非有限
        for dur in [
            None,
            Some(0.0),
            Some(-1.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
        ] {
            assert!(!is_vod_cacheable_manifest(
                Some(false),
                Some("not_live"),
                dur,
                &https_mp4,
                None,
            ));
        }
        // (d) ytb-player の is_hls_stream_source と同一の 3 条件（video / audio 双方）
        for hls_src in [
            make_source("https://example.invalid/v", "mp4", "m3u8_native"),
            make_source("https://example.invalid/v", "mp4", "https+M3U8"),
            make_source("https://example.invalid/v", "mp4", "hls"),
            make_source("https://example.invalid/v", "mp4", "https_HLS"),
            make_source("https://example.invalid/v", "M3U8", "https"),
            make_source("https://example.invalid/index.m3u8", "", ""),
            make_source("https://example.invalid/index.M3U8?foo=1#bar", "", "https"),
        ] {
            assert!(
                !is_vod_cacheable_manifest(
                    Some(false),
                    Some("not_live"),
                    Some(10.0),
                    &hls_src,
                    None,
                ),
                "video HLS rejected: {hls_src:?}"
            );
            assert!(
                !is_vod_cacheable_manifest(
                    Some(false),
                    Some("not_live"),
                    Some(10.0),
                    &https_mp4,
                    Some(&hls_src),
                ),
                "audio HLS rejected: {hls_src:?}"
            );
        }
    }

    #[test]
    fn mc_06_default_capacity_is_bounded_at_64() {
        let now = Instant::now();
        let cache = ManifestCache::default();
        for i in 0..80 {
            assert!(cache.insert_at(
                make_key(&format!("v{i}"), "best"),
                make_entry(now + Duration::from_secs(300), true),
                now,
            ));
        }
        assert_eq!(cache.len(), MANIFEST_CACHE_CAPACITY);
        assert!(cache.get_at(&make_key("v0", "best"), now).is_none());
        assert!(cache.get_at(&make_key("v15", "best"), now).is_none());
        assert!(cache.get_at(&make_key("v16", "best"), now).is_some());
        assert!(cache.get_at(&make_key("v79", "best"), now).is_some());
    }
}
