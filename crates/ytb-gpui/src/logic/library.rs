//! ライブラリ画面 `/library` 向けの純粋ロジック（`history-logic.ts`・`stats-logic.ts`・`library-search-logic.ts` 準拠）。
//!
//! 兄弟サブモジュールへの依存を持たず、`i18n` と `ytb_core::model` のみへ依存する。

use std::collections::HashSet;
use std::ops::Range;

use ytb_core::model::{
    FavoriteEntry, LibrarySearchItem, LibrarySource, Playlist, VideoRef, WatchHistory,
    WatchLaterEntry,
};

use crate::i18n::{t, t_fmt, Language};

/// 履歴 1 ページの取得件数（Svelte 版 `HISTORY_PAGE` 準拠）。
pub const LIBRARY_HISTORY_PAGE_LIMIT: u32 = 500;
/// ライブラリ横断検索の取得上限件数（Svelte 版 `SEARCH_LIMIT` 準拠）。
pub const LIBRARY_SEARCH_LIMIT: u32 = 200;
/// 履歴検索・横断検索の入力デバウンス時間（ms、Svelte 版 `SEARCH_DEBOUNCE_MS` 準拠）。
pub const LIBRARY_SEARCH_DEBOUNCE_MS: u64 = 180;

/// ライブラリ画面のサービス絞り込み選択肢。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LibraryServiceFilter {
    #[default]
    All,
    YouTube,
    Twitch,
}

impl LibraryServiceFilter {
    pub const ALL: &'static [LibraryServiceFilter] = &[
        LibraryServiceFilter::All,
        LibraryServiceFilter::YouTube,
        LibraryServiceFilter::Twitch,
    ];

    pub const fn label_key(self) -> &'static str {
        match self {
            Self::All => "feed.filters.serviceAll",
            Self::YouTube => "feed.filters.serviceYoutube",
            Self::Twitch => "feed.filters.serviceTwitch",
        }
    }

    /// DB クエリ側サービス絞り込み引数へ変換する（#703 案 B）。
    pub const fn as_db_filter(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::YouTube => Some("youtube"),
            Self::Twitch => Some("twitch"),
        }
    }

    pub fn matches_video_id(self, video_id: &str) -> bool {
        let kind = ytb_core::model::service_kind_for_media_id(video_id);
        match self {
            Self::All => true,
            Self::YouTube => kind != Some(ytb_core::model::ServiceKind::Twitch),
            Self::Twitch => kind == Some(ytb_core::model::ServiceKind::Twitch),
        }
    }
}

/// `/library` 画面の 6 タブ種別。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LibraryTab {
    #[default]
    History,
    Favorites,
    Playlists,
    WatchLater,
    Search,
    Stats,
}

impl LibraryTab {
    pub const ALL: [LibraryTab; 6] = [
        LibraryTab::History,
        LibraryTab::Favorites,
        LibraryTab::Playlists,
        LibraryTab::WatchLater,
        LibraryTab::Search,
        LibraryTab::Stats,
    ];

    pub fn label_key(self) -> &'static str {
        match self {
            LibraryTab::History => "library.tab.history",
            LibraryTab::Favorites => "library.tab.favorites",
            LibraryTab::Playlists => "library.tab.playlists",
            LibraryTab::WatchLater => "library.tab.watchLater",
            LibraryTab::Search => "library.tab.search",
            LibraryTab::Stats => "library.tab.stats",
        }
    }
}

/// 履歴一覧の次ページを既表示一覧へ追記する（`video_id` 重複除去）。
/// 既存一覧の並びを維持し、重複する `video_id`（次ページ内重複も含む）は除外する。
pub fn merge_history_page(current: &[WatchHistory], page: Vec<WatchHistory>) -> Vec<WatchHistory> {
    let mut seen: HashSet<String> = current.iter().map(|h| h.video_id.clone()).collect();
    let mut out = current.to_vec();
    for item in page {
        if seen.insert(item.video_id.clone()) {
            out.push(item);
        }
    }
    out
}

/// 視聴履歴 1 件の進捗表示種別。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryProgress {
    /// `completed == true`（視聴済み）。
    Completed,
    /// `duration_sec > 0` のときの丸め済み百分率（`0..=100`）。
    Percent(u8),
    /// 進捗表示なし（未完了かつ `duration_sec` 未確定または 0 以下）。
    None,
}

/// 視聴履歴の進捗状態を計算する（`completed` 優先、`duration_sec > 0` 時は百分率丸め 0..=100）。
pub fn history_progress(
    completed: bool,
    position_sec: i64,
    duration_sec: Option<i64>,
) -> HistoryProgress {
    if completed {
        return HistoryProgress::Completed;
    }
    let Some(dur) = duration_sec.filter(|&d| d > 0) else {
        return HistoryProgress::None;
    };
    let pos = position_sec.max(0) as f64;
    let pct = ((pos / dur as f64) * 100.0).round().clamp(0.0, 100.0) as u8;
    HistoryProgress::Percent(pct)
}

/// 視聴履歴の進捗文字列を生成する（表示不要時は `None`）。
pub fn format_history_progress(lang: Language, entry: &WatchHistory) -> Option<String> {
    match history_progress(entry.completed, entry.position_sec, entry.duration_sec) {
        HistoryProgress::Completed => Some(t(lang, "library.history.completed").to_string()),
        HistoryProgress::Percent(pct) => {
            let pct_s = pct.to_string();
            Some(t_fmt(
                lang,
                "library.history.progress",
                &[("percent", &pct_s)],
            ))
        }
        HistoryProgress::None => None,
    }
}

/// 履歴行に「先頭から再生」ボタンを表示すべきか（`!completed && position_sec > 0`）。
pub fn can_play_from_start(entry: &WatchHistory) -> bool {
    !entry.completed && entry.position_sec > 0
}

/// 秒数を視聴時間の言語別表記に整形する（`src/lib/stats-logic.ts` 準拠）。
///
/// - 1 時間以上: `N時間M分` / `Nh Mm`（秒切り捨て、分 0 なら `N時間` / `Nh`）
/// - 1 時間未満: `M分S秒` / `Mm Ss`（秒 0 なら `M分` / `Mm`）
/// - 1 分未満: `S秒` / `Ss`
/// - 0 以下: `0秒` / `0s`
pub fn fmt_watch_sec(lang: Language, sec: i64) -> String {
    if sec <= 0 {
        return t_fmt(lang, "library.stats.dur.s", &[("s", "0")]);
    }
    let h = sec / 3600;
    let m = (sec % 3600) / 60;
    let s = sec % 60;
    if h > 0 {
        let hs = h.to_string();
        if m > 0 {
            let ms = m.to_string();
            t_fmt(lang, "library.stats.dur.hm", &[("h", &hs), ("m", &ms)])
        } else {
            t_fmt(lang, "library.stats.dur.h", &[("h", &hs)])
        }
    } else if m > 0 {
        let ms = m.to_string();
        if s > 0 {
            let ss = s.to_string();
            t_fmt(lang, "library.stats.dur.ms", &[("m", &ms), ("s", &ss)])
        } else {
            t_fmt(lang, "library.stats.dur.m", &[("m", &ms)])
        }
    } else {
        let ss = s.to_string();
        t_fmt(lang, "library.stats.dur.s", &[("s", &ss)])
    }
}

/// 横断検索クエリの前後空白を除去する。空文字列は未検索として扱う。
pub fn normalize_library_search_query(raw: &str) -> &str {
    raw.trim()
}

/// 横断検索ヒット区分の正準順（`history` → `favorites` → `playlists` → `watchLater`）。
#[cfg(test)]
pub const LIBRARY_SOURCE_ORDER: [LibrarySource; 4] = [
    LibrarySource::History,
    LibrarySource::Favorites,
    LibrarySource::Playlists,
    LibrarySource::WatchLater,
];

fn library_source_order_index(src: LibrarySource) -> usize {
    match src {
        LibrarySource::History => 0,
        LibrarySource::Favorites => 1,
        LibrarySource::Playlists => 2,
        LibrarySource::WatchLater => 3,
    }
}

/// ヒット区分を正準順（`history` → `favorites` → `playlists` → `watchLater`）へ並べ替える。
pub fn sort_library_sources(sources: &[LibrarySource]) -> Vec<LibrarySource> {
    let mut out = sources.to_vec();
    out.sort_by_key(|&s| library_source_order_index(s));
    out
}

/// 区分名文字列を正準順（`history` → `favorites` → `playlists` → `watchLater`）へ並べ替える。
/// 既知外の値は元の相対順を保って末尾へ寄せる。
#[cfg(test)]
pub fn sort_library_source_names<'a>(sources: &[&'a str]) -> Vec<&'a str> {
    let mut out = sources.to_vec();
    out.sort_by_key(|&s| match s {
        "history" => 0usize,
        "favorites" => 1,
        "playlists" => 2,
        "watchLater" => 3,
        _ => 4,
    });
    out
}

/// ヒット区分の表示ラベル用 i18n キーを返す。
pub fn library_source_label_key(src: LibrarySource) -> &'static str {
    match src {
        LibrarySource::History => "library.search.source.history",
        LibrarySource::Favorites => "library.search.source.favorites",
        LibrarySource::Playlists => "library.search.source.playlists",
        LibrarySource::WatchLater => "library.search.source.watchLater",
    }
}

/// 視聴統計のチャンネル表示名を解決する（`channel_title || channel_id || 不明`）。
pub fn stats_channel_display_name(
    channel_title: Option<&str>,
    channel_id: Option<&str>,
    lang: Language,
) -> String {
    if let Some(title) = channel_title.map(str::trim).filter(|s| !s.is_empty()) {
        return title.to_string();
    }
    if let Some(id) = channel_id.map(str::trim).filter(|s| !s.is_empty()) {
        return id.to_string();
    }
    t(lang, "library.stats.unknownChannel").to_string()
}

/// `WatchHistory` から共有 `VideoRef` を生成する（タイトル空時は `video_id` フォールバック）。
pub fn video_ref_from_history(h: &WatchHistory) -> VideoRef {
    VideoRef {
        video_id: h.video_id.clone(),
        title: if h.title.is_empty() {
            h.video_id.clone()
        } else {
            h.title.clone()
        },
        channel_id: h.channel_id.clone(),
        channel_title: h.channel_title.clone(),
        thumbnail_url: None,
    }
}

/// `FavoriteEntry` から共有 `VideoRef` を生成する。
pub fn video_ref_from_favorite(f: &FavoriteEntry) -> VideoRef {
    VideoRef {
        video_id: f.video_id.clone(),
        title: if f.title.is_empty() {
            f.video_id.clone()
        } else {
            f.title.clone()
        },
        channel_id: f.channel_id.clone(),
        channel_title: f.channel_title.clone(),
        thumbnail_url: f.thumbnail_url.clone(),
    }
}

/// `WatchLaterEntry` から共有 `VideoRef` を生成する。
pub fn video_ref_from_watch_later(w: &WatchLaterEntry) -> VideoRef {
    VideoRef {
        video_id: w.video_id.clone(),
        title: if w.title.is_empty() {
            w.video_id.clone()
        } else {
            w.title.clone()
        },
        channel_id: w.channel_id.clone(),
        channel_title: w.channel_title.clone(),
        thumbnail_url: w.thumbnail_url.clone(),
    }
}

/// `LibrarySearchItem` から共有 `VideoRef` を生成する（タイトル空時は `video_id` フォールバック）。
pub fn video_ref_from_library_search(it: &LibrarySearchItem) -> VideoRef {
    VideoRef {
        video_id: it.video_id.clone(),
        title: if it.title.is_empty() {
            it.video_id.clone()
        } else {
            it.title.clone()
        },
        channel_id: it.channel_id.clone(),
        channel_title: it.channel_title.clone(),
        thumbnail_url: it.thumbnail_url.clone(),
    }
}

/// 履歴検索入力変更時にデバウンス待機すべきか（空白のみ・空文字は即時クリア読込）。
pub fn should_debounce_history_query(query: &str) -> bool {
    !query.trim().is_empty()
}

/// お気に入り一覧から指定 `video_id` の `VideoRef` を解決する（未見時は最小 `VideoRef` フォールバック）。
pub fn resolve_favorite_video_ref(favorites: &[FavoriteEntry], video_id: String) -> VideoRef {
    favorites
        .iter()
        .find(|f| f.video_id == video_id)
        .map(video_ref_from_favorite)
        .unwrap_or(VideoRef {
            video_id,
            title: String::new(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        })
}

/// あとで見る一覧から指定 `video_id` の `VideoRef` を解決する（未見時は最小 `VideoRef` フォールバック）。
pub fn resolve_watch_later_video_ref(
    watch_later: &[WatchLaterEntry],
    video_id: String,
) -> VideoRef {
    watch_later
        .iter()
        .find(|w| w.video_id == video_id)
        .map(video_ref_from_watch_later)
        .unwrap_or(VideoRef {
            video_id,
            title: String::new(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
        })
}

/// 一覧の件数・アンカー・可視件数からクランプ済み可視インデックス範囲を返す（空一覧は `None`）。
pub fn clamped_library_visible_range(
    len: usize,
    anchor: usize,
    visible_count: usize,
) -> Option<Range<usize>> {
    if len == 0 {
        return None;
    }
    let clamped_anchor = anchor.min(len - 1);
    let vis_count = visible_count.max(1);
    Some(clamped_anchor..clamped_anchor.saturating_add(vis_count).min(len))
}

/// インポート時の任意プレイリスト名入力を正規化する（空白のみは `None`）。
pub fn normalize_optional_playlist_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// プレイリスト一覧に同一 ID がまだ無い場合のみ末尾へ追加したスナップショットを返す。
pub fn append_playlist_if_absent(playlists: &[Playlist], created: Playlist) -> Vec<Playlist> {
    let mut next = playlists.to_vec();
    if !next.iter().any(|p| p.id == created.id) {
        next.push(created);
    }
    next
}

/// プレイリスト一覧内の該当 ID 要素を更新済みスナップショットへ差し替える。
pub fn replace_playlist_in_snapshot(playlists: &[Playlist], updated: &Playlist) -> Vec<Playlist> {
    let mut next = playlists.to_vec();
    for p in &mut next {
        if p.id == updated.id {
            *p = updated.clone();
        }
    }
    next
}

/// プレイリスト一覧内の該当 ID の `synced_at` のみをフォールバック更新したスナップショットを返す。
pub fn update_playlist_synced_at_in_snapshot(
    playlists: &[Playlist],
    playlist_id: i64,
    synced_at: Option<&str>,
) -> Vec<Playlist> {
    let mut next = playlists.to_vec();
    for p in &mut next {
        if p.id == playlist_id {
            p.synced_at = synced_at.map(str::to_string);
        }
    }
    next
}

/// プレイリスト一覧から指定 ID の表示名を解決する（未見時は空文字列）。
pub fn find_playlist_name(playlists: &[Playlist], playlist_id: i64) -> String {
    playlists
        .iter()
        .find(|p| p.id == playlist_id)
        .map(|p| p.name.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_history(
        video_id: &str,
        position_sec: i64,
        duration_sec: Option<i64>,
        completed: bool,
    ) -> WatchHistory {
        WatchHistory {
            video_id: video_id.to_string(),
            title: format!("Title {video_id}"),
            channel_id: Some("UCtest".to_string()),
            channel_title: Some("Channel".to_string()),
            position_sec,
            duration_sec,
            last_watched_at: "2026-04-01T10:00:00Z".to_string(),
            completed,
        }
    }

    /// LB-01: `merge_history_page` は次ページを末尾追記し、既表示および次ページ内の `video_id` 重複を除去する。
    #[test]
    fn lb_01_merge_history_page_appends_and_deduplicates() {
        let current = vec![
            sample_history("vidA", 10, Some(100), false),
            sample_history("vidB", 20, Some(100), false),
        ];
        let page = vec![
            sample_history("vidB", 30, Some(100), false),
            sample_history("vidC", 40, Some(100), false),
            sample_history("vidC", 50, Some(100), false),
            sample_history("vidD", 60, Some(100), false),
        ];
        let merged = merge_history_page(&current, page);
        let ids: Vec<&str> = merged.iter().map(|h| h.video_id.as_str()).collect();
        assert_eq!(ids, vec!["vidA", "vidB", "vidC", "vidD"]);
        // 既存行の内容が維持されること
        assert_eq!(merged[1].position_sec, 20);
    }

    /// LB-02: 視聴進捗判定は `completed` 優先、`duration_sec > 0` で 0..=100 丸め、それ以外は非表示。
    #[test]
    fn lb_02_history_progress_and_play_from_start() {
        // completed 優先（position/duration に関係なく Completed）
        assert_eq!(
            history_progress(true, 10, Some(100)),
            HistoryProgress::Completed
        );
        assert_eq!(history_progress(true, 0, None), HistoryProgress::Completed);

        // 百分率丸めと 0..=100 クランプ
        assert_eq!(
            history_progress(false, 50, Some(200)),
            HistoryProgress::Percent(25)
        );
        assert_eq!(
            history_progress(false, 2, Some(3)),
            HistoryProgress::Percent(67)
        );
        assert_eq!(
            history_progress(false, 999, Some(100)),
            HistoryProgress::Percent(100)
        );
        assert_eq!(
            history_progress(false, -10, Some(100)),
            HistoryProgress::Percent(0)
        );

        // duration 未確定・0 以下は None
        assert_eq!(history_progress(false, 30, None), HistoryProgress::None);
        assert_eq!(history_progress(false, 30, Some(0)), HistoryProgress::None);
        assert_eq!(history_progress(false, 30, Some(-5)), HistoryProgress::None);

        // i18n 整形と「先頭から再生」表示条件
        let in_progress = sample_history("v1", 45, Some(90), false);
        assert_eq!(
            format_history_progress(Language::Ja, &in_progress).as_deref(),
            Some("50% 視聴済み")
        );
        assert_eq!(
            format_history_progress(Language::En, &in_progress).as_deref(),
            Some("50% watched")
        );
        assert!(can_play_from_start(&in_progress));

        let done = sample_history("v2", 90, Some(90), true);
        assert_eq!(
            format_history_progress(Language::Ja, &done).as_deref(),
            Some("視聴済み")
        );
        assert!(!can_play_from_start(&done));

        let at_zero = sample_history("v3", 0, Some(90), false);
        assert!(!can_play_from_start(&at_zero));
    }

    /// LB-03: `fmt_watch_sec` の各境界（0 以下・1 分未満・1 時間未満・1 時間以上、JA/EN）。
    #[test]
    fn lb_03_fmt_watch_sec_boundaries() {
        assert_eq!(fmt_watch_sec(Language::Ja, 0), "0秒");
        assert_eq!(fmt_watch_sec(Language::Ja, -1), "0秒");
        assert_eq!(fmt_watch_sec(Language::Ja, -3600), "0秒");
        assert_eq!(fmt_watch_sec(Language::Ja, 1), "1秒");
        assert_eq!(fmt_watch_sec(Language::Ja, 59), "59秒");
        assert_eq!(fmt_watch_sec(Language::Ja, 60), "1分");
        assert_eq!(fmt_watch_sec(Language::Ja, 75), "1分15秒");
        assert_eq!(fmt_watch_sec(Language::Ja, 3599), "59分59秒");
        assert_eq!(fmt_watch_sec(Language::Ja, 3600), "1時間");
        assert_eq!(fmt_watch_sec(Language::Ja, 3659), "1時間");
        assert_eq!(fmt_watch_sec(Language::Ja, 3661), "1時間1分");
        assert_eq!(fmt_watch_sec(Language::Ja, 45296), "12時間34分");

        assert_eq!(fmt_watch_sec(Language::En, 0), "0s");
        assert_eq!(fmt_watch_sec(Language::En, -1), "0s");
        assert_eq!(fmt_watch_sec(Language::En, -3600), "0s");
        assert_eq!(fmt_watch_sec(Language::En, 1), "1s");
        assert_eq!(fmt_watch_sec(Language::En, 59), "59s");
        assert_eq!(fmt_watch_sec(Language::En, 60), "1m");
        assert_eq!(fmt_watch_sec(Language::En, 75), "1m 15s");
        assert_eq!(fmt_watch_sec(Language::En, 3599), "59m 59s");
        assert_eq!(fmt_watch_sec(Language::En, 3600), "1h");
        assert_eq!(fmt_watch_sec(Language::En, 3659), "1h");
        assert_eq!(fmt_watch_sec(Language::En, 3661), "1h 1m");
        assert_eq!(fmt_watch_sec(Language::En, 45296), "12h 34m");
    }

    /// LB-04: 横断検索クエリの正規化（前後空白のみトリム・中間空白保持）。
    #[test]
    fn lb_04_normalize_library_search_query() {
        assert_eq!(normalize_library_search_query("  abc  "), "abc");
        assert_eq!(normalize_library_search_query(""), "");
        assert_eq!(normalize_library_search_query("   \t\n  "), "");
        assert_eq!(normalize_library_search_query("a b"), "a b");
    }

    /// LB-05: ヒット区分の正準順ソート・既知外末尾寄せ・i18n キー写像。
    #[test]
    fn lb_05_sort_library_sources_and_label_keys() {
        let input = [
            LibrarySource::WatchLater,
            LibrarySource::History,
            LibrarySource::Playlists,
        ];
        assert_eq!(
            sort_library_sources(&input),
            vec![
                LibrarySource::History,
                LibrarySource::Playlists,
                LibrarySource::WatchLater,
            ]
        );
        assert_eq!(
            sort_library_sources(&LIBRARY_SOURCE_ORDER),
            LIBRARY_SOURCE_ORDER.to_vec()
        );

        // 既知外の文字列は末尾へ寄せつつ既知区分の正準順を維持する
        assert_eq!(
            sort_library_source_names(&["futureTab", "favorites", "history", "other"]),
            vec!["history", "favorites", "futureTab", "other"]
        );

        assert_eq!(
            library_source_label_key(LibrarySource::History),
            "library.search.source.history"
        );
        assert_eq!(
            library_source_label_key(LibrarySource::Favorites),
            "library.search.source.favorites"
        );
        assert_eq!(
            library_source_label_key(LibrarySource::Playlists),
            "library.search.source.playlists"
        );
        assert_eq!(
            library_source_label_key(LibrarySource::WatchLater),
            "library.search.source.watchLater"
        );
    }

    /// LB-06: 統計のチャンネル名フォールバック（`channel_title || channel_id || 不明`）。
    #[test]
    fn lb_06_stats_channel_display_name_fallback() {
        assert_eq!(
            stats_channel_display_name(Some("My Channel"), Some("UC123"), Language::Ja),
            "My Channel"
        );
        assert_eq!(
            stats_channel_display_name(Some("  "), Some("UC123"), Language::Ja),
            "UC123"
        );
        assert_eq!(
            stats_channel_display_name(None, None, Language::Ja),
            "（不明）"
        );
        assert_eq!(
            stats_channel_display_name(None, Some(""), Language::En),
            "(unknown)"
        );
    }

    fn sample_playlist(id: i64, name: &str, synced_at: Option<&str>) -> Playlist {
        Playlist {
            id,
            name: name.to_string(),
            sort_order: id,
            item_count: 0,
            source_list_id: None,
            synced_at: synced_at.map(str::to_string),
        }
    }

    /// LB-07: 履歴デバウンス・可視範囲クランプ・お気に入り/あとで見る VideoRef 解決の境界条件。
    #[test]
    fn lb_07_query_debounce_visible_range_and_bookmark_video_ref_resolution() {
        assert!(!should_debounce_history_query(""));
        assert!(!should_debounce_history_query("   \t "));
        assert!(should_debounce_history_query("rust"));

        assert_eq!(clamped_library_visible_range(0, 0, 12), None);
        assert_eq!(clamped_library_visible_range(5, 0, 0), Some(0..1));
        assert_eq!(clamped_library_visible_range(5, 100, 10), Some(4..5));
        assert_eq!(clamped_library_visible_range(20, 3, 5), Some(3..8));

        let favs = vec![FavoriteEntry {
            video_id: "fav1".to_string(),
            title: "Fav Title".to_string(),
            channel_id: Some("UC1".to_string()),
            channel_title: Some("Ch1".to_string()),
            thumbnail_url: Some("https://img.example/1.jpg".to_string()),
            added_at: "2026-04-01T00:00:00Z".to_string(),
        }];
        let resolved_fav = resolve_favorite_video_ref(&favs, "fav1".to_string());
        assert_eq!(resolved_fav.title, "Fav Title");
        assert_eq!(
            resolved_fav.thumbnail_url.as_deref(),
            Some("https://img.example/1.jpg")
        );
        let fallback_fav = resolve_favorite_video_ref(&favs, "missing".to_string());
        assert_eq!(fallback_fav.video_id, "missing");
        assert!(fallback_fav.title.is_empty());

        let wls = vec![WatchLaterEntry {
            video_id: "wl1".to_string(),
            title: "WL Title".to_string(),
            channel_id: Some("UC2".to_string()),
            channel_title: Some("Ch2".to_string()),
            thumbnail_url: None,
            added_at: "2026-04-01T00:00:00Z".to_string(),
        }];
        let resolved_wl = resolve_watch_later_video_ref(&wls, "wl1".to_string());
        assert_eq!(resolved_wl.title, "WL Title");
        let fallback_wl = resolve_watch_later_video_ref(&wls, "missing".to_string());
        assert_eq!(fallback_wl.video_id, "missing");
        assert!(fallback_wl.title.is_empty());
    }

    /// LB-08: プレイリスト名正規化・スナップショット追加/差し替え/synced_at 更新・名前解決。
    #[test]
    fn lb_08_playlist_snapshot_helpers() {
        assert_eq!(normalize_optional_playlist_name(""), None);
        assert_eq!(normalize_optional_playlist_name("   \n "), None);
        assert_eq!(
            normalize_optional_playlist_name("  My List  ").as_deref(),
            Some("My List")
        );

        let base = vec![
            sample_playlist(1, "Alpha", None),
            sample_playlist(2, "Beta", Some("2026-04-01T00:00:00Z")),
        ];
        // 既存 ID は重複追加しない
        let same = append_playlist_if_absent(&base, sample_playlist(1, "Dup", None));
        assert_eq!(same.len(), 2);
        assert_eq!(same[0].name, "Alpha");
        // 新規 ID は末尾追記
        let added = append_playlist_if_absent(&base, sample_playlist(3, "Gamma", None));
        assert_eq!(added.len(), 3);
        assert_eq!(added[2].id, 3);

        // 差し替えは該当 ID のみ更新
        let replaced = replace_playlist_in_snapshot(
            &base,
            &sample_playlist(2, "Beta Updated", Some("2026-04-02T00:00:00Z")),
        );
        assert_eq!(replaced[0].name, "Alpha");
        assert_eq!(replaced[1].name, "Beta Updated");
        assert_eq!(
            replaced[1].synced_at.as_deref(),
            Some("2026-04-02T00:00:00Z")
        );

        // synced_at フォールバック更新
        let synced = update_playlist_synced_at_in_snapshot(&base, 1, Some("2026-04-03T12:00:00Z"));
        assert_eq!(synced[0].synced_at.as_deref(), Some("2026-04-03T12:00:00Z"));
        assert_eq!(synced[1].synced_at.as_deref(), Some("2026-04-01T00:00:00Z"));

        assert_eq!(find_playlist_name(&base, 2), "Beta");
        assert_eq!(find_playlist_name(&base, 999), "");
    }

    #[test]
    fn library_service_filter_matches_youtube_and_twitch_ids() {
        assert!(LibraryServiceFilter::All.matches_video_id("dQw4w9WgXcQ"));
        assert!(LibraryServiceFilter::All.matches_video_id("tw:vod:12345"));
        assert!(LibraryServiceFilter::YouTube.matches_video_id("dQw4w9WgXcQ"));
        assert!(!LibraryServiceFilter::YouTube.matches_video_id("tw:live:shroud"));
        assert!(!LibraryServiceFilter::YouTube.matches_video_id("tw:vod:12345"));
        assert!(LibraryServiceFilter::Twitch.matches_video_id("tw:live:shroud"));
        assert!(LibraryServiceFilter::Twitch.matches_video_id("tw:vod:12345"));
        assert!(LibraryServiceFilter::Twitch.matches_video_id("tw:clip:FunSlug-1"));
        assert!(!LibraryServiceFilter::Twitch.matches_video_id("dQw4w9WgXcQ"));
    }
}
