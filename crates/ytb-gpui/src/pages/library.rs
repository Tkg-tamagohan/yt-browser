//! ライブラリ画面 `/library` の独立ページモジュール（状態機械・描画関数・単体テスト）。
//!
//! 3 層一方向依存を維持するため `shell` へ逆参照せず、非同期操作はコールバック経由で注入される。
//! 6 タブ（履歴・お気に入り・プレイリスト・あとで見る・横断検索・視聴統計）の本実装を提供する。

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    div, prelude::*, px, AnyElement, App, Entity, Focusable, IntoElement, SharedString,
    UniformListScrollHandle, Window,
};
use ytb_core::model::{
    FavoriteEntry, HistoryCursor, HistoryPage, HistoryStats, LibrarySearchItem, PlaylistEntry,
    VideoRef, WatchHistory, WatchLaterEntry,
};

use crate::components::text_input::TextInput;
use crate::components::video_actions::{
    compact_action_chip, video_actions, VideoActionsCallbacks, VideoActionsProps,
};
use crate::components::video_row::{
    video_row, ActionsPlacement, ThumbResolve, ThumbSize, ThumbnailTracker, VideoRowProps,
    VideoRowSlots,
};
use crate::i18n::{t, t_fmt, Language};
use crate::image_cache::ImageCache;
use crate::logic::async_guard::{GenerationToken, InFlightTracker, RequestGeneration};
use crate::logic::feed::{fmt_published_date_time, PrefetchGuard};
use crate::logic::library::{
    can_play_from_start, fmt_watch_sec, format_history_progress, library_source_label_key,
    merge_history_page, normalize_library_search_query, sort_library_sources,
    stats_channel_display_name, video_ref_from_favorite, video_ref_from_history,
    video_ref_from_library_search, video_ref_from_watch_later, LibraryTab,
};
use crate::logic::playlist::{video_ref_from_playlist_entry, PlaylistTabState};
use crate::logic::video_actions::VideoActionState;
use crate::theme::{Density, DensityMetrics, Theme};

/// ライブラリ一覧のサムネイル先読みウィンドウ半径（可視先頭前後 24 件ずつ）。
pub const LIBRARY_THUMB_PREFETCH_WINDOW: usize = 24;
/// スクロール先読みの再起動単位（8 行ごとにバケット更新）。
pub const LIBRARY_PREFETCH_BUCKET_SIZE: usize = 8;

/// 右側キューパネル展開時の固定幅（`shell/queue.rs` のパネル幅 340px と一致）。
pub const LIBRARY_QUEUE_PANEL_WIDTH_PX: f32 = 340.0;
/// 動画行のアクション群をサムネイル下へ全幅折り返しする実効幅しきい値（px）。
pub const LIBRARY_NARROW_BREAKPOINT_PX: f32 = 520.0;
/// `/library` 通常一覧でアクション群が 1 段に収まる実効幅しきい値（px）。
pub const LIBRARY_WIDE_BREAKPOINT_PX: f32 = 600.0;
/// `/library` プレイリスト項目ペインでアクション群が 1 段に収まる実効幅しきい値（px）。
pub const LIBRARY_PLAYLIST_WIDE_BREAKPOINT_PX: f32 = 640.0;
/// 動画行のアクション群がサムネイル下全幅で 3 段折り返しとなる実効幅しきい値（px）。
pub const LIBRARY_ULTRA_NARROW_BREAKPOINT_PX: f32 = 360.0;
/// 視聴統計の 2 カラム表示を縦積みへ切り替える実効幅しきい値（px、`LibraryStats.svelte` の 700px 準拠）。
pub const LIBRARY_STATS_NARROW_BREAKPOINT_PX: f32 = 700.0;
/// プレイリストタブの左右 2 ペインを縦積みへ切り替える実効幅しきい値（px、`LibraryPlaylists.svelte` の 700px 準拠）。
pub const LIBRARY_PLAYLISTS_STACK_BREAKPOINT_PX: f32 = 700.0;
/// プレイリストタブ左ペインの固定幅（px、`LibraryPlaylists.svelte` の 260px 準拠）。
pub const LIBRARY_PLAYLISTS_LEFT_PANE_WIDTH_PX: f32 = 260.0;
/// プレイリストタブ左右ペイン間のギャップ（px）。
pub const LIBRARY_PLAYLISTS_PANE_GAP_PX: f32 = 16.0;

/// `/library` 動画行の幅帯（仮想リスト固定行高と `ActionsPlacement` の唯一の決定元）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryRowWidthBand {
    /// 広幅: アクション群が右ペイン内で 1 段に収まる（`ActionsPlacement::Below`）。
    Wide,
    /// 中幅: アクション群が右ペイン内で最大 2 段に折り返す（`ActionsPlacement::Below`）。
    Medium,
    /// 狭幅: アクション群をサムネイル下全幅へ逃がし最大 2 段に収める（`ActionsPlacement::FullWidthBelow`）。
    Narrow,
    /// 極狭幅: サムネイル下全幅でアクション群が最大 3 段に折り返す（`ActionsPlacement::FullWidthBelow`）。
    UltraNarrow,
}

impl LibraryRowWidthBand {
    /// この幅帯に対応する `video_row` のアクション配置を返す。
    pub const fn actions_placement(self) -> ActionsPlacement {
        match self {
            Self::Wide | Self::Medium => ActionsPlacement::Below,
            Self::Narrow | Self::UltraNarrow => ActionsPlacement::FullWidthBelow,
        }
    }
}

/// キューパネル開閉を考慮した `/library` の実効コンテンツ幅を返す。
pub fn library_effective_width(viewport_width: f32, queue_open: bool) -> f32 {
    if queue_open {
        (viewport_width - LIBRARY_QUEUE_PANEL_WIDTH_PX).max(0.0)
    } else {
        viewport_width.max(0.0)
    }
}

/// 狭い実効幅のため、アクション群をサムネイル下の全幅へ折り返すレイアウトを使うべきか。
pub fn library_is_narrow_layout(viewport_width: f32, queue_open: bool) -> bool {
    library_effective_width(viewport_width, queue_open) < LIBRARY_NARROW_BREAKPOINT_PX
}

/// 視聴統計タブを 1 カラム縦積みにすべきか（実効幅 700px 未満）。
pub fn library_stats_is_narrow(viewport_width: f32, queue_open: bool) -> bool {
    library_effective_width(viewport_width, queue_open) < LIBRARY_STATS_NARROW_BREAKPOINT_PX
}

/// プレイリストタブの左右 2 ペインを縦積み（1 カラム）に切り替えるべきか（実効幅 700px 未満）。
pub fn library_playlists_is_stacked(viewport_width: f32, queue_open: bool) -> bool {
    library_effective_width(viewport_width, queue_open) < LIBRARY_PLAYLISTS_STACK_BREAKPOINT_PX
}

/// プレイリストタブ右ペイン（項目一覧）の実効幅を返す。
pub fn library_playlist_items_effective_width(viewport_width: f32, queue_open: bool) -> f32 {
    let eff = library_effective_width(viewport_width, queue_open);
    if eff < LIBRARY_PLAYLISTS_STACK_BREAKPOINT_PX {
        eff
    } else {
        (eff - LIBRARY_PLAYLISTS_LEFT_PANE_WIDTH_PX - LIBRARY_PLAYLISTS_PANE_GAP_PX).max(0.0)
    }
}

/// プレイリスト項目行でアクション群をサムネイル下全幅へ折り返すべきか。
pub fn library_playlist_items_is_narrow(viewport_width: f32, queue_open: bool) -> bool {
    library_playlist_items_effective_width(viewport_width, queue_open)
        < LIBRARY_NARROW_BREAKPOINT_PX
}

/// `/library` 通常一覧（履歴・お気に入り・あとで見る・横断検索）の実効幅から 4 帯域を判定する。
pub fn library_row_width_band(eff_width: f32) -> LibraryRowWidthBand {
    if eff_width >= LIBRARY_WIDE_BREAKPOINT_PX {
        LibraryRowWidthBand::Wide
    } else if eff_width >= LIBRARY_NARROW_BREAKPOINT_PX {
        LibraryRowWidthBand::Medium
    } else if eff_width >= LIBRARY_ULTRA_NARROW_BREAKPOINT_PX {
        LibraryRowWidthBand::Narrow
    } else {
        LibraryRowWidthBand::UltraNarrow
    }
}

/// `/library` プレイリスト項目ペインの実効幅から 4 帯域を判定する。
pub fn library_playlist_row_width_band(pane_width: f32) -> LibraryRowWidthBand {
    if pane_width >= LIBRARY_PLAYLIST_WIDE_BREAKPOINT_PX {
        LibraryRowWidthBand::Wide
    } else if pane_width >= LIBRARY_NARROW_BREAKPOINT_PX {
        LibraryRowWidthBand::Medium
    } else if pane_width >= LIBRARY_ULTRA_NARROW_BREAKPOINT_PX {
        LibraryRowWidthBand::Narrow
    } else {
        LibraryRowWidthBand::UltraNarrow
    }
}

/// 仮想リスト 1 行の固定高さ（`uniform_list` 用、`/library` 通常一覧）。
/// `ThumbSize::Md` 16:9 サムネイル・2 行クランプ済みタイトル・1 行補足行（`line_height = 16px`、
/// 横断検索バッジは枠線込み 18px）・幅帯に応じた折り返しアクションチップ群・下罫線（1px）を
/// 見切れゼロで収める高さを確保する。
pub fn library_virtual_row_height(eff_width: f32, density: Density) -> f32 {
    match (density, library_row_width_band(eff_width)) {
        (Density::Comfortable, LibraryRowWidthBand::Wide) => 114.0,
        (Density::Compact, LibraryRowWidthBand::Wide) => 98.0,
        (Density::Comfortable, LibraryRowWidthBand::Medium) => 140.0,
        (Density::Compact, LibraryRowWidthBand::Medium) => 124.0,
        (Density::Comfortable, LibraryRowWidthBand::Narrow) => 146.0,
        (Density::Compact, LibraryRowWidthBand::Narrow) => 130.0,
        (Density::Comfortable, LibraryRowWidthBand::UltraNarrow) => 172.0,
        (Density::Compact, LibraryRowWidthBand::UltraNarrow) => 156.0,
    }
}

/// プレイリスト項目仮想リスト 1 行の固定高さ（`leading` 順位＋最大 7 アクションチップ見切れゼロ）。
pub fn library_playlist_row_height(pane_width: f32, density: Density) -> f32 {
    match (density, library_playlist_row_width_band(pane_width)) {
        (Density::Comfortable, LibraryRowWidthBand::Wide) => 112.0,
        (Density::Compact, LibraryRowWidthBand::Wide) => 96.0,
        (Density::Comfortable, LibraryRowWidthBand::Medium) => 138.0,
        (Density::Compact, LibraryRowWidthBand::Medium) => 122.0,
        (Density::Comfortable, LibraryRowWidthBand::Narrow) => 146.0,
        (Density::Compact, LibraryRowWidthBand::Narrow) => 128.0,
        (Density::Comfortable, LibraryRowWidthBand::UltraNarrow) => 172.0,
        (Density::Compact, LibraryRowWidthBand::UltraNarrow) => 154.0,
    }
}

/// `/library` 画面の純粋状態機械（要求世代・ページング・検索・統計・行アクション状態、単体テスト対象）。
#[derive(Debug)]
pub struct LibrarySessionState {
    pub active_tab: LibraryTab,
    pub initialized: bool,
    /// 行アクション（お気に入り・プレイリスト・あとで見る）の状態。
    pub video_actions: VideoActionState,

    // 視聴履歴タブ
    pub history: Vec<WatchHistory>,
    pub history_cursor: Option<HistoryCursor>,
    pub history_has_more: bool,
    pub history_loading: bool,
    pub history_loading_more: bool,
    pub history_query: String,
    pub history_req: RequestGeneration,
    /// 履歴削除・Undo 復元の同一 `video_id` 相互排他用インフライト集合。
    pub history_in_flight: InFlightTracker<String>,
    /// 追加読み込み進行中に削除された `video_id`（遅延到着した次ページ応答への再混入防止）。
    pub history_removed_during_load: HashSet<String>,
    pub history_prefetch_guard: PrefetchGuard,

    // お気に入りタブ
    pub favorites: Vec<FavoriteEntry>,
    pub favorites_req: RequestGeneration,
    pub favorites_prefetch_guard: PrefetchGuard,

    // あとで見るタブ
    pub watch_later: Vec<WatchLaterEntry>,
    pub watch_later_req: RequestGeneration,
    pub watch_later_prefetch_guard: PrefetchGuard,

    // 横断検索タブ
    pub search_query: String,
    pub search_items: Vec<LibrarySearchItem>,
    pub search_loading: bool,
    pub search_req: RequestGeneration,
    pub search_prefetch_guard: PrefetchGuard,

    // プレイリストタブ
    pub playlist: PlaylistTabState,

    // 視聴統計タブ
    pub stats: Option<HistoryStats>,
    pub stats_loading: bool,
    pub stats_req: RequestGeneration,
}

impl Default for LibrarySessionState {
    fn default() -> Self {
        Self::new()
    }
}

impl LibrarySessionState {
    pub fn new() -> Self {
        Self {
            active_tab: LibraryTab::History,
            initialized: false,
            video_actions: VideoActionState::new(true),
            history: Vec::new(),
            history_cursor: None,
            history_has_more: false,
            history_loading: false,
            history_loading_more: false,
            history_query: String::new(),
            history_req: RequestGeneration::new(),
            history_in_flight: InFlightTracker::new(),
            history_removed_during_load: HashSet::new(),
            history_prefetch_guard: PrefetchGuard::default(),
            favorites: Vec::new(),
            favorites_req: RequestGeneration::new(),
            favorites_prefetch_guard: PrefetchGuard::default(),
            watch_later: Vec::new(),
            watch_later_req: RequestGeneration::new(),
            watch_later_prefetch_guard: PrefetchGuard::default(),
            search_query: String::new(),
            search_items: Vec::new(),
            search_loading: false,
            search_req: RequestGeneration::new(),
            search_prefetch_guard: PrefetchGuard::default(),
            playlist: PlaylistTabState::default(),
            stats: None,
            stats_loading: false,
            stats_req: RequestGeneration::new(),
        }
    }

    /// サブタブを切り替える。実際にタブが変化したとき `true`。
    pub fn switch_tab(&mut self, tab: LibraryTab) -> bool {
        if self.active_tab == tab {
            return false;
        }
        self.active_tab = tab;
        true
    }

    /// 履歴先頭ページの取得を開始し、要求世代を返す。
    pub fn begin_history_load(&mut self) -> GenerationToken {
        self.history_loading = true;
        self.history_loading_more = false;
        self.history_removed_during_load.clear();
        self.history_req.issue()
    }

    /// 履歴検索入力の変更を記録し、ページング状態を初期化して新世代を返す。
    pub fn set_history_query(&mut self, value: String) -> GenerationToken {
        self.history_query = value;
        self.history_cursor = None;
        self.history_has_more = false;
        self.history_loading_more = false;
        self.history_removed_during_load.clear();
        self.history_loading = true;
        self.history_req.issue()
    }

    /// 履歴先頭ページ応答を適用する。旧世代なら破棄し `false`。
    pub fn apply_history_initial(&mut self, req: GenerationToken, page: HistoryPage) -> bool {
        if !self.history_req.is_current(req) {
            return false;
        }
        self.history_loading = false;
        self.history_loading_more = false;
        self.history = page.items;
        self.history_has_more = page.next_cursor.is_some();
        self.history_cursor = page.next_cursor;
        self.history_prefetch_guard.clear();
        true
    }

    /// 履歴「さらに読み込む」を開始する。先頭再読込（`history_loading`）や追加読込中は抑止し、
    /// 世代は進めずに検索語変更・再読込で自動失効させる。
    pub fn begin_history_load_more(&mut self) -> Option<(GenerationToken, HistoryCursor, String)> {
        if self.history_loading || self.history_loading_more || !self.history_has_more {
            return None;
        }
        let cursor = self.history_cursor.clone()?;
        self.history_loading_more = true;
        Some((
            self.history_req.current(),
            cursor,
            self.history_query.clone(),
        ))
    }

    /// 履歴次ページ応答を `merge_history_page` で追記する。旧世代なら破棄し `false`。
    /// 追加読み込み進行中に削除された `video_id` は再混入させない。
    pub fn apply_history_load_more(&mut self, req: GenerationToken, page: HistoryPage) -> bool {
        if !self.history_req.is_current(req) {
            return false;
        }
        self.history_loading_more = false;
        let filtered: Vec<WatchHistory> = if self.history_removed_during_load.is_empty() {
            page.items
        } else {
            page.items
                .into_iter()
                .filter(|h| !self.history_removed_during_load.contains(&h.video_id))
                .collect()
        };
        self.history_removed_during_load.clear();
        self.history = merge_history_page(&self.history, filtered);
        self.history_has_more = page.next_cursor.is_some();
        self.history_cursor = page.next_cursor;
        true
    }

    /// 履歴初回取得エラー完了。最新世代なら `loading` を解除し `true`。
    pub fn finish_history_err(&mut self, req: GenerationToken) -> bool {
        if !self.history_req.is_current(req) {
            return false;
        }
        self.history_loading = false;
        self.history_loading_more = false;
        true
    }

    /// 履歴追加読み込みエラー完了。最新世代なら `loading_more` を解除し `true`。
    pub fn finish_history_load_more_err(&mut self, req: GenerationToken) -> bool {
        if !self.history_req.is_current(req) {
            return false;
        }
        self.history_loading_more = false;
        true
    }

    /// ローカル履歴一覧から指定 `video_id` を除去する（`history_cursor`・`history_has_more` は維持）。
    /// 追加読み込み進行中の場合は遅延応答への再混入防止集合へ記録する。
    pub fn remove_history_local(&mut self, video_id: &str) -> bool {
        if self.history_loading_more {
            self.history_removed_during_load
                .insert(video_id.to_string());
        }
        let before = self.history.len();
        self.history.retain(|h| h.video_id != video_id);
        let removed = self.history.len() != before;
        if removed {
            self.history_prefetch_guard.clear();
        }
        removed
    }

    /// 履歴仮想リストの行数（項目 1 件以上のときのみ末尾「さらに読み込む」行を含む。
    /// 削除により 0 件かつ `history_has_more == true` の場合は空表示下に独立ボタンを置く）。
    pub fn history_virtual_row_count(&self) -> usize {
        if self.history.is_empty() {
            0
        } else {
            self.history.len() + usize::from(self.history_has_more)
        }
    }

    /// お気に入り一覧取得開始。
    pub fn begin_favorites_load(&mut self) -> GenerationToken {
        self.favorites_req.issue()
    }

    /// お気に入り一覧応答を適用する。旧世代は破棄。
    pub fn apply_favorites(&mut self, req: GenerationToken, items: Vec<FavoriteEntry>) -> bool {
        if !self.favorites_req.is_current(req) {
            return false;
        }
        self.favorites = items;
        self.favorites_prefetch_guard.clear();
        true
    }

    /// お気に入り一覧から指定 `video_id` を即時除去し、先行取得の世代を失効させて復活を防ぐ。
    pub fn remove_favorite_local(&mut self, video_id: &str) -> bool {
        self.favorites_req.invalidate();
        let before = self.favorites.len();
        self.favorites.retain(|f| f.video_id != video_id);
        let removed = self.favorites.len() != before;
        if removed {
            self.favorites_prefetch_guard.clear();
        }
        removed
    }

    /// あとで見る一覧取得開始。
    pub fn begin_watch_later_load(&mut self) -> GenerationToken {
        self.watch_later_req.issue()
    }

    /// あとで見る一覧応答を適用する。旧世代は破棄。
    pub fn apply_watch_later(&mut self, req: GenerationToken, items: Vec<WatchLaterEntry>) -> bool {
        if !self.watch_later_req.is_current(req) {
            return false;
        }
        self.watch_later = items;
        self.watch_later_prefetch_guard.clear();
        true
    }

    /// あとで見る一覧から指定 `video_id` を即時除去し、先行取得の世代を失効させて復活を防ぐ。
    pub fn remove_watch_later_local(&mut self, video_id: &str) -> bool {
        self.watch_later_req.invalidate();
        let before = self.watch_later.len();
        self.watch_later.retain(|w| w.video_id != video_id);
        let removed = self.watch_later.len() != before;
        if removed {
            self.watch_later_prefetch_guard.clear();
        }
        removed
    }

    /// 横断検索入力の変更を記録し、新世代と送信すべき正規化クエリ（空なら `None`）を返す。
    pub fn set_search_query(&mut self, value: String) -> (GenerationToken, Option<String>) {
        self.search_query = value;
        let req = self.search_req.issue();
        self.search_prefetch_guard.clear();
        let q = normalize_library_search_query(&self.search_query).to_string();
        if q.is_empty() {
            self.search_items.clear();
            self.search_loading = false;
            (req, None)
        } else {
            self.search_loading = true;
            (req, Some(q))
        }
    }

    /// 現在の横断検索クエリで即時再検索を開始する（他画面同期用）。空クエリ時は `None`。
    pub fn begin_search_refresh(&mut self) -> Option<(GenerationToken, String)> {
        let q = normalize_library_search_query(&self.search_query).to_string();
        if q.is_empty() {
            return None;
        }
        let req = self.search_req.issue();
        self.search_loading = true;
        Some((req, q))
    }

    /// 横断検索応答を適用する。旧世代は破棄。
    pub fn apply_search(&mut self, req: GenerationToken, items: Vec<LibrarySearchItem>) -> bool {
        if !self.search_req.is_current(req) {
            return false;
        }
        self.search_loading = false;
        self.search_items = items;
        self.search_prefetch_guard.clear();
        true
    }

    /// 横断検索エラー完了。最新世代なら結果を空へ戻し `true`。
    pub fn finish_search_err(&mut self, req: GenerationToken) -> bool {
        if !self.search_req.is_current(req) {
            return false;
        }
        self.search_loading = false;
        self.search_items.clear();
        self.search_prefetch_guard.clear();
        true
    }

    /// 視聴統計の取得を開始し、要求世代を返す。
    pub fn begin_stats_load(&mut self) -> GenerationToken {
        self.stats_loading = true;
        self.stats_req.issue()
    }

    /// 視聴統計応答を適用する。旧世代は破棄。
    pub fn apply_stats(&mut self, req: GenerationToken, stats: HistoryStats) -> bool {
        if !self.stats_req.is_current(req) {
            return false;
        }
        self.stats_loading = false;
        self.stats = Some(stats);
        true
    }

    /// 視聴統計エラー完了。最新世代なら `stats_loading` を解除し `true`。
    pub fn finish_stats_err(&mut self, req: GenerationToken) -> bool {
        if !self.stats_req.is_current(req) {
            return false;
        }
        self.stats_loading = false;
        true
    }

    /// 全一覧タブのサムネイル先読みガードをリセットする（タブ復帰時用）。
    pub fn reset_prefetch_buckets(&mut self) {
        self.history_prefetch_guard.clear();
        self.favorites_prefetch_guard.clear();
        self.watch_later_prefetch_guard.clear();
        self.search_prefetch_guard.clear();
        self.playlist.prefetch_guard.clear();
    }

    /// プレイリスト項目仮想リストの行数（「さらに読み込む」行を含む）。
    pub fn playlist_virtual_row_count(&self) -> usize {
        let n = self.playlist.items.len();
        if n == 0 {
            0
        } else if self.playlist.pl_has_more {
            n + 1
        } else {
            n
        }
    }
}

/// `/library` 画面全体の状態一式（GPUI 入力エンティティ・各タブのスクロールハンドル含む）。
pub struct LibraryPageState {
    pub session: LibrarySessionState,
    pub history_search_input: Entity<TextInput>,
    pub cross_search_input: Entity<TextInput>,
    pub playlist_new_name_input: Entity<TextInput>,
    pub playlist_import_url_input: Entity<TextInput>,
    pub playlist_import_name_input: Entity<TextInput>,
    pub playlist_rename_input: Entity<TextInput>,
    pub history_scroll_handle: UniformListScrollHandle,
    pub favorites_scroll_handle: UniformListScrollHandle,
    pub watch_later_scroll_handle: UniformListScrollHandle,
    pub search_scroll_handle: UniformListScrollHandle,
    pub playlist_items_scroll_handle: UniformListScrollHandle,
}

impl LibraryPageState {
    pub fn new(
        history_search_input: Entity<TextInput>,
        cross_search_input: Entity<TextInput>,
        playlist_new_name_input: Entity<TextInput>,
        playlist_import_url_input: Entity<TextInput>,
        playlist_import_name_input: Entity<TextInput>,
        playlist_rename_input: Entity<TextInput>,
    ) -> Self {
        Self {
            session: LibrarySessionState::new(),
            history_search_input,
            cross_search_input,
            playlist_new_name_input,
            playlist_import_url_input,
            playlist_import_name_input,
            playlist_rename_input,
            history_scroll_handle: UniformListScrollHandle::new(),
            favorites_scroll_handle: UniformListScrollHandle::new(),
            watch_later_scroll_handle: UniformListScrollHandle::new(),
            search_scroll_handle: UniformListScrollHandle::new(),
            playlist_items_scroll_handle: UniformListScrollHandle::new(),
        }
    }

    /// プレイリスト項目一覧のスクロール位置を先頭へ戻す。
    pub fn reset_playlist_items_scroll(&mut self) {
        self.playlist_items_scroll_handle = UniformListScrollHandle::new();
    }

    /// 履歴先頭ページ応答を反映し、適用できた場合はスクロール位置を先頭へ戻す。
    pub fn apply_history_initial(&mut self, req: GenerationToken, page: HistoryPage) -> bool {
        if self.session.apply_history_initial(req, page) {
            self.history_scroll_handle = UniformListScrollHandle::new();
            true
        } else {
            false
        }
    }

    /// 横断検索応答を反映し、適用できた場合はスクロール位置を先頭へ戻す。
    pub fn apply_search(&mut self, req: GenerationToken, items: Vec<LibrarySearchItem>) -> bool {
        if self.session.apply_search(req, items) {
            self.search_scroll_handle = UniformListScrollHandle::new();
            true
        } else {
            false
        }
    }

    /// 履歴検索入力欄の `FocusHandle` がフォーカス中か。
    pub fn is_history_search_focused(&self, window: &Window, cx: &App) -> bool {
        self.history_search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    /// 横断検索入力欄の `FocusHandle` がフォーカス中か。
    pub fn is_cross_search_focused(&self, window: &Window, cx: &App) -> bool {
        self.cross_search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    /// プレイリスト新規作成名入力欄の `FocusHandle` がフォーカス中か。
    pub fn is_playlist_new_name_focused(&self, window: &Window, cx: &App) -> bool {
        self.playlist_new_name_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    /// プレイリスト取込 URL 入力欄の `FocusHandle` がフォーカス中か。
    pub fn is_playlist_import_url_focused(&self, window: &Window, cx: &App) -> bool {
        self.playlist_import_url_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    /// プレイリスト取込任意名入力欄の `FocusHandle` がフォーカス中か。
    pub fn is_playlist_import_name_focused(&self, window: &Window, cx: &App) -> bool {
        self.playlist_import_name_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    /// プレイリストインラインリネーム入力欄の `FocusHandle` がフォーカス中か。
    pub fn is_playlist_rename_focused(&self, window: &Window, cx: &App) -> bool {
        self.playlist_rename_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    /// `/library` 画面内のいずれかの入力欄が IME 未確定文字を保持中か。
    pub fn has_marked_text(&self, cx: &App) -> bool {
        self.history_search_input.read(cx).has_marked_text()
            || self.cross_search_input.read(cx).has_marked_text()
            || self.playlist_new_name_input.read(cx).has_marked_text()
            || self.playlist_import_url_input.read(cx).has_marked_text()
            || self.playlist_import_name_input.read(cx).has_marked_text()
            || self.playlist_rename_input.read(cx).has_marked_text()
    }

    /// `/library` 画面内の全 `TextInput` に残る MS-IME 未確定範囲のみを解除する（入力文字列は保持）。
    pub fn clear_marked_text(&self, cx: &mut App) {
        for input in [
            &self.history_search_input,
            &self.cross_search_input,
            &self.playlist_new_name_input,
            &self.playlist_import_url_input,
            &self.playlist_import_name_input,
            &self.playlist_rename_input,
        ] {
            if input.read(cx).has_marked_text() {
                input.update(cx, |i, cx| i.clear_marked_text(cx));
            }
        }
    }

    /// テーマ・言語変更を全 6 入力欄へ反映する。
    pub fn sync_theme_and_lang(&self, theme: Theme, lang: Language, cx: &mut App) {
        let hist_ph = t(lang, "library.history.searchPlaceholder");
        self.history_search_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(hist_ph, cx);
        });
        let search_ph = t(lang, "library.search.placeholder");
        self.cross_search_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(search_ph, cx);
        });
        let new_pl_ph = t(lang, "library.playlist.newPlaceholder");
        self.playlist_new_name_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(new_pl_ph, cx);
        });
        let import_url_ph = t(lang, "library.playlist.importUrl");
        self.playlist_import_url_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(import_url_ph, cx);
        });
        let import_name_ph = t(lang, "library.playlist.importName");
        self.playlist_import_name_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(import_name_ph, cx);
        });
        let rename_ph = t(lang, "library.playlist.rename");
        self.playlist_rename_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(rename_ph, cx);
        });
    }

    /// テーマ変更のみを全 6 入力欄へ反映する。
    pub fn sync_theme(&self, theme: Theme, cx: &mut App) {
        for input in [
            &self.history_search_input,
            &self.cross_search_input,
            &self.playlist_new_name_input,
            &self.playlist_import_url_input,
            &self.playlist_import_name_input,
            &self.playlist_rename_input,
        ] {
            input.update(cx, |inp, cx| inp.set_theme(theme, cx));
        }
    }
}

/// ライブラリ画面のイベントコールバック型エイリアス群。
pub type LibraryClickCb = Rc<dyn Fn(&mut Window, &mut App)>;
pub type LibraryTabCb = Rc<dyn Fn(LibraryTab, &mut Window, &mut App)>;
pub type LibraryPlayCb = Rc<dyn Fn(String, bool, &mut Window, &mut App)>;
pub type LibraryVideoIdCb = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type LibraryPlaylistIdCb = Rc<dyn Fn(i64, &mut Window, &mut App)>;
pub type LibraryIndexCb = Rc<dyn Fn(usize, &mut Window, &mut App)>;
pub type LibraryMoveCb = Rc<dyn Fn(usize, isize, &mut Window, &mut App)>;
pub type LibraryPlaylistEntryCb = Rc<dyn Fn(PlaylistEntry, &mut Window, &mut App)>;
pub type LibraryVideoActionToggleCb = Rc<dyn Fn(VideoRef, bool, &mut Window, &mut App)>;
pub type LibraryVideoActionCb = Rc<dyn Fn(VideoRef, &mut Window, &mut App)>;
pub type LibraryMenuToggleCb = Rc<dyn Fn(String, VideoRef, f32, f32, &mut Window, &mut App)>;
pub type LibraryContextMenuCb = Rc<dyn Fn(VideoRef, f32, f32, &mut Window, &mut App)>;

/// プレイリスト項目行ごとのコールバック束。
#[derive(Clone)]
pub struct LibraryPlaylistRowCallbacks {
    pub on_play: LibraryPlayCb,
    pub on_play_queue: LibraryIndexCb,
    pub on_move_item: LibraryMoveCb,
    pub on_remove_item: LibraryPlaylistEntryCb,
    pub on_queue_add: LibraryVideoActionCb,
    pub on_queue_play_next: LibraryVideoActionCb,
    pub on_open_context_menu: LibraryContextMenuCb,
}

/// 選択中プレイリストのキュー表示用スナップショット。
#[derive(Clone, Debug)]
pub struct PlaylistQueueBadge {
    pub playlist_name: String,
    pub index: usize,
    pub count: usize,
    pub running: bool,
}

/// プレイリストタブ外枠のコールバック束。
pub struct LibraryPlaylistCallbacks {
    pub on_create_playlist: LibraryClickCb,
    pub on_import_playlist: LibraryClickCb,
    pub on_select_playlist: LibraryPlaylistIdCb,
    pub on_begin_rename: LibraryPlaylistIdCb,
    pub on_commit_rename: LibraryPlaylistIdCb,
    pub on_move_list: LibraryMoveCb,
    pub on_delete_playlist: LibraryPlaylistIdCb,
    pub on_sync_playlist: LibraryClickCb,
    pub on_queue_stop: LibraryPlaylistIdCb,
    pub on_sort_by_published: LibraryClickCb,
    pub on_reverse_items: LibraryClickCb,
    pub on_load_more_items: LibraryClickCb,
}

/// 動画行ごとのコールバック束（履歴・お気に入り・あとで見る・横断検索で共用）。
#[derive(Clone)]
pub struct LibraryRowCallbacks {
    pub on_play: LibraryPlayCb,
    pub on_remove_history: LibraryVideoIdCb,
    pub on_remove_favorite: LibraryVideoIdCb,
    pub on_remove_watch_later: LibraryVideoIdCb,
    pub on_toggle_fav: LibraryVideoActionToggleCb,
    pub on_toggle_playlist_menu: LibraryMenuToggleCb,
    pub on_open_context_menu: LibraryContextMenuCb,
    pub on_toggle_watch_later: LibraryVideoActionToggleCb,
    pub on_queue_add: LibraryVideoActionCb,
    pub on_queue_play_next: LibraryVideoActionCb,
}

/// ライブラリページ外枠のコールバック束。
pub struct LibraryPageCallbacks {
    pub on_select_tab: LibraryTabCb,
    pub on_history_load_more: LibraryClickCb,
    pub on_stats_reload: LibraryClickCb,
    pub playlist: LibraryPlaylistCallbacks,
}

/// 動画行描画時に参照する読み取り専用コンテキスト。
pub struct LibraryRowRenderCtx<'a> {
    pub state: &'a LibraryPageState,
    pub image_cache: &'a ImageCache,
    pub thumbs: &'a ThumbnailTracker,
    pub fav_in_flight: &'a HashSet<String>,
    pub watch_later_in_flight: &'a HashSet<String>,
    pub active_menu_trigger_key: Option<&'a str>,
    pub selected_video_id: Option<&'a str>,
    pub tz_offset_minutes: i32,
    pub metrics: DensityMetrics,
    pub theme: Theme,
    pub lang: Language,
}

fn resolve_thumb_image(
    ctx: &LibraryRowRenderCtx<'_>,
    video_id: &str,
    thumb_url: Option<&str>,
) -> Option<std::sync::Arc<gpui::RenderImage>> {
    match ctx.thumbs.resolve(ctx.image_cache, video_id, thumb_url) {
        ThumbResolve::Ready(img) => Some(img),
        _ => None,
    }
}

fn build_video_actions_element(
    id_prefix: SharedString,
    trigger_key: String,
    vref: Rc<VideoRef>,
    faved: bool,
    watch_later: bool,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryRowCallbacks,
) -> impl IntoElement {
    let menu_open_here = ctx.active_menu_trigger_key == Some(trigger_key.as_str());
    let on_fav = Rc::clone(&callbacks.on_toggle_fav);
    let vref_fav = Rc::clone(&vref);
    let on_pl = Rc::clone(&callbacks.on_toggle_playlist_menu);
    let vref_pl = Rc::clone(&vref);
    let on_wl = Rc::clone(&callbacks.on_toggle_watch_later);
    let vref_wl = Rc::clone(&vref);
    let on_qadd = Rc::clone(&callbacks.on_queue_add);
    let vref_qadd = Rc::clone(&vref);
    let on_qnext = Rc::clone(&callbacks.on_queue_play_next);
    let vref_qnext = vref;

    video_actions(
        VideoActionsProps {
            id_prefix,
            faved,
            watch_later,
            livewait: false,
            waiting: false,
            menu_open_here,
            theme: ctx.theme,
            lang: ctx.lang,
        },
        VideoActionsCallbacks {
            on_toggle_fav: Box::new(move |_, win, cx| on_fav((*vref_fav).clone(), faved, win, cx)),
            on_toggle_playlist_menu: Box::new(move |x, y, win, cx| {
                on_pl(trigger_key.clone(), (*vref_pl).clone(), x, y, win, cx);
            }),
            on_toggle_watch_later: Box::new(move |_, win, cx| {
                on_wl((*vref_wl).clone(), watch_later, win, cx);
            }),
            on_queue_add: Box::new(move |_, win, cx| on_qadd((*vref_qadd).clone(), win, cx)),
            on_queue_play_next: Box::new(move |_, win, cx| {
                on_qnext((*vref_qnext).clone(), win, cx)
            }),
            on_toggle_live_wait: None,
        },
    )
}

fn wrap_fixed_row(row: AnyElement, fixed_height: Option<f32>, theme: Theme) -> AnyElement {
    if let Some(h) = fixed_height {
        div()
            .h(px(h))
            .w_full()
            .overflow_hidden()
            .border_b_1()
            .border_color(theme.border_row)
            .child(row)
            .into_any_element()
    } else {
        row
    }
}

/// 視聴履歴タブの 1 行を描画する（`LibraryHistory.svelte` 準拠）。
pub fn render_library_history_row(
    idx: usize,
    item: &WatchHistory,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vid = item.video_id.clone();
    let vref = Rc::new(video_ref_from_history(item));
    let faved = ctx.state.session.video_actions.fav_ids.contains(&vid);
    let watch_later = ctx
        .state
        .session
        .video_actions
        .watch_later_ids
        .contains(&vid);
    // インデックス非依存の trigger_key（削除や追記でずれない）
    let trigger_key = format!("lib-hist-{vid}");
    let selected = ctx.selected_video_id == Some(vid.as_str());
    let thumb = resolve_thumb_image(ctx, &vid, None);

    // 補足行: チャンネル名・進捗表示・最終視聴日時
    let mut parts: Vec<String> = Vec::new();
    if let Some(ch) = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(ch.to_string());
    }
    if let Some(prog) = format_history_progress(lang, item) {
        parts.push(prog);
    }
    if !item.last_watched_at.is_empty() {
        let formatted = fmt_published_date_time(Some(&item.last_watched_at), ctx.tz_offset_minutes);
        if !formatted.is_empty() {
            parts.push(t_fmt(
                lang,
                "library.history.lastWatched",
                &[("at", &formatted)],
            ));
        }
    }
    let sub_el = div()
        .w_full()
        .min_w_0()
        .truncate()
        .whitespace_nowrap()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted)
        .child(parts.join("・"));

    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_resume = Rc::clone(&callbacks.on_play);
    let vid_play = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-hist-play-{idx}-{vid}")),
        t(lang, "library.play"),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play_resume(vid_play.clone(), true, win, cx),
    ));

    if can_play_from_start(item) {
        let on_play_start = Rc::clone(&callbacks.on_play);
        let vid_start = vid.clone();
        actions_row = actions_row.child(compact_action_chip(
            SharedString::from(format!("lib-hist-start-{idx}-{vid}")),
            t(lang, "library.playFromStart"),
            false,
            false,
            false,
            theme,
            move |_, win, cx| on_play_start(vid_start.clone(), false, win, cx),
        ));
    }

    let remove_disabled = ctx.state.session.history_in_flight.contains(&vid);
    let on_remove = Rc::clone(&callbacks.on_remove_history);
    let vid_rm = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-hist-rm-{idx}-{vid}")),
        t(lang, "library.remove"),
        false,
        true,
        remove_disabled,
        theme,
        move |_, win, cx| on_remove(vid_rm.clone(), win, cx),
    ));

    actions_row = actions_row.child(build_video_actions_element(
        SharedString::from(format!("lib-hist-va-{idx}-{vid}")),
        trigger_key,
        Rc::clone(&vref),
        faved,
        watch_later,
        ctx,
        callbacks,
    ));

    let on_play_title = Rc::clone(&callbacks.on_play);
    let vid_title = vid.clone();
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let title = if item.title.is_empty() {
        vid.clone()
    } else {
        item.title.clone()
    };

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("lib-hist-row-{idx}-{vid}")).into(),
            title: SharedString::from(title),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: None,
            sub: sub_el.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_title(vid_title.clone(), true, win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
        },
    )
    .into_any_element();

    wrap_fixed_row(row, fixed_height, theme)
}

/// お気に入りタブの 1 行を描画する（`LibraryFavorites.svelte` 準拠）。
pub fn render_library_favorite_row(
    idx: usize,
    item: &FavoriteEntry,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vid = item.video_id.clone();
    let vref = Rc::new(video_ref_from_favorite(item));
    let watch_later = ctx
        .state
        .session
        .video_actions
        .watch_later_ids
        .contains(&vid);
    let trigger_key = format!("lib-fav-{vid}");
    let selected = ctx.selected_video_id == Some(vid.as_str());
    let thumb = resolve_thumb_image(ctx, &vid, item.thumbnail_url.as_deref());

    let mut parts: Vec<String> = Vec::new();
    if let Some(ch) = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(ch.to_string());
    }
    if !item.added_at.is_empty() {
        let formatted = fmt_published_date_time(Some(&item.added_at), ctx.tz_offset_minutes);
        if !formatted.is_empty() {
            parts.push(formatted);
        }
    }
    let sub_el = div()
        .w_full()
        .min_w_0()
        .truncate()
        .whitespace_nowrap()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted)
        .child(parts.join("・"));

    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_btn = Rc::clone(&callbacks.on_play);
    let vid_play = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-fav-play-{idx}-{vid}")),
        t(lang, "library.play"),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play_btn(vid_play.clone(), true, win, cx),
    ));

    let rm_disabled = ctx.fav_in_flight.contains(&vid);
    let on_remove = Rc::clone(&callbacks.on_remove_favorite);
    let vid_rm = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-fav-rm-{idx}-{vid}")),
        t(lang, "library.favorite.remove"),
        false,
        true,
        rm_disabled,
        theme,
        move |_, win, cx| on_remove(vid_rm.clone(), win, cx),
    ));

    actions_row = actions_row.child(build_video_actions_element(
        SharedString::from(format!("lib-fav-va-{idx}-{vid}")),
        trigger_key,
        Rc::clone(&vref),
        true,
        watch_later,
        ctx,
        callbacks,
    ));

    let on_play_title = Rc::clone(&callbacks.on_play);
    let vid_title = vid.clone();
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let title = if item.title.is_empty() {
        vid.clone()
    } else {
        item.title.clone()
    };

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("lib-fav-row-{idx}-{vid}")).into(),
            title: SharedString::from(title),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: None,
            sub: sub_el.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_title(vid_title.clone(), true, win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
        },
    )
    .into_any_element();

    wrap_fixed_row(row, fixed_height, theme)
}

/// あとで見るタブの 1 行を描画する（`LibraryWatchLater.svelte` 準拠）。
pub fn render_library_watch_later_row(
    idx: usize,
    item: &WatchLaterEntry,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vid = item.video_id.clone();
    let vref = Rc::new(video_ref_from_watch_later(item));
    let faved = ctx.state.session.video_actions.fav_ids.contains(&vid);
    let trigger_key = format!("lib-wl-{vid}");
    let selected = ctx.selected_video_id == Some(vid.as_str());
    let thumb = resolve_thumb_image(ctx, &vid, item.thumbnail_url.as_deref());

    let mut parts: Vec<String> = Vec::new();
    if let Some(ch) = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(ch.to_string());
    }
    if !item.added_at.is_empty() {
        let formatted = fmt_published_date_time(Some(&item.added_at), ctx.tz_offset_minutes);
        if !formatted.is_empty() {
            parts.push(formatted);
        }
    }
    let sub_el = div()
        .w_full()
        .min_w_0()
        .truncate()
        .whitespace_nowrap()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted)
        .child(parts.join("・"));

    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_btn = Rc::clone(&callbacks.on_play);
    let vid_play = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-wl-play-{idx}-{vid}")),
        t(lang, "library.play"),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play_btn(vid_play.clone(), true, win, cx),
    ));

    let rm_disabled = ctx.watch_later_in_flight.contains(&vid);
    let on_remove = Rc::clone(&callbacks.on_remove_watch_later);
    let vid_rm = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-wl-rm-{idx}-{vid}")),
        t(lang, "library.watchLater.remove"),
        false,
        true,
        rm_disabled,
        theme,
        move |_, win, cx| on_remove(vid_rm.clone(), win, cx),
    ));

    actions_row = actions_row.child(build_video_actions_element(
        SharedString::from(format!("lib-wl-va-{idx}-{vid}")),
        trigger_key,
        Rc::clone(&vref),
        faved,
        true,
        ctx,
        callbacks,
    ));

    let on_play_title = Rc::clone(&callbacks.on_play);
    let vid_title = vid.clone();
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let title = if item.title.is_empty() {
        vid.clone()
    } else {
        item.title.clone()
    };

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("lib-wl-row-{idx}-{vid}")).into(),
            title: SharedString::from(title),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: None,
            sub: sub_el.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_title(vid_title.clone(), true, win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
        },
    )
    .into_any_element();

    wrap_fixed_row(row, fixed_height, theme)
}

/// 横断検索タブの 1 行を描画する（`LibrarySearch.svelte` 準拠）。
pub fn render_library_search_row(
    idx: usize,
    item: &LibrarySearchItem,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vid = item.video_id.clone();
    let vref = Rc::new(video_ref_from_library_search(item));
    let faved = ctx.state.session.video_actions.fav_ids.contains(&vid);
    let watch_later = ctx
        .state
        .session
        .video_actions
        .watch_later_ids
        .contains(&vid);
    let trigger_key = format!("lib-search-{vid}");
    let selected = ctx.selected_video_id == Some(vid.as_str());
    let thumb = resolve_thumb_image(ctx, &vid, item.thumbnail_url.as_deref());

    // 補足行: 正準順の区分バッジ + チャンネル名
    let mut sub_row = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap_1();
    for src in sort_library_sources(&item.sources) {
        sub_row = sub_row.child(
            div()
                .flex_shrink_0()
                .px_1p5()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .line_height(px(16.0))
                .text_color(theme.accent)
                .whitespace_nowrap()
                .child(t(lang, library_source_label_key(src)).to_string()),
        );
    }
    if let Some(ch) = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sub_row = sub_row.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .whitespace_nowrap()
                .text_xs()
                .line_height(px(16.0))
                .text_color(theme.fg_muted)
                .child(ch.to_string()),
        );
    }

    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_btn = Rc::clone(&callbacks.on_play);
    let vid_play = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-search-play-{idx}-{vid}")),
        t(lang, "library.play"),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play_btn(vid_play.clone(), true, win, cx),
    ));

    actions_row = actions_row.child(build_video_actions_element(
        SharedString::from(format!("lib-search-va-{idx}-{vid}")),
        trigger_key,
        Rc::clone(&vref),
        faved,
        watch_later,
        ctx,
        callbacks,
    ));

    let on_play_title = Rc::clone(&callbacks.on_play);
    let vid_title = vid.clone();
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let title = if item.title.is_empty() {
        vid.clone()
    } else {
        item.title.clone()
    };

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("lib-search-row-{idx}-{vid}")).into(),
            title: SharedString::from(title),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: None,
            sub: sub_row.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_title(vid_title.clone(), true, win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
        },
    )
    .into_any_element();

    wrap_fixed_row(row, fixed_height, theme)
}

/// 履歴仮想リスト末尾の「さらに読み込む」行を描画する。
pub fn render_library_history_load_more_row(
    loading_more: bool,
    row_height: f32,
    theme: Theme,
    lang: Language,
    on_load_more: LibraryClickCb,
) -> AnyElement {
    let label = if loading_more {
        t(lang, "related.loading")
    } else {
        t(lang, "library.history.loadMore")
    };
    div()
        .h(px(row_height))
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .child(compact_action_chip(
            SharedString::from("lib-hist-load-more"),
            label,
            false,
            false,
            loading_more,
            theme,
            move |_, win, cx| on_load_more(win, cx),
        ))
        .into_any_element()
}

/// 視聴統計タブを描画する（`LibraryStats.svelte` 準拠）。
fn render_library_stats_body(
    state: &LibrarySessionState,
    stats_narrow: bool,
    theme: Theme,
    lang: Language,
    on_reload: LibraryClickCb,
) -> AnyElement {
    if state.stats_loading && state.stats.is_none() {
        return div()
            .p_4()
            .text_xs()
            .text_color(theme.fg_muted)
            .child(t(lang, "related.loading").to_string())
            .into_any_element();
    }

    let Some(stats) = state.stats.as_ref().filter(|s| s.entry_count > 0) else {
        let on_reload_empty = Rc::clone(&on_reload);
        return div()
            .p_4()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "library.stats.empty").to_string()),
            )
            .child(compact_action_chip(
                SharedString::from("lib-stats-reload-empty"),
                if state.stats_loading {
                    t(lang, "library.stats.busy")
                } else {
                    t(lang, "library.stats.refresh")
                },
                false,
                false,
                state.stats_loading,
                theme,
                move |_, win, cx| on_reload_empty(win, cx),
            ))
            .into_any_element();
    };

    let total_entries = stats.entry_count.to_string();
    let reload_label = if state.stats_loading {
        t(lang, "library.stats.busy")
    } else {
        t(lang, "library.stats.refresh")
    };
    let head = div()
        .w_full()
        .pb_3()
        .border_b_1()
        .border_color(theme.border_row)
        .flex()
        .items_start()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, "library.stats.total").to_string()),
                )
                .child(
                    div()
                        .text_xl()
                        .text_color(theme.accent)
                        .child(fmt_watch_sec(stats.total_sec)),
                )
                .child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                    lang,
                    "library.stats.entries",
                    &[("count", &total_entries)],
                ))),
        )
        .child(compact_action_chip(
            SharedString::from("lib-stats-reload"),
            reload_label,
            false,
            false,
            state.stats_loading,
            theme,
            move |_, win, cx| on_reload(win, cx),
        ));

    let mut ch_list = div().flex().flex_col();
    for (idx, c) in stats.by_channel.iter().enumerate() {
        let name =
            stats_channel_display_name(c.channel_title.as_deref(), c.channel_id.as_deref(), lang);
        let cnt = c.entry_count.to_string();
        ch_list = ch_list.child(
            div()
                .id(("lib-stat-ch", idx))
                .py_1()
                .border_t_1()
                .border_color(theme.border_row)
                .flex()
                .items_baseline()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(theme.fg)
                        .child(name),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_baseline()
                        .gap_1p5()
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.fg)
                                .child(fmt_watch_sec(c.total_sec)),
                        )
                        .child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                            lang,
                            "library.stats.entries",
                            &[("count", &cnt)],
                        ))),
                ),
        );
    }

    let mut day_list = div().flex().flex_col();
    for (idx, d) in stats.by_day.iter().enumerate() {
        let cnt = d.entry_count.to_string();
        day_list = day_list.child(
            div()
                .id(("lib-stat-day", idx))
                .py_1()
                .border_t_1()
                .border_color(theme.border_row)
                .flex()
                .items_baseline()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(theme.fg)
                        .child(d.day.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_baseline()
                        .gap_1p5()
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.fg)
                                .child(fmt_watch_sec(d.total_sec)),
                        )
                        .child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                            lang,
                            "library.stats.entries",
                            &[("count", &cnt)],
                        ))),
                ),
        );
    }

    let ch_section = div()
        .flex_1()
        .min_w_0()
        .p_3()
        .rounded_md()
        .bg(theme.bg_panel)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_sm()
                .text_color(theme.fg)
                .child(t(lang, "library.stats.byChannel").to_string()),
        )
        .child(ch_list);

    let day_section = div()
        .flex_1()
        .min_w_0()
        .p_3()
        .rounded_md()
        .bg(theme.bg_panel)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_sm()
                .text_color(theme.fg)
                .child(t(lang, "library.stats.byDay").to_string()),
        )
        .child(day_list);

    let grid = if stats_narrow {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(ch_section)
            .child(day_section)
    } else {
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_start()
            .gap_3()
            .child(ch_section)
            .child(day_section)
    };

    div()
        .id("ytb-lib-stats-scroll")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_3()
        .child(head)
        .child(grid)
        .into_any_element()
}

/// プレイリスト項目タブの 1 行を描画する（`LibraryPlaylists.svelte` 準拠）。
#[allow(clippy::too_many_arguments)]
pub fn render_library_playlist_item_row(
    idx: usize,
    playlist_id: i64,
    item: &PlaylistEntry,
    queue_playing_at: bool,
    ctx: &LibraryRowRenderCtx<'_>,
    callbacks: &LibraryPlaylistRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vid = item.video_id.clone();
    let vref = Rc::new(video_ref_from_playlist_entry(item));
    let selected = ctx.selected_video_id == Some(vid.as_str());
    let thumb = resolve_thumb_image(ctx, &vid, item.thumbnail_url.as_deref());
    let pl_state = &ctx.state.session.playlist;

    let leading_el = div()
        .w(px(24.0))
        .flex_shrink_0()
        .text_right()
        .text_xs()
        .text_color(theme.fg_muted)
        .child((idx + 1).to_string());

    let sub_text = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let sub_el = div()
        .w_full()
        .min_w_0()
        .truncate()
        .whitespace_nowrap()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted)
        .child(sub_text);

    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_queue = Rc::clone(&callbacks.on_play_queue);
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-qplay-{playlist_id}-{vid}")),
        t(lang, "library.playlist.queue"),
        false,
        false,
        queue_playing_at || pl_state.play_queue_busy.is_active(),
        theme,
        move |_, win, cx| on_play_queue(idx, win, cx),
    ));

    let on_play = Rc::clone(&callbacks.on_play);
    let vid_play = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-play-{playlist_id}-{vid}")),
        t(lang, "library.play"),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play(vid_play.clone(), true, win, cx),
    ));

    let on_move_up = Rc::clone(&callbacks.on_move_item);
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-up-{playlist_id}-{vid}")),
        "↑",
        false,
        false,
        !pl_state.can_move_item(idx, -1),
        theme,
        move |_, win, cx| on_move_up(idx, -1, win, cx),
    ));

    let on_move_down = Rc::clone(&callbacks.on_move_item);
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-down-{playlist_id}-{vid}")),
        "↓",
        false,
        false,
        !pl_state.can_move_item(idx, 1),
        theme,
        move |_, win, cx| on_move_down(idx, 1, win, cx),
    ));

    let on_remove = Rc::clone(&callbacks.on_remove_item);
    let item_rm = item.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-rm-{playlist_id}-{vid}")),
        t(lang, "library.remove"),
        false,
        true,
        !pl_state.can_remove_item(playlist_id, &vid),
        theme,
        move |_, win, cx| on_remove(item_rm.clone(), win, cx),
    ));

    let on_qadd = Rc::clone(&callbacks.on_queue_add);
    let vref_qadd = Rc::clone(&vref);
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-qadd-{playlist_id}-{vid}")),
        "Q＋",
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_qadd((*vref_qadd).clone(), win, cx),
    ));

    let on_qnext = Rc::clone(&callbacks.on_queue_play_next);
    let vref_qnext = Rc::clone(&vref);
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("lib-pl-qnext-{playlist_id}-{vid}")),
        "Q▶",
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_qnext((*vref_qnext).clone(), win, cx),
    ));

    let on_play_row = Rc::clone(&callbacks.on_play);
    let vid_row = vid.clone();
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let vref_ctx = vref;

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("ytb-lib-pl-row-{playlist_id}-{vid}")).into(),
            title: SharedString::from(if item.title.is_empty() {
                vid
            } else {
                item.title.clone()
            }),
            thumb,
            thumb_size: ThumbSize::Md,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: Some(leading_el.into_any_element()),
            sub: sub_el.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_row(vid_row.clone(), true, win, cx);
            })),
            on_context_menu: Some(Box::new(move |ev, win, cx| {
                on_ctx(
                    (*vref_ctx).clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    win,
                    cx,
                );
            })),
        },
    )
    .into_any_element();

    wrap_fixed_row(row, fixed_height, theme)
}

/// プレイリスト項目一覧の末尾「さらに読み込む」仮想行を描画する。
pub fn render_library_playlist_load_more_row(
    disabled: bool,
    loading: bool,
    row_height: f32,
    theme: Theme,
    lang: Language,
    on_load_more: LibraryClickCb,
) -> AnyElement {
    let label = if loading {
        t(lang, "related.loading")
    } else {
        t(lang, "library.playlist.loadMore")
    };
    div()
        .w_full()
        .h(px(row_height))
        .flex()
        .items_center()
        .justify_center()
        .child(compact_action_chip(
            SharedString::from("lib-pl-load-more"),
            label,
            false,
            false,
            disabled,
            theme,
            move |_, win, cx| on_load_more(win, cx),
        ))
        .into_any_element()
}

/// プレイリストタブ本体（左ペイン: 作成・URL取込・一覧管理／右ペイン: 詳細・同期・ツールバー・項目一覧）を描画する。
#[allow(clippy::too_many_arguments)]
fn render_library_playlists_body(
    state: &LibraryPageState,
    list_element: Option<AnyElement>,
    new_name_text: &str,
    import_url_text: &str,
    selected_queue: Option<PlaylistQueueBadge>,
    stacked: bool,
    tz_offset_minutes: i32,
    theme: Theme,
    lang: Language,
    callbacks: LibraryPlaylistCallbacks,
) -> AnyElement {
    let pl_state = &state.session.playlist;
    let playlists = &state.session.video_actions.playlists;

    // ---- 左ペイン: 新規作成・URL 取込・プレイリスト一覧 ----
    let on_create = Rc::clone(&callbacks.on_create_playlist);
    let create_disabled = !pl_state.can_create(new_name_text);
    let create_form = div()
        .w_full()
        .flex()
        .items_center()
        .gap_1p5()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(state.playlist_new_name_input.clone()),
        )
        .child(compact_action_chip(
            SharedString::from("lib-pl-create-btn"),
            t(lang, "library.playlist.create"),
            false,
            false,
            create_disabled,
            theme,
            move |_, win, cx| on_create(win, cx),
        ));

    let on_import = Rc::clone(&callbacks.on_import_playlist);
    let import_disabled = !pl_state.can_import(import_url_text);
    let import_label = if pl_state.importing {
        t(lang, "library.playlist.importing")
    } else {
        t(lang, "library.playlist.import")
    };
    let import_form = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .w_full()
                .min_w_0()
                .child(state.playlist_import_url_input.clone()),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(state.playlist_import_name_input.clone()),
                )
                .child(compact_action_chip(
                    SharedString::from("lib-pl-import-btn"),
                    import_label,
                    false,
                    false,
                    import_disabled,
                    theme,
                    move |_, win, cx| on_import(win, cx),
                )),
        );

    let list_section: AnyElement = if playlists.is_empty() {
        div()
            .p_2()
            .text_xs()
            .text_color(theme.fg_muted)
            .child(t(lang, "library.playlists.empty").to_string())
            .into_any_element()
    } else {
        let mut ul = div()
            .id("ytb-lib-playlists-list")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();
        let total = playlists.len();
        for (index, pl) in playlists.iter().enumerate() {
            let pl_id = pl.id;
            let active = pl_state.selected_id == Some(pl_id);
            let renaming = pl_state.renaming_id == Some(pl_id);
            let mut row = div()
                .id(("ytb-lib-pl-list-row", pl_id as usize))
                .w_full()
                .px_2()
                .py_1()
                .rounded_sm()
                .border_1()
                .border_color(if active { theme.accent } else { theme.border })
                .bg(if active {
                    theme.bg_highlight
                } else {
                    theme.bg_panel
                })
                .flex()
                .items_center()
                .gap_1();

            if renaming {
                let on_commit = Rc::clone(&callbacks.on_commit_rename);
                row = row
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(state.playlist_rename_input.clone()),
                    )
                    .child(compact_action_chip(
                        SharedString::from(format!("lib-pl-rename-ok-{pl_id}")),
                        "OK",
                        true,
                        false,
                        pl_state.renaming_submitting,
                        theme,
                        move |_, win, cx| on_commit(pl_id, win, cx),
                    ));
            } else {
                let count_s = pl.item_count.to_string();
                let count_label = t_fmt(lang, "library.playlist.items", &[("count", &count_s)]);
                let on_select = Rc::clone(&callbacks.on_select_playlist);
                let on_move_up = Rc::clone(&callbacks.on_move_list);
                let on_move_down = Rc::clone(&callbacks.on_move_list);
                let on_begin_rename = Rc::clone(&callbacks.on_begin_rename);
                let on_delete = Rc::clone(&callbacks.on_delete_playlist);
                let deleting = pl_state.deleting_playlist_ids.contains(&pl_id);

                row = row
                    .child(
                        div()
                            .id(("ytb-lib-pl-select", pl_id as usize))
                            .flex_1()
                            .min_w_0()
                            .py_0p5()
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .on_click(move |_, win, cx| on_select(pl_id, win, cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .whitespace_nowrap()
                                    .text_xs()
                                    .text_color(if active { theme.accent } else { theme.fg })
                                    .child(pl.name.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(theme.fg_muted)
                                    .child(count_label),
                            ),
                    )
                    .child(compact_action_chip(
                        SharedString::from(format!("lib-pl-list-up-{pl_id}")),
                        "↑",
                        false,
                        false,
                        !pl_state.can_move_list(index, -1, total),
                        theme,
                        move |_, win, cx| on_move_up(index, -1, win, cx),
                    ))
                    .child(compact_action_chip(
                        SharedString::from(format!("lib-pl-list-down-{pl_id}")),
                        "↓",
                        false,
                        false,
                        !pl_state.can_move_list(index, 1, total),
                        theme,
                        move |_, win, cx| on_move_down(index, 1, win, cx),
                    ))
                    .child(compact_action_chip(
                        SharedString::from(format!("lib-pl-list-rename-{pl_id}")),
                        "✎",
                        false,
                        false,
                        deleting || pl_state.renaming_submitting,
                        theme,
                        move |_, win, cx| on_begin_rename(pl_id, win, cx),
                    ))
                    .child(compact_action_chip(
                        SharedString::from(format!("lib-pl-list-del-{pl_id}")),
                        "×",
                        false,
                        true,
                        deleting,
                        theme,
                        move |_, win, cx| on_delete(pl_id, win, cx),
                    ));
            }
            ul = ul.child(row);
        }
        ul.into_any_element()
    };

    let mut left_pane = div()
        .flex()
        .flex_col()
        .gap_2()
        .min_w_0()
        .child(create_form)
        .child(import_form)
        .child(list_section);
    if stacked {
        left_pane = left_pane.w_full().max_h(px(280.0));
    } else {
        left_pane = left_pane
            .w(px(LIBRARY_PLAYLISTS_LEFT_PANE_WIDTH_PX))
            .flex_shrink_0()
            .h_full()
            .min_h_0();
    }

    // ---- 右ペイン: 選択中プレイリスト詳細・同期・ツールバー・項目一覧 ----
    let selected_pl = pl_state
        .selected_id
        .and_then(|id| playlists.iter().find(|p| p.id == id));

    let mut right_pane = div()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .flex()
        .flex_col()
        .gap_2();

    let Some(pl) = selected_pl else {
        right_pane = right_pane.child(
            div()
                .p_4()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "library.playlist.selectHint").to_string()),
        );
        return if stacked {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .gap_3()
                .child(left_pane)
                .child(right_pane)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_row()
                .gap(px(LIBRARY_PLAYLISTS_PANE_GAP_PX))
                .child(left_pane)
                .child(right_pane)
                .into_any_element()
        };
    };

    let pl_id = pl.id;

    // 同期ヘッダ（source_list_id 保有時のみ）
    if pl.source_list_id.is_some() {
        let on_sync = Rc::clone(&callbacks.on_sync_playlist);
        let sync_label = if pl_state.syncing_id == Some(pl_id) {
            t(lang, "library.playlist.syncing")
        } else {
            t(lang, "library.playlist.sync")
        };
        let mut header = div()
            .w_full()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_2()
            .child(compact_action_chip(
                SharedString::from(format!("lib-pl-sync-{pl_id}")),
                sync_label,
                false,
                false,
                !pl_state.can_sync(pl_id),
                theme,
                move |_, win, cx| on_sync(win, cx),
            ));
        if let Some(synced_at) = pl.synced_at.as_deref() {
            let formatted = fmt_published_date_time(Some(synced_at), tz_offset_minutes);
            if !formatted.is_empty() {
                header = header.child(div().text_xs().text_color(theme.fg_muted).child(t_fmt(
                    lang,
                    "library.playlist.lastSynced",
                    &[("time", &formatted)],
                )));
            }
        }
        right_pane = right_pane.child(header);
    }

    if let Some(list_el) = list_element {
        // ツールバー（キューバッジ＋投稿日時順ソート＋逆順にする）
        let mut toolbar = div().w_full().flex().items_center().flex_wrap().gap_2();

        if let Some(qbadge) = selected_queue {
            let idx_s = (qbadge.index + 1).to_string();
            let count_s = qbadge.count.to_string();
            if qbadge.running {
                let on_stop = Rc::clone(&callbacks.on_queue_stop);
                toolbar = toolbar.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_1p5()
                        .child(div().text_xs().text_color(theme.accent).child(t_fmt(
                            lang,
                            "library.playlist.queueActive",
                            &[
                                ("name", &qbadge.playlist_name),
                                ("index", &idx_s),
                                ("count", &count_s),
                            ],
                        )))
                        .child(compact_action_chip(
                            SharedString::from(format!("lib-pl-qstop-{pl_id}")),
                            t(lang, "library.playlist.queueStop"),
                            false,
                            false,
                            false,
                            theme,
                            move |_, win, cx| on_stop(pl_id, win, cx),
                        )),
                );
            } else {
                toolbar = toolbar.child(div().text_xs().text_color(theme.accent).child(t_fmt(
                    lang,
                    "library.playlist.queueSaved",
                    &[
                        ("name", &qbadge.playlist_name),
                        ("index", &idx_s),
                        ("count", &count_s),
                    ],
                )));
            }
        }

        let bulk_disabled = !pl_state.can_bulk_op(pl_id);
        let on_sort = Rc::clone(&callbacks.on_sort_by_published);
        let on_rev = Rc::clone(&callbacks.on_reverse_items);
        toolbar = toolbar
            .child(compact_action_chip(
                SharedString::from(format!("lib-pl-sort-{pl_id}")),
                t(lang, "library.playlist.sort"),
                false,
                false,
                bulk_disabled,
                theme,
                move |_, win, cx| on_sort(win, cx),
            ))
            .child(compact_action_chip(
                SharedString::from(format!("lib-pl-rev-{pl_id}")),
                t(lang, "library.playlist.reverse"),
                false,
                false,
                bulk_disabled,
                theme,
                move |_, win, cx| on_rev(win, cx),
            ));

        right_pane = right_pane
            .child(toolbar)
            .child(div().flex_1().min_h_0().w_full().child(list_el));
    } else if pl_state.items_loading {
        right_pane = right_pane.child(
            div()
                .p_4()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "related.loading").to_string()),
        );
    } else {
        let mut empty_box = div().p_4().flex().flex_col().items_start().gap_2().child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(t(lang, "library.playlist.empty").to_string()),
        );
        // 既表示行を全件削除して空になっても `pl_has_more` が真なら次ページを読み込める
        if pl_state.pl_has_more {
            let on_more = Rc::clone(&callbacks.on_load_more_items);
            let label = if pl_state.pl_loading_more {
                t(lang, "related.loading")
            } else {
                t(lang, "library.playlist.loadMore")
            };
            empty_box = empty_box.child(compact_action_chip(
                SharedString::from("lib-pl-load-more-empty"),
                label,
                false,
                false,
                !pl_state.can_load_more(pl_id),
                theme,
                move |_, win, cx| on_more(win, cx),
            ));
        }
        right_pane = right_pane.child(empty_box);
    }

    if stacked {
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(left_pane)
            .child(right_pane)
            .into_any_element()
    } else {
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .gap(px(LIBRARY_PLAYLISTS_PANE_GAP_PX))
            .child(left_pane)
            .child(right_pane)
            .into_any_element()
    }
}

/// `/library` 画面全体の骨格（見出し・6 タブ切替バー・各タブ本体）を描画する。
#[allow(clippy::too_many_arguments)]
pub fn render_library_page(
    state: &LibraryPageState,
    list_element: Option<AnyElement>,
    new_playlist_name_text: &str,
    import_url_text: &str,
    selected_playlist_queue: Option<PlaylistQueueBadge>,
    playlists_stacked: bool,
    stats_narrow: bool,
    tz_offset_minutes: i32,
    theme: Theme,
    lang: Language,
    callbacks: LibraryPageCallbacks,
) -> AnyElement {
    // 6 タブバー（旧仕様準拠: 下線区切り・枠なし・アクティブ時は上角丸背景＋直線アンダーライン）
    let mut tab_bar = div()
        .w_full()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1()
        .border_b_1()
        .border_color(theme.border);

    for tab in LibraryTab::ALL {
        let active = state.session.active_tab == tab;
        let on_tab = Rc::clone(&callbacks.on_select_tab);
        tab_bar = tab_bar.child(
            div()
                .id(("ytb-lib-tab", tab as usize))
                .relative()
                .px_4()
                .py_2()
                .text_sm()
                .whitespace_nowrap()
                .cursor_pointer()
                .when(active, |el| {
                    el.rounded_t_md()
                        .bg(theme.bg_hover)
                        .text_color(theme.fg)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                })
                .when(!active, |el| {
                    el.text_color(theme.fg_muted)
                        .hover(move |s| s.text_color(theme.fg))
                })
                .on_click(move |_, win, cx| on_tab(tab, win, cx))
                .child(t(lang, tab.label_key()).to_string())
                .when(active, |el| {
                    el.child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .h(px(2.0))
                            .bg(theme.accent),
                    )
                }),
        );
    }

    let tab_body: AnyElement = match state.session.active_tab {
        LibraryTab::History => {
            let search_bar = div()
                .w_full()
                .max_w(px(420.0))
                .child(state.history_search_input.clone());

            let content: AnyElement = if let Some(list_el) = list_element {
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(list_el)
                    .into_any_element()
            } else if state.session.history_loading {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "related.loading").to_string())
                    .into_any_element()
            } else {
                let empty_key = if state.session.history_query.trim().is_empty() {
                    "library.history.empty"
                } else {
                    "library.history.searchEmpty"
                };
                let mut empty_box = div().p_4().flex().flex_col().items_start().gap_2().child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(t(lang, empty_key).to_string()),
                );
                // 既表示行を全件削除して空になっても `has_more` が真なら次ページを読み込める
                if state.session.history_has_more {
                    let on_more = Rc::clone(&callbacks.on_history_load_more);
                    let busy = state.session.history_loading || state.session.history_loading_more;
                    let label = if busy {
                        t(lang, "related.loading")
                    } else {
                        t(lang, "library.history.loadMore")
                    };
                    empty_box = empty_box.child(compact_action_chip(
                        SharedString::from("lib-hist-load-more-empty"),
                        label,
                        false,
                        false,
                        busy,
                        theme,
                        move |_, win, cx| on_more(win, cx),
                    ));
                }
                empty_box.into_any_element()
            };

            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .gap_2()
                .child(search_bar)
                .child(content)
                .into_any_element()
        }
        LibraryTab::Favorites => {
            if let Some(list_el) = list_element {
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(list_el)
                    .into_any_element()
            } else {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "library.favorite.empty").to_string())
                    .into_any_element()
            }
        }
        LibraryTab::Playlists => render_library_playlists_body(
            state,
            list_element,
            new_playlist_name_text,
            import_url_text,
            selected_playlist_queue,
            playlists_stacked,
            tz_offset_minutes,
            theme,
            lang,
            callbacks.playlist,
        ),
        LibraryTab::WatchLater => {
            if let Some(list_el) = list_element {
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(list_el)
                    .into_any_element()
            } else {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "library.watchLater.empty").to_string())
                    .into_any_element()
            }
        }
        LibraryTab::Search => {
            let search_bar = div()
                .w_full()
                .max_w(px(420.0))
                .child(state.cross_search_input.clone());

            let q_trimmed = normalize_library_search_query(&state.session.search_query);
            let content: AnyElement = if q_trimmed.is_empty() {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "library.search.hint").to_string())
                    .into_any_element()
            } else if let Some(list_el) = list_element {
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(list_el)
                    .into_any_element()
            } else if state.session.search_loading {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "related.loading").to_string())
                    .into_any_element()
            } else {
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(t(lang, "library.search.empty").to_string())
                    .into_any_element()
            };

            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .gap_2()
                .child(search_bar)
                .child(content)
                .into_any_element()
        }
        LibraryTab::Stats => render_library_stats_body(
            &state.session,
            stats_narrow,
            theme,
            lang,
            callbacks.on_stats_reload,
        ),
    };

    div()
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(tab_bar)
        .child(tab_body)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use ytb_core::model::{HistoryChannelStat, HistoryDayStat, LibrarySource};

    use super::*;

    fn sample_history(vid: &str) -> WatchHistory {
        WatchHistory {
            video_id: vid.to_string(),
            title: format!("Title {vid}"),
            channel_id: Some("UCtest".to_string()),
            channel_title: Some("Channel".to_string()),
            position_sec: 10,
            duration_sec: Some(100),
            last_watched_at: "2026-04-01T10:00:00Z".to_string(),
            completed: false,
        }
    }

    fn sample_cursor(rowid: i64) -> HistoryCursor {
        HistoryCursor {
            last_watched_at: "2026-04-01T10:00:00Z".to_string(),
            rowid,
        }
    }

    /// LP-01: 履歴検索・初回読込の要求世代管理（旧世代応答の破棄）と次ページ追記・重複除去。
    #[test]
    fn lp_01_history_generation_and_cursor_pagination() {
        let mut s = LibrarySessionState::new();
        let req1 = s.begin_history_load();
        let req2 = s.set_history_query("rust".to_string());
        assert_ne!(req1, req2);

        // 旧世代 req1 の応答は破棄される
        assert!(!s.apply_history_initial(
            req1,
            HistoryPage {
                items: vec![sample_history("stale000001")],
                next_cursor: Some(sample_cursor(1)),
            },
        ));
        assert!(s.history.is_empty());

        // 最新世代 req2 の応答が適用される
        assert!(s.apply_history_initial(
            req2,
            HistoryPage {
                items: vec![sample_history("vid00000001"), sample_history("vid00000002")],
                next_cursor: Some(sample_cursor(2)),
            },
        ));
        assert!(s.history_has_more);
        assert_eq!(s.history_virtual_row_count(), 3);

        // さらに読み込む（二重開始はガードで抑止）
        let (more_req, cur, q) = s.begin_history_load_more().expect("load more");
        assert_eq!(more_req, req2);
        assert_eq!(cur.rowid, 2);
        assert_eq!(q, "rust");
        assert!(s.begin_history_load_more().is_none());

        assert!(s.apply_history_load_more(
            more_req,
            HistoryPage {
                items: vec![sample_history("vid00000002"), sample_history("vid00000003")],
                next_cursor: None,
            },
        ));
        let ids: Vec<&str> = s.history.iter().map(|h| h.video_id.as_str()).collect();
        assert_eq!(ids, vec!["vid00000001", "vid00000002", "vid00000003"]);
        assert!(!s.history_has_more);
        assert_eq!(s.history_virtual_row_count(), 3);
    }

    /// LP-02: 全表示行を削除して空になっても `history_has_more` と `history_cursor` を維持し、次ページ継続可能。
    #[test]
    fn lp_02_history_empty_after_delete_keeps_cursor_for_load_more() {
        let mut s = LibrarySessionState::new();
        let req = s.begin_history_load();
        assert!(s.apply_history_initial(
            req,
            HistoryPage {
                items: vec![sample_history("vid00000001")],
                next_cursor: Some(sample_cursor(10)),
            },
        ));
        assert!(s.remove_history_local("vid00000001"));
        assert!(s.history.is_empty());
        assert!(s.history_has_more);
        assert_eq!(s.history_virtual_row_count(), 0);

        // 空状態からでも次ページ取得を開始できる
        let (more_req, cur, _) = s.begin_history_load_more().expect("can still load more");
        assert_eq!(cur.rowid, 10);
        assert!(s.apply_history_load_more(
            more_req,
            HistoryPage {
                items: vec![sample_history("vid00000002")],
                next_cursor: None,
            },
        ));
        assert_eq!(s.history.len(), 1);
        assert_eq!(s.history[0].video_id, "vid00000002");
    }

    /// LP-03: 先頭再読込（`begin_history_load`）進行中は「さらに読み込む」を抑止し、
    /// 進行中の「さらに読み込む」は検索語変更で世代失効して破棄される。
    #[test]
    fn lp_03_history_load_more_invalidated_by_new_query() {
        let mut s = LibrarySessionState::new();
        let req1 = s.begin_history_load();
        assert!(s.apply_history_initial(
            req1,
            HistoryPage {
                items: vec![sample_history("vid00000001")],
                next_cursor: Some(sample_cursor(1)),
            },
        ));
        // 先頭再読込の進行中は同一世代＋旧カーソルでの追加読込を抑止する
        let reload_req = s.begin_history_load();
        assert!(s.begin_history_load_more().is_none());
        assert!(s.apply_history_initial(
            reload_req,
            HistoryPage {
                items: vec![sample_history("vid00000001")],
                next_cursor: Some(sample_cursor(1)),
            },
        ));

        let (more_req, _, _) = s.begin_history_load_more().unwrap();

        // 検索語変更で世代が進む
        let _req2 = s.set_history_query("new".to_string());
        assert!(!s.apply_history_load_more(
            more_req,
            HistoryPage {
                items: vec![sample_history("vid00000002")],
                next_cursor: None,
            },
        ));
    }

    /// LP-04: 横断検索は空・空白入力で即空にし、旧世代の応答を破棄する。
    #[test]
    fn lp_04_cross_search_empty_and_generation_guard() {
        let mut s = LibrarySessionState::new();
        let (req1, q1) = s.set_search_query("  music  ".to_string());
        assert_eq!(q1.as_deref(), Some("music"));
        assert!(s.search_loading);

        // 空白のみ入力で即座に未検索・空へ戻る
        let (req2, q2) = s.set_search_query("   ".to_string());
        assert!(q2.is_none());
        assert!(!s.search_loading);
        assert!(s.search_items.is_empty());
        assert_ne!(req1, req2);

        // 遅れて到着した req1 の応答は破棄される
        assert!(!s.apply_search(
            req1,
            vec![LibrarySearchItem {
                video_id: "jNQXAC9IVRw".to_string(),
                title: "Stale".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
                sources: vec![LibrarySource::History],
            }],
        ));
        assert!(s.search_items.is_empty());
    }

    /// LP-05: 視聴統計タブの要求世代管理（旧世代破棄・失敗時 loading 解除）。
    #[test]
    fn lp_05_stats_generation_guard_and_error_recovery() {
        let mut s = LibrarySessionState::new();
        let req1 = s.begin_stats_load();
        let req2 = s.begin_stats_load();
        assert!(s.stats_loading);

        // 旧世代 req1 の応答は破棄
        assert!(!s.apply_stats(
            req1,
            HistoryStats {
                total_sec: 10,
                entry_count: 1,
                by_channel: vec![],
                by_day: vec![],
            },
        ));
        assert!(s.stats.is_none());

        // 最新世代 req2 の応答を適用
        assert!(s.apply_stats(
            req2,
            HistoryStats {
                total_sec: 3660,
                entry_count: 2,
                by_channel: vec![HistoryChannelStat {
                    channel_id: Some("UC1".to_string()),
                    channel_title: Some("Ch1".to_string()),
                    total_sec: 3660,
                    entry_count: 2,
                }],
                by_day: vec![HistoryDayStat {
                    day: "2026-04-01".to_string(),
                    total_sec: 3660,
                    entry_count: 2,
                }],
            },
        ));
        assert!(!s.stats_loading);
        assert_eq!(s.stats.as_ref().unwrap().total_sec, 3660);

        // 再読込失敗時は既存 stats を保持しつつ loading を解除
        let req3 = s.begin_stats_load();
        assert!(s.finish_stats_err(req3));
        assert!(!s.stats_loading);
        assert_eq!(s.stats.as_ref().unwrap().total_sec, 3660);
    }

    /// LP-06: 4 帯域幅判定・キュー展開時（パネル幅 340px）しきい値・固定高仮想リスト行高が見切れゼロ要件を満たす。
    #[test]
    fn lp_06_narrow_breakpoints_and_row_heights() {
        assert_eq!(LIBRARY_NARROW_BREAKPOINT_PX, 520.0);
        assert!(!library_is_narrow_layout(1000.0, false));
        assert!(!library_is_narrow_layout(520.0, false));
        assert!(library_is_narrow_layout(519.0, false));
        // キュー展開（340px）境界: 859px -> 実効 519px < 520px (narrow)、860px -> 実効 520px (medium)
        assert!(library_is_narrow_layout(859.0, true));
        assert!(!library_is_narrow_layout(860.0, true));
        // 統計タブは実効幅 700px 未満で縦積み（キュー展開時は 1039px -> 699px で縦積み、1040px -> 700px で 2 カラム）
        assert!(!library_stats_is_narrow(700.0, false));
        assert!(library_stats_is_narrow(699.0, false));
        assert!(library_stats_is_narrow(1039.0, true));
        assert!(!library_stats_is_narrow(1040.0, true));

        // 4 帯域の境界値と ActionsPlacement 対応
        assert_eq!(library_row_width_band(600.0), LibraryRowWidthBand::Wide);
        assert_eq!(library_row_width_band(599.9), LibraryRowWidthBand::Medium);
        assert_eq!(library_row_width_band(520.0), LibraryRowWidthBand::Medium);
        assert_eq!(library_row_width_band(519.9), LibraryRowWidthBand::Narrow);
        assert_eq!(library_row_width_band(360.0), LibraryRowWidthBand::Narrow);
        assert_eq!(
            library_row_width_band(359.9),
            LibraryRowWidthBand::UltraNarrow
        );
        assert_eq!(
            LibraryRowWidthBand::Wide.actions_placement(),
            ActionsPlacement::Below
        );
        assert_eq!(
            LibraryRowWidthBand::Medium.actions_placement(),
            ActionsPlacement::Below
        );
        assert_eq!(
            LibraryRowWidthBand::Narrow.actions_placement(),
            ActionsPlacement::FullWidthBelow
        );
        assert_eq!(
            LibraryRowWidthBand::UltraNarrow.actions_placement(),
            ActionsPlacement::FullWidthBelow
        );

        // 4 帯域 × 両密度の固定行高
        let cases = [
            (600.0_f32, 114.0_f32, 98.0_f32, ActionsPlacement::Below, 1),
            (520.0, 140.0, 124.0, ActionsPlacement::Below, 2),
            (360.0, 146.0, 130.0, ActionsPlacement::FullWidthBelow, 2),
            (359.0, 172.0, 156.0, ActionsPlacement::FullWidthBelow, 3),
        ];
        // `.line_height(px(16.0))` 統一時の最悪補足行高（横断検索バッジ枠線 2px 込み = 18px）
        const TITLE_2LINES_PX: f32 = 38.0;
        const SUB_MAX_PX: f32 = 18.0;
        const ACTION_CHIP_PX: f32 = 22.0;
        const ACTION_GAP_PX: f32 = 4.0;
        const FULL_WIDTH_GAP_PX: f32 = 6.0;
        const BORDER_B_PX: f32 = 1.0;

        for (eff, comf_h, comp_h, placement, action_rows) in cases {
            assert_eq!(library_row_width_band(eff).actions_placement(), placement);
            assert_eq!(
                library_virtual_row_height(eff, Density::Comfortable),
                comf_h
            );
            assert_eq!(library_virtual_row_height(eff, Density::Compact), comp_h);

            let actions_h =
                ACTION_CHIP_PX * action_rows as f32 + ACTION_GAP_PX * (action_rows - 1) as f32;
            for (density, row_h) in [(Density::Comfortable, comf_h), (Density::Compact, comp_h)] {
                let m = density.metrics();
                let thumb_h = m.thumb_md * 9.0 / 16.0;
                let meta_top_h =
                    TITLE_2LINES_PX + m.row_sub_margin_top + SUB_MAX_PX + m.row_sub_margin_bottom;
                let required = match placement {
                    ActionsPlacement::Below => {
                        2.0 * m.row_pad_y + thumb_h.max(meta_top_h + actions_h) + BORDER_B_PX
                    }
                    ActionsPlacement::FullWidthBelow => {
                        2.0 * m.row_pad_y
                            + thumb_h.max(meta_top_h)
                            + FULL_WIDTH_GAP_PX
                            + actions_h
                            + BORDER_B_PX
                    }
                    ActionsPlacement::Side => unreachable!(),
                };
                assert!(
                    row_h >= required,
                    "eff={eff}, density={density:?}: row_h={row_h} < required={required}"
                );
            }
        }
    }

    /// LP-07: 先行する一覧取得応答が削除・解除の完了後に遅れて到着しても、削除済み項目が一覧へ復活しない。
    #[test]
    fn lp_07_stale_list_fetch_does_not_resurrect_removed_items() {
        let mut s = LibrarySessionState::new();

        // お気に入り: 先行 load 中に remove_favorite_local が走ると旧応答は世代不一致で破棄される
        let fav_req = s.begin_favorites_load();
        s.favorites.push(FavoriteEntry {
            video_id: "fav00000001".to_string(),
            title: "Fav".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
            added_at: "2026-04-01T10:00:00Z".to_string(),
        });
        assert!(s.remove_favorite_local("fav00000001"));
        assert!(!s.apply_favorites(
            fav_req,
            vec![FavoriteEntry {
                video_id: "fav00000001".to_string(),
                title: "Stale Fav".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
                added_at: "2026-04-01T10:00:00Z".to_string(),
            }],
        ));
        assert!(s.favorites.is_empty());

        // あとで見る: 先行 load 中に remove_watch_later_local が走ると旧応答は世代不一致で破棄される
        let wl_req = s.begin_watch_later_load();
        s.watch_later.push(WatchLaterEntry {
            video_id: "wl000000001".to_string(),
            title: "WL".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
            added_at: "2026-04-01T10:00:00Z".to_string(),
        });
        assert!(s.remove_watch_later_local("wl000000001"));
        assert!(!s.apply_watch_later(
            wl_req,
            vec![WatchLaterEntry {
                video_id: "wl000000001".to_string(),
                title: "Stale WL".to_string(),
                channel_id: None,
                channel_title: None,
                thumbnail_url: None,
                added_at: "2026-04-01T10:00:00Z".to_string(),
            }],
        ));
        assert!(s.watch_later.is_empty());

        // 履歴: 追加読み込み進行中に削除された動画は次ページ応答から除外され復活しない
        let h_req = s.begin_history_load();
        assert!(s.apply_history_initial(
            h_req,
            HistoryPage {
                items: vec![sample_history("vid00000001")],
                next_cursor: Some(sample_cursor(1)),
            },
        ));
        let (more_req, _, _) = s.begin_history_load_more().expect("load more");
        assert!(!s.remove_history_local("vid00000002"));
        assert!(s.apply_history_load_more(
            more_req,
            HistoryPage {
                items: vec![sample_history("vid00000002"), sample_history("vid00000003")],
                next_cursor: None,
            },
        ));
        let ids: Vec<&str> = s.history.iter().map(|h| h.video_id.as_str()).collect();
        assert_eq!(ids, vec!["vid00000001", "vid00000003"]);
    }

    /// LP-08: プレイリストタブの縦積みしきい値・キュー展開時 4 帯域判定・固定高仮想リスト行高が見切れゼロ要件を満たす。
    #[test]
    fn lp_08_playlist_breakpoints_and_row_heights() {
        assert!(!library_playlists_is_stacked(700.0, false));
        assert!(library_playlists_is_stacked(699.0, false));
        assert!(library_playlists_is_stacked(1039.0, true));
        assert!(!library_playlists_is_stacked(1040.0, true));

        // 2 ペイン表示（左 260 + ギャップ 16 = 276px）＋キュー展開（340px）:
        // 1135px -> 右ペイン幅 519px < 520px (narrow)、1136px -> 520px (medium)、1256px -> 640px (wide)
        assert!(library_playlist_items_is_narrow(1135.0, true));
        assert!(!library_playlist_items_is_narrow(1136.0, true));
        assert!(!library_playlist_items_is_narrow(1280.0, true));
        assert_eq!(
            library_playlist_row_width_band(library_playlist_items_effective_width(1255.0, true)),
            LibraryRowWidthBand::Medium
        );
        assert_eq!(
            library_playlist_row_width_band(library_playlist_items_effective_width(1256.0, true)),
            LibraryRowWidthBand::Wide
        );
        // キュー閉じ: 795px -> 右ペイン幅 519px (narrow)、796px -> 520px (medium)、916px -> 640px (wide)
        assert!(library_playlist_items_is_narrow(795.0, false));
        assert!(!library_playlist_items_is_narrow(796.0, false));
        assert_eq!(
            library_playlist_row_width_band(library_playlist_items_effective_width(915.0, false)),
            LibraryRowWidthBand::Medium
        );
        assert_eq!(
            library_playlist_row_width_band(library_playlist_items_effective_width(916.0, false)),
            LibraryRowWidthBand::Wide
        );

        // 4 帯域の境界値
        assert_eq!(
            library_playlist_row_width_band(640.0),
            LibraryRowWidthBand::Wide
        );
        assert_eq!(
            library_playlist_row_width_band(639.9),
            LibraryRowWidthBand::Medium
        );
        assert_eq!(
            library_playlist_row_width_band(520.0),
            LibraryRowWidthBand::Medium
        );
        assert_eq!(
            library_playlist_row_width_band(519.9),
            LibraryRowWidthBand::Narrow
        );
        assert_eq!(
            library_playlist_row_width_band(360.0),
            LibraryRowWidthBand::Narrow
        );
        assert_eq!(
            library_playlist_row_width_band(359.9),
            LibraryRowWidthBand::UltraNarrow
        );

        // 4 帯域 × 両密度の固定行高と見切れゼロ検証（補足行 `.line_height(px(16.0))` 前提）
        let cases = [
            (640.0_f32, 112.0_f32, 96.0_f32, ActionsPlacement::Below, 1),
            (520.0, 138.0, 122.0, ActionsPlacement::Below, 2),
            (360.0, 146.0, 128.0, ActionsPlacement::FullWidthBelow, 2),
            (359.0, 172.0, 154.0, ActionsPlacement::FullWidthBelow, 3),
        ];
        const TITLE_2LINES_PX: f32 = 38.0;
        const SUB_LINE_PX: f32 = 16.0;
        const ACTION_CHIP_PX: f32 = 22.0;
        const ACTION_GAP_PX: f32 = 4.0;
        const FULL_WIDTH_GAP_PX: f32 = 6.0;
        const BORDER_B_PX: f32 = 1.0;

        for (pane_w, comf_h, comp_h, placement, action_rows) in cases {
            assert_eq!(
                library_playlist_row_width_band(pane_w).actions_placement(),
                placement
            );
            assert_eq!(
                library_playlist_row_height(pane_w, Density::Comfortable),
                comf_h
            );
            assert_eq!(
                library_playlist_row_height(pane_w, Density::Compact),
                comp_h
            );

            let actions_h =
                ACTION_CHIP_PX * action_rows as f32 + ACTION_GAP_PX * (action_rows - 1) as f32;
            for (density, row_h) in [(Density::Comfortable, comf_h), (Density::Compact, comp_h)] {
                let m = density.metrics();
                let thumb_h = m.thumb_md * 9.0 / 16.0;
                let meta_top_h =
                    TITLE_2LINES_PX + m.row_sub_margin_top + SUB_LINE_PX + m.row_sub_margin_bottom;
                let required = match placement {
                    ActionsPlacement::Below => {
                        2.0 * m.row_pad_y + thumb_h.max(meta_top_h + actions_h) + BORDER_B_PX
                    }
                    ActionsPlacement::FullWidthBelow => {
                        2.0 * m.row_pad_y
                            + thumb_h.max(meta_top_h)
                            + FULL_WIDTH_GAP_PX
                            + actions_h
                            + BORDER_B_PX
                    }
                    ActionsPlacement::Side => unreachable!(),
                };
                assert!(
                    row_h >= required,
                    "pane_w={pane_w}, density={density:?}: row_h={row_h} < required={required}"
                );
            }
        }
    }

    /// LP-09: `playlist_virtual_row_count` が `pl_has_more` の有無と空状態で正しく算出される。
    #[test]
    fn lp_09_playlist_virtual_row_count() {
        let mut s = LibrarySessionState::new();
        assert_eq!(s.playlist_virtual_row_count(), 0);
        s.playlist.pl_has_more = true;
        // 空状態時は 0（空ボックス側に「さらに読み込む」を出す）
        assert_eq!(s.playlist_virtual_row_count(), 0);

        s.playlist.items.push(PlaylistEntry {
            video_id: "vid00000001".to_string(),
            title: "V1".to_string(),
            channel_id: None,
            channel_title: None,
            thumbnail_url: None,
            position: 0,
            published_at: None,
            import_epoch: Some(1),
        });
        assert_eq!(s.playlist_virtual_row_count(), 2);
        s.playlist.pl_has_more = false;
        assert_eq!(s.playlist_virtual_row_count(), 1);
    }
}
