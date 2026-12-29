//! ライブラリ画面 `/library` の状態機械（`LibrarySessionState`・`LibraryPageState`）。

use std::collections::HashSet;

use gpui::{App, AppContext as _, Entity, ScrollHandle, UniformListScrollHandle};
use ytb_core::model::{
    FavoriteEntry, HistoryCursor, HistoryPage, HistoryStats, LibrarySearchItem, WatchHistory,
    WatchLaterEntry,
};

use crate::components::scrollbar::{ScrollablePane, VerticalScrollbarView};
use crate::components::text_input::TextInput;
use crate::i18n::{t, Language};
use crate::logic::async_guard::{GenerationToken, InFlightTracker, RequestGeneration};
use crate::logic::feed::PrefetchGuard;
use crate::logic::library::{
    merge_history_page, normalize_library_search_query, LibraryServiceFilter, LibraryTab,
};
use crate::logic::playlist::PlaylistTabState;
use crate::logic::video_actions::VideoActionState;
use crate::theme::Theme;

/// プレイリスト並替・一括操作コミット完了後に旧世代判定で結果を破棄した際の再同期方針（#703）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostMutationSyncAction {
    None,
    ReloadCurrentService,
    InvalidateLoadedService,
}

/// `/library` 画面の純粋状態機械（要求世代・ページング・検索・統計・行アクション状態、単体テスト対象）。
#[derive(Debug)]
pub struct LibrarySessionState {
    pub active_tab: LibraryTab,
    pub service_filter: LibraryServiceFilter,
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
    /// 直近に DB から読み込んだ履歴一覧のサービス絞り込み条件（`None` は未読込／失効済み、#703）。
    pub history_loaded_service: Option<LibraryServiceFilter>,
    /// 履歴削除・Undo 復元の同一 `video_id` 相互排他用インフライト集合。
    pub history_in_flight: InFlightTracker<String>,
    /// 追加読み込み進行中に削除された `video_id`（遅延到着した次ページ応答への再混入防止）。
    pub history_removed_during_load: HashSet<String>,
    pub history_prefetch_guard: PrefetchGuard,

    // お気に入りタブ
    pub favorites: Vec<FavoriteEntry>,
    pub favorites_loading: bool,
    pub favorites_req: RequestGeneration,
    pub favorites_prefetch_guard: PrefetchGuard,

    // あとで見るタブ
    pub watch_later: Vec<WatchLaterEntry>,
    pub watch_later_loading: bool,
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
    /// 直近に DB から読み込んだプレイリスト項目のサービス絞り込み条件（`None` は未読込／失効済み、#703）。
    pub playlist_loaded_service: Option<LibraryServiceFilter>,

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
            service_filter: LibraryServiceFilter::All,
            initialized: false,
            video_actions: VideoActionState::new(true),
            history: Vec::new(),
            history_cursor: None,
            history_has_more: false,
            history_loading: false,
            history_loading_more: false,
            history_query: String::new(),
            history_req: RequestGeneration::new(),
            history_loaded_service: None,
            history_in_flight: InFlightTracker::new(),
            history_removed_during_load: HashSet::new(),
            history_prefetch_guard: PrefetchGuard::default(),
            favorites: Vec::new(),
            favorites_loading: false,
            favorites_req: RequestGeneration::new(),
            favorites_prefetch_guard: PrefetchGuard::default(),
            watch_later: Vec::new(),
            watch_later_loading: false,
            watch_later_req: RequestGeneration::new(),
            watch_later_prefetch_guard: PrefetchGuard::default(),
            search_query: String::new(),
            search_items: Vec::new(),
            search_loading: false,
            search_req: RequestGeneration::new(),
            search_prefetch_guard: PrefetchGuard::default(),
            playlist: PlaylistTabState::default(),
            playlist_loaded_service: None,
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
    #[cfg(test)]
    pub fn history_virtual_row_count(&self) -> usize {
        if self.history.is_empty() {
            0
        } else {
            self.history.len() + usize::from(self.history_has_more)
        }
    }

    /// お気に入り一覧取得開始。
    pub fn begin_favorites_load(&mut self) -> GenerationToken {
        self.favorites_loading = true;
        self.favorites_req.issue()
    }

    /// お気に入り一覧応答を適用する。旧世代は破棄。
    pub fn apply_favorites(&mut self, req: GenerationToken, items: Vec<FavoriteEntry>) -> bool {
        if !self.favorites_req.is_current(req) {
            return false;
        }
        self.favorites_loading = false;
        self.favorites = items;
        self.favorites_prefetch_guard.clear();
        true
    }

    /// お気に入り一覧取得失敗完了。最新世代なら `favorites_loading` を解除し `true`。
    pub fn finish_favorites_err(&mut self, req: GenerationToken) -> bool {
        if !self.favorites_req.is_current(req) {
            return false;
        }
        self.favorites_loading = false;
        true
    }

    /// お気に入り一覧から指定 `video_id` を即時除去し、先行取得の世代を失効させて復活を防ぐ。
    pub fn remove_favorite_local(&mut self, video_id: &str) -> bool {
        self.favorites_req.invalidate();
        // 先行取得応答を失効させるため、恒久的な読み込み中固着を防ぐ
        self.favorites_loading = false;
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
        self.watch_later_loading = true;
        self.watch_later_req.issue()
    }

    /// あとで見る一覧応答を適用する。旧世代は破棄。
    pub fn apply_watch_later(&mut self, req: GenerationToken, items: Vec<WatchLaterEntry>) -> bool {
        if !self.watch_later_req.is_current(req) {
            return false;
        }
        self.watch_later_loading = false;
        self.watch_later = items;
        self.watch_later_prefetch_guard.clear();
        true
    }

    /// あとで見る一覧取得失敗完了。最新世代なら `watch_later_loading` を解除し `true`。
    pub fn finish_watch_later_err(&mut self, req: GenerationToken) -> bool {
        if !self.watch_later_req.is_current(req) {
            return false;
        }
        self.watch_later_loading = false;
        true
    }

    /// あとで見る一覧から指定 `video_id` を即時除去し、先行取得の世代を失効させて復活を防ぐ。
    pub fn remove_watch_later_local(&mut self, video_id: &str) -> bool {
        self.watch_later_req.invalidate();
        // 先行取得応答を失効させるため、恒久的な読み込み中固着を防ぐ
        self.watch_later_loading = false;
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

    /// サービス絞り込みを切り替え、DB 側ページング対象（履歴・プレイリスト項目）の
    /// 旧世代応答・カーソルを失効させて再読込を要求する（#703 案 B）。
    pub fn set_service_filter(&mut self, svc: LibraryServiceFilter) -> bool {
        if self.service_filter == svc {
            return false;
        }
        self.service_filter = svc;
        self.reset_prefetch_buckets();

        self.history.clear();
        self.history_cursor = None;
        self.history_has_more = false;
        self.history_loading = false;
        self.history_loading_more = false;
        self.history_removed_during_load.clear();
        self.history_req.invalidate();
        self.history_loaded_service = None;

        self.playlist.items_service_filtered = svc != LibraryServiceFilter::All;
        self.playlist.items_req.invalidate();
        self.playlist.clear_selected_items();
        self.playlist_loaded_service = None;
        true
    }

    /// プレイリスト並替・一括操作コミット完了時に、`items_req` が途中で進んでいた場合
    /// （例: 進行中のサービス切替でコミット前 WAL スナップショットを読み出した場合）の
    /// 再同期アクションを決定する（#703）。
    pub fn resolve_post_playlist_mutation_sync(
        &self,
        pl_id: i64,
        req_before: GenerationToken,
    ) -> PostMutationSyncAction {
        if self.playlist.selected_id != Some(pl_id)
            || self.playlist.items_req.is_current(req_before)
        {
            PostMutationSyncAction::None
        } else if self.active_tab == LibraryTab::Playlists {
            PostMutationSyncAction::ReloadCurrentService
        } else {
            PostMutationSyncAction::InvalidateLoadedService
        }
    }

    /// 別タブ滞在中などで旧世代の並替・一括操作がコミット完了した際に選択中一覧を失効させる。
    pub fn invalidate_playlist_items_loaded_state(&mut self) {
        self.playlist.items_req.invalidate();
        self.playlist.clear_selected_items();
        self.playlist_loaded_service = None;
    }

    /// プレイリスト項目仮想リストの行数（「さらに読み込む」行を含む）。
    #[cfg(test)]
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
    pub history_scrollbar: Entity<VerticalScrollbarView>,
    pub history_pane: Entity<ScrollablePane>,
    pub favorites_scroll_handle: UniformListScrollHandle,
    pub favorites_scrollbar: Entity<VerticalScrollbarView>,
    pub favorites_pane: Entity<ScrollablePane>,
    pub watch_later_scroll_handle: UniformListScrollHandle,
    pub watch_later_scrollbar: Entity<VerticalScrollbarView>,
    pub watch_later_pane: Entity<ScrollablePane>,
    pub search_scroll_handle: UniformListScrollHandle,
    pub search_scrollbar: Entity<VerticalScrollbarView>,
    pub search_pane: Entity<ScrollablePane>,
    pub playlist_items_scroll_handle: UniformListScrollHandle,
    pub playlist_items_scrollbar: Entity<VerticalScrollbarView>,
    pub playlist_items_pane: Entity<ScrollablePane>,
    pub playlists_list_scroll_handle: ScrollHandle,
    pub playlists_list_scrollbar: Entity<VerticalScrollbarView>,
    pub playlists_list_pane: Entity<ScrollablePane>,
    pub stats_scroll_handle: ScrollHandle,
    pub stats_scrollbar: Entity<VerticalScrollbarView>,
    pub stats_pane: Entity<ScrollablePane>,
}

impl LibraryPageState {
    pub fn new(
        history_search_input: Entity<TextInput>,
        cross_search_input: Entity<TextInput>,
        playlist_new_name_input: Entity<TextInput>,
        playlist_import_url_input: Entity<TextInput>,
        playlist_import_name_input: Entity<TextInput>,
        playlist_rename_input: Entity<TextInput>,
        cx: &mut App,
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
            history_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            history_pane: cx.new(|_| ScrollablePane::new()),
            favorites_scroll_handle: UniformListScrollHandle::new(),
            favorites_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            favorites_pane: cx.new(|_| ScrollablePane::new()),
            watch_later_scroll_handle: UniformListScrollHandle::new(),
            watch_later_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            watch_later_pane: cx.new(|_| ScrollablePane::new()),
            search_scroll_handle: UniformListScrollHandle::new(),
            search_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            search_pane: cx.new(|_| ScrollablePane::new()),
            playlist_items_scroll_handle: UniformListScrollHandle::new(),
            playlist_items_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            playlist_items_pane: cx.new(|_| ScrollablePane::new()),
            playlists_list_scroll_handle: ScrollHandle::new(),
            playlists_list_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            playlists_list_pane: cx.new(|_| ScrollablePane::new()),
            stats_scroll_handle: ScrollHandle::new(),
            stats_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            stats_pane: cx.new(|_| ScrollablePane::new()),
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
