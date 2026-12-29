//! `VideoActions` 行アクション（お気に入り・プレイリスト・あとで見る）の状態管理と
//! `VideoRef` 変換・サムネイルフォールバック URL 生成の純粋ロジック。
//!
//! `src/lib/video-actions.svelte.ts` および `src/lib/VideoRow.svelte` と同等の仕様を提供する。

use std::collections::HashSet;

#[cfg(test)]
use ytb_core::model::WatchHistory;
use ytb_core::model::{
    FavoriteEntry, FeedItem, Playlist, PlaylistEntry, SearchResult, VideoRef, WatchLaterEntry,
};

/// 動画サムネイル URL が許可された HTTPS 画像ホスト（YouTube / Twitch 公式 CDN）かを検証する（CWE-918 対策）。
///
/// `ytb_core::model::is_allowed_thumbnail_url` と同一の防御境界を GPUI 側にも適用する。
pub fn is_allowed_thumbnail_url(url: &str) -> bool {
    ytb_core::model::is_allowed_thumbnail_url(url)
}

/// サムネイル欠落時または取得失敗時に使用するフォールバック URL（`mqdefault.jpg`）を生成する。
/// YouTube 動画 ID 以外（Twitch 等）は `i.ytimg.com` へフォールバックせず空文字列を返す。
pub fn fallback_thumbnail_url(video_id: &str) -> String {
    if ytb_core::model::is_video_id(video_id) {
        format!("https://i.ytimg.com/vi/{video_id}/mqdefault.jpg")
    } else {
        String::new()
    }
}

/// 動画行の初回取得 URL を返す。
/// `thumbnail_url` が未指定・空白のみ・非許可スキーム／ホストの場合、YouTube は `mqdefault.jpg`
/// へフォールバックし、Twitch 等は空文字列を返す。
pub fn initial_thumbnail_url(video_id: &str, thumbnail_url: Option<&str>) -> String {
    match thumbnail_url
        .map(str::trim)
        .filter(|s| is_allowed_thumbnail_url(s))
    {
        Some(url) => url.to_string(),
        None => fallback_thumbnail_url(video_id),
    }
}

/// `SearchResult` から `VideoRef` へ変換する。
pub fn video_ref_from_search(r: &SearchResult) -> VideoRef {
    VideoRef {
        video_id: r.video_id.clone(),
        title: r.title.clone(),
        channel_id: r.channel_id.clone(),
        channel_title: r.channel_title.clone(),
        thumbnail_url: r.thumbnail_url.clone(),
    }
}

/// `FeedItem` から `VideoRef` へ変換する。
pub fn video_ref_from_feed(item: &FeedItem) -> VideoRef {
    VideoRef {
        video_id: item.video_id.clone(),
        title: item.title.clone(),
        channel_id: Some(item.channel_id.clone()),
        channel_title: item.channel_title.clone(),
        thumbnail_url: item.thumbnail_url.clone(),
    }
}

/// `FavoriteEntry` から `VideoRef` へ変換する。
#[allow(dead_code)]
pub fn video_ref_from_favorite(entry: &FavoriteEntry) -> VideoRef {
    VideoRef {
        video_id: entry.video_id.clone(),
        title: entry.title.clone(),
        channel_id: entry.channel_id.clone(),
        channel_title: entry.channel_title.clone(),
        thumbnail_url: entry.thumbnail_url.clone(),
    }
}

/// `WatchLaterEntry` から `VideoRef` へ変換する。
#[allow(dead_code)]
pub fn video_ref_from_watch_later(entry: &WatchLaterEntry) -> VideoRef {
    VideoRef {
        video_id: entry.video_id.clone(),
        title: entry.title.clone(),
        channel_id: entry.channel_id.clone(),
        channel_title: entry.channel_title.clone(),
        thumbnail_url: entry.thumbnail_url.clone(),
    }
}

/// `PlaylistEntry` から `VideoRef` へ変換する。
#[allow(dead_code)]
pub fn video_ref_from_playlist_entry(entry: &PlaylistEntry) -> VideoRef {
    VideoRef {
        video_id: entry.video_id.clone(),
        title: entry.title.clone(),
        channel_id: entry.channel_id.clone(),
        channel_title: entry.channel_title.clone(),
        thumbnail_url: entry.thumbnail_url.clone(),
    }
}

/// `WatchHistory` から `VideoRef` へ変換する（サムネイルは `None`）。
#[cfg(test)]
pub fn video_ref_from_history(entry: &WatchHistory) -> VideoRef {
    VideoRef {
        video_id: entry.video_id.clone(),
        title: entry.title.clone(),
        channel_id: entry.channel_id.clone(),
        channel_title: entry.channel_title.clone(),
        thumbnail_url: None,
    }
}

/// 行アクション用のライブラリ状態（お気に入り ID 集合・プレイリスト一覧・あとで見る ID 集合）と
/// 要求世代 `load_seq` を保持する状態コンテナ。
#[derive(Clone, Debug, Default)]
pub struct VideoActionState {
    pub fav_ids: HashSet<String>,
    pub playlists: Vec<Playlist>,
    pub watch_later_ids: HashSet<String>,
    load_seq: u64,
    pub resync_on_change: bool,
}

impl VideoActionState {
    pub fn new(resync_on_change: bool) -> Self {
        Self {
            fav_ids: HashSet::new(),
            playlists: Vec::new(),
            watch_later_ids: HashSet::new(),
            load_seq: 0,
            resync_on_change,
        }
    }

    /// 新しい非同期再取得を発行し、照合用の要求世代番号を返す。
    pub fn begin_load(&mut self) -> u64 {
        self.load_seq = self.load_seq.wrapping_add(1);
        self.load_seq
    }

    /// 現在の要求世代番号を返す。
    pub fn current_load_seq(&self) -> u64 {
        self.load_seq
    }

    /// 非同期再取得の応答を適用する。より新しい要求が発行済みなら古い応答を破棄して `false` を返す。
    pub fn apply_load(
        &mut self,
        seq: u64,
        fav_ids: HashSet<String>,
        playlists: Vec<Playlist>,
        watch_later_ids: HashSet<String>,
    ) -> bool {
        if seq != self.load_seq {
            return false;
        }
        self.fav_ids = fav_ids;
        self.playlists = playlists;
        self.watch_later_ids = watch_later_ids;
        true
    }

    pub fn is_faved(&self, video_id: &str) -> bool {
        self.fav_ids.contains(video_id)
    }

    pub fn is_watch_later(&self, video_id: &str) -> bool {
        self.watch_later_ids.contains(video_id)
    }

    /// お気に入りトグル成功時のローカル即時反映。`resync_on_change` が真なら再同期要として `true` を返す。
    pub fn on_fav_change(&mut self, video_id: &str, faved: bool) -> bool {
        if faved {
            self.fav_ids.insert(video_id.to_string());
        } else {
            self.fav_ids.remove(video_id);
        }
        self.resync_on_change
    }

    /// プレイリスト新規作成成功時のローカル即時反映。`resync_on_change` が真なら `true` を返す。
    pub fn on_playlist_created(&mut self, pl: Playlist) -> bool {
        if !self.playlists.iter().any(|p| p.id == pl.id) {
            self.playlists.push(pl);
        }
        self.resync_on_change
    }

    /// あとで見るトグル成功時のローカル即時反映。`resync_on_change` が真なら `true` を返す。
    pub fn on_watch_later_change(&mut self, video_id: &str, watch_later: bool) -> bool {
        if watch_later {
            self.watch_later_ids.insert(video_id.to_string());
        } else {
            self.watch_later_ids.remove(video_id);
        }
        self.resync_on_change
    }

    /// 既存プレイリストへ動画追加成功時の通知。`resync_on_change` が真なら再同期要として `true` を返す。
    pub fn on_playlist_added(&self) -> bool {
        self.resync_on_change
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_playlist(id: i64, name: &str, count: i64) -> Playlist {
        Playlist {
            id,
            name: name.to_string(),
            sort_order: id,
            item_count: count,
            source_list_id: None,
            synced_at: None,
        }
    }

    /// VA-01: `load_seq` により古い非同期応答は破棄され、最新世代のみが反映される。
    #[test]
    fn va_01_load_seq_drops_stale_responses() {
        let mut state = VideoActionState::new(true);
        let seq1 = state.begin_load();
        let seq2 = state.begin_load();
        assert_ne!(seq1, seq2);

        // 先に最新世代 seq2 が反映されたあと、遅延した seq1 が届いても上書きしない
        let applied_new = state.apply_load(
            seq2,
            HashSet::from(["vidNew00001".to_string()]),
            vec![sample_playlist(2, "New", 3)],
            HashSet::from(["wlNew000001".to_string()]),
        );
        assert!(applied_new);

        let applied_stale = state.apply_load(
            seq1,
            HashSet::from(["vidOld00001".to_string()]),
            vec![sample_playlist(1, "Old", 1)],
            HashSet::new(),
        );
        assert!(!applied_stale);

        assert!(state.is_faved("vidNew00001"));
        assert!(!state.is_faved("vidOld00001"));
        assert_eq!(state.playlists.len(), 1);
        assert_eq!(state.playlists[0].id, 2);
        assert!(state.is_watch_later("wlNew000001"));
    }

    /// VA-02: お気に入り・あとで見るトグルのローカル即時反映と `resync_on_change` 判定。
    #[test]
    fn va_02_fav_and_watch_later_toggles_and_resync_flag() {
        let mut with_resync = VideoActionState::new(true);
        assert!(with_resync.on_fav_change("jNQXAC9IVRw", true));
        assert!(with_resync.is_faved("jNQXAC9IVRw"));
        assert!(with_resync.on_fav_change("jNQXAC9IVRw", false));
        assert!(!with_resync.is_faved("jNQXAC9IVRw"));

        assert!(with_resync.on_watch_later_change("jNQXAC9IVRw", true));
        assert!(with_resync.is_watch_later("jNQXAC9IVRw"));
        assert!(with_resync.on_watch_later_change("jNQXAC9IVRw", false));
        assert!(!with_resync.is_watch_later("jNQXAC9IVRw"));

        let mut without_resync = VideoActionState::new(false);
        assert!(!without_resync.on_fav_change("jNQXAC9IVRw", true));
        assert!(!without_resync.on_watch_later_change("jNQXAC9IVRw", true));
        assert!(!without_resync.on_playlist_added());
    }

    /// VA-03: プレイリスト新規作成の追記・重複抑止と `resync_on_change` 収束。
    #[test]
    fn va_03_playlist_created_appends_and_resync_flag() {
        let mut state = VideoActionState::new(true);
        let pl = sample_playlist(10, "作業用", 0);
        assert!(state.on_playlist_created(pl.clone()));
        assert_eq!(state.playlists.len(), 1);
        assert_eq!(state.playlists[0].name, "作業用");

        // 同一 ID の二重追加は重複させない
        assert!(state.on_playlist_created(pl));
        assert_eq!(state.playlists.len(), 1);
        assert!(state.on_playlist_added());
    }

    /// VA-04: 各モデル型から `VideoRef` への変換ヘルパ。
    #[test]
    fn va_04_video_ref_conversions() {
        let sr = SearchResult {
            video_id: "jNQXAC9IVRw".to_string(),
            title: "Me at the zoo".to_string(),
            channel_id: Some("UC4QobU6STFB0P71PMvOGN5A".to_string()),
            uploader_id: Some("@jawed".to_string()),
            channel_title: Some("jawed".to_string()),
            duration_sec: Some(19),
            view_count: Some(100),
            thumbnail_url: Some("https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg".to_string()),
        };
        let vr = video_ref_from_search(&sr);
        assert_eq!(vr.video_id, "jNQXAC9IVRw");
        assert_eq!(vr.title, "Me at the zoo");
        assert_eq!(vr.channel_id.as_deref(), Some("UC4QobU6STFB0P71PMvOGN5A"));
        assert_eq!(vr.channel_title.as_deref(), Some("jawed"));
        assert_eq!(
            vr.thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg")
        );

        let wh = WatchHistory {
            video_id: "jNQXAC9IVRw".to_string(),
            title: "Me at the zoo".to_string(),
            channel_id: None,
            channel_title: None,
            position_sec: 10,
            duration_sec: Some(19),
            last_watched_at: "2026-01-01T00:00:00Z".to_string(),
            completed: false,
        };
        let vr_hist = video_ref_from_history(&wh);
        assert_eq!(vr_hist.video_id, "jNQXAC9IVRw");
        assert!(vr_hist.thumbnail_url.is_none());
    }

    /// VA-05: サムネイルフォールバック URL (`mqdefault.jpg`) と初回 URL 解決。
    #[test]
    fn va_05_thumbnail_url_fallback() {
        assert_eq!(
            fallback_thumbnail_url("jNQXAC9IVRw"),
            "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg"
        );
        assert_eq!(
            initial_thumbnail_url(
                "jNQXAC9IVRw",
                Some("https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg")
            ),
            "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg"
        );
        assert_eq!(
            initial_thumbnail_url("jNQXAC9IVRw", None),
            "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg"
        );
        assert_eq!(
            initial_thumbnail_url("jNQXAC9IVRw", Some("   ")),
            "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg"
        );
    }

    /// VA-06: サムネイル URL 検証で非 HTTPS・非許可ホスト・認証情報・ポート指定を拒否しフォールバックする。
    #[test]
    fn va_06_thumbnail_url_allowlist_blocks_ssrf_and_invalid_urls() {
        for ok in [
            "https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg",
            "https://i9.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg",
            "https://ytimg.com/vi/jNQXAC9IVRw/default.jpg",
            "https://yt3.ggpht.com/ytc/sample=s88-c-k-c0x00ffffff-no-rj",
            "https://ggpht.com/avatar.jpg",
        ] {
            assert!(is_allowed_thumbnail_url(ok), "expected allowed: {ok}");
            assert_eq!(initial_thumbnail_url("jNQXAC9IVRw", Some(ok)), ok);
        }

        let fb = "https://i.ytimg.com/vi/jNQXAC9IVRw/mqdefault.jpg";
        for bad in [
            "http://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg",
            "http://127.0.0.1:8080/secret",
            "https://127.0.0.1/secret",
            "https://example.com/tracker.png",
            "https://evil-ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg",
            "https://user:pass@i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg",
            "https://i.ytimg.com:8443/vi/jNQXAC9IVRw/hqdefault.jpg",
            "//i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg",
            "file:///C:/Windows/win.ini",
        ] {
            assert!(!is_allowed_thumbnail_url(bad), "expected rejected: {bad}");
            assert_eq!(initial_thumbnail_url("jNQXAC9IVRw", Some(bad)), fb);
        }
    }

    /// VA-07: Twitch 公式画像 CDN を許可し、欠落・拒否時に `i.ytimg.com` へフォールバックしない。
    #[test]
    fn va_07_twitch_thumbnail_allowlist_and_no_youtube_fallback() {
        let tw_id = "tw:live:shroud";
        let ok = "https://static-cdn.jtvnw.net/previews-ttv/live_user_shroud-320x180.jpg";
        assert!(is_allowed_thumbnail_url(ok));
        assert_eq!(initial_thumbnail_url(tw_id, Some(ok)), ok);
        assert_eq!(fallback_thumbnail_url(tw_id), "");
        assert_eq!(initial_thumbnail_url(tw_id, None), "");
        assert_eq!(
            initial_thumbnail_url(tw_id, Some("https://evil.example/x.jpg")),
            ""
        );
        assert_eq!(
            initial_thumbnail_url(tw_id, Some("https://:@static-cdn.jtvnw.net/x.jpg")),
            ""
        );
    }
}
