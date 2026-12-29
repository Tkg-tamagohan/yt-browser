//! 検索画面 `/search`（`src/routes/search/+page.svelte` 準拠）。
//!
//! 検索フォーム・検索結果一覧（共有 `VideoRow` `ThumbSize::Lg`・購読・ブロック・`VideoActions`・
//! 右クリック共有 `VideoContextMenu`）・累積件数＋`pending` バッファによる「さらに読み込む」・
//! 有界サムネイル先読みを独立モジュールとして提供する。

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    div, prelude::*, px, AnyElement, App, Entity, IntoElement, SharedString,
    UniformListScrollHandle, Window,
};
use ytb_core::model::{SearchPage, SearchResult, VideoRef};

use crate::components::button::{button, ButtonVariant};
use crate::components::scrollbar::{ScrollablePane, VerticalScrollbarView};
use crate::components::text_input::TextInput;
use crate::components::video_actions::{
    compact_action_chip, video_actions, VideoActionsCallbacks, VideoActionsProps,
};
use crate::components::video_row::{
    video_row, ActionsPlacement, ThumbResolve, ThumbSize, ThumbnailTracker, VideoRowProps,
    VideoRowSlots,
};
use crate::i18n::{t, Language};
use crate::image_cache::ImageCache;
use crate::logic::feed::PrefetchGuard;
use crate::logic::format::{fmt_duration, fmt_views};
use crate::logic::search::{
    apply_initial_search, apply_load_more_search, consume_pending_only, empty_search_pagination,
    remove_blocked_channel_from_search, SearchPaginationState,
};
use crate::logic::video_actions::{video_ref_from_search, VideoActionState};
use crate::theme::{Density, DensityMetrics, Theme};

/// 仮想リストでサムネイル先読みする 1 ウィンドウあたりの上限件数（LRU 上限 256 件より十分小さく保つ）。
pub const SEARCH_THUMB_PREFETCH_WINDOW: usize = 32;

/// 可視範囲変化でサムネイル先読みを再評価するスクロールバケット幅（行数）。
pub const SEARCH_PREFETCH_BUCKET_SIZE: usize = 8;

/// 検索行を広幅（1 段アクション、`ActionsPlacement::Below`）で描画する実効幅の閾値（px）。
pub const SEARCH_WIDE_BREAKPOINT_PX: f32 = 640.0;

/// 検索行を全幅折り返し（`ActionsPlacement::FullWidthBelow`）へ切り替える実効幅の閾値（px）。
pub const SEARCH_NARROW_BREAKPOINT_PX: f32 = 520.0;

/// 検索行を極狭幅（全幅 3 段アクション）へ切り替える実効幅の閾値（px）。
pub const SEARCH_ULTRA_NARROW_BREAKPOINT_PX: f32 = 340.0;

/// キューパネル表示時の確保幅（`shell/queue.rs` の `render_queue_panel` 幅と一致）。
pub const SEARCH_QUEUE_PANEL_WIDTH_PX: f32 = 340.0;

/// `/search` 動画行の実効幅帯（4 帯域）。
///
/// 仮想リスト 1 行の固定高さと `ActionsPlacement` を単一基準で決定する。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchRowWidthBand {
    /// `eff >= 640.0`: メタ下段 1 段チップ収容（`ActionsPlacement::Below`）。
    Wide,
    /// `520.0 <= eff < 640.0`: メタ下段 2 段チップ折り返し（`ActionsPlacement::Below`）。
    Medium,
    /// `340.0 <= eff < 520.0`: サムネイル下全幅 2 段チップ（`ActionsPlacement::FullWidthBelow`）。
    Narrow,
    /// `eff < 340.0`: サムネイル下全幅 3 段チップ（`ActionsPlacement::FullWidthBelow`）。
    UltraNarrow,
}

impl SearchRowWidthBand {
    /// この幅帯に対応するアクション配置を返す。
    pub const fn actions_placement(self) -> ActionsPlacement {
        match self {
            Self::Wide | Self::Medium => ActionsPlacement::Below,
            Self::Narrow | Self::UltraNarrow => ActionsPlacement::FullWidthBelow,
        }
    }

    /// この幅帯と表示密度に対応する仮想リスト 1 行の固定高さ（px）を返す。
    pub const fn row_height(self, density: Density) -> f32 {
        match (self, density) {
            (Self::Wide, Density::Comfortable) => 112.0,
            (Self::Wide, Density::Compact) => 94.0,
            (Self::Medium, Density::Comfortable) => 136.0,
            (Self::Medium, Density::Compact) => 120.0,
            (Self::Narrow, Density::Comfortable) => 166.0,
            (Self::Narrow, Density::Compact) => 134.0,
            (Self::UltraNarrow, Density::Comfortable) => 192.0,
            (Self::UltraNarrow, Density::Compact) => 160.0,
        }
    }
}

/// キューパネルを除いた `/search` の実効表示幅（px）を返す。
pub fn search_effective_width(viewport_width: f32, queue_open: bool) -> f32 {
    if queue_open {
        (viewport_width - SEARCH_QUEUE_PANEL_WIDTH_PX).max(0.0)
    } else {
        viewport_width.max(0.0)
    }
}

/// 実効幅 `effective_width`（px）から `/search` 動画行の幅帯を返す。
pub fn search_row_width_band(effective_width: f32) -> SearchRowWidthBand {
    if effective_width >= SEARCH_WIDE_BREAKPOINT_PX {
        SearchRowWidthBand::Wide
    } else if effective_width >= SEARCH_NARROW_BREAKPOINT_PX {
        SearchRowWidthBand::Medium
    } else if effective_width >= SEARCH_ULTRA_NARROW_BREAKPOINT_PX {
        SearchRowWidthBand::Narrow
    } else {
        SearchRowWidthBand::UltraNarrow
    }
}

/// 実効幅 `effective_width`（px）から `/search` 動画行のアクション配置を返す。
#[cfg(test)]
pub fn search_actions_placement(effective_width: f32) -> ActionsPlacement {
    search_row_width_band(effective_width).actions_placement()
}

/// 狭い実効幅のため、アクション群をサムネイル下の全幅へ折り返すレイアウトを使うべきか。
#[cfg(test)]
pub fn search_is_narrow_layout(viewport_width: f32, queue_open: bool) -> bool {
    matches!(
        search_actions_placement(search_effective_width(viewport_width, queue_open)),
        ActionsPlacement::FullWidthBelow
    )
}

/// 仮想リスト 1 行の固定高さ（`uniform_list` 用）。
/// `ThumbSize::Lg` 16:9 サムネイル高さ・2 行クランプ済みタイトル・1 行非折り返し補足行・
/// 幅帯別の折り返しアクションチップ群（1〜3 段）・下罫線（1px）を
/// クリップせず収める高さを確保する。
pub fn search_virtual_row_height(effective_width: f32, density: Density) -> f32 {
    search_row_width_band(effective_width).row_height(density)
}

/// `/search` 画面のページング・実行中状態・要求世代・行アクション状態（単体テスト対象）。
#[derive(Debug)]
pub struct SearchSessionState {
    pub pagination: SearchPaginationState,
    pub searching: bool,
    /// 検索・追加読み込みの完了順逆転を防ぐ単調増加世代。
    pub search_seq: u64,
    pub searched_query: String,
    pub searched_once: bool,
    /// 直近の検索失敗メッセージ（初回検索失敗のエラー状態表示用）。
    pub last_error: Option<String>,
    /// 直近に試行した検索クエリ（失敗時の再試行ボタン用）。
    pub last_attempted_query: String,
    pub subscribe_in_flight: HashSet<String>,
    pub block_in_flight: HashSet<String>,
    /// 検索・追加読み込みの進行中にブロックされたチャンネル ID（応答到着時の再混入防止）。
    pub blocked_channels: HashSet<String>,
    /// 初回表示や再同期判定用の初期化済みフラグ。
    pub initialized: bool,
    /// 行アクション（お気に入り・プレイリスト・あとで見る）の状態。
    pub video_actions: VideoActionState,
    /// サムネイル先読み済みの直近スクロールバケットおよび被覆範囲ガード（毎フレーム再取得防止）。
    pub prefetch_guard: PrefetchGuard,
}

impl Default for SearchSessionState {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchSessionState {
    pub fn new() -> Self {
        Self {
            pagination: empty_search_pagination(),
            searching: false,
            search_seq: 0,
            searched_query: String::new(),
            searched_once: false,
            last_error: None,
            last_attempted_query: String::new(),
            subscribe_in_flight: HashSet::new(),
            block_in_flight: HashSet::new(),
            blocked_channels: HashSet::new(),
            initialized: false,
            video_actions: VideoActionState::new(true),
            prefetch_guard: PrefetchGuard::default(),
        }
    }

    /// 新規検索・追加読み込みの開始を記録し、照合用の要求世代を返す。
    pub fn begin_request(&mut self) -> u64 {
        self.search_seq = self.search_seq.wrapping_add(1);
        self.searching = true;
        self.search_seq
    }

    /// 新規検索開始時にセッション内ブロック記録を初期化し、照合用の要求世代を返す。
    pub fn begin_initial_request(&mut self) -> u64 {
        self.blocked_channels.clear();
        self.last_error = None;
        self.begin_request()
    }

    /// 試行クエリを記録して新規検索を開始し、照合用の要求世代を返す。
    pub fn begin_initial_request_for(&mut self, query: String) -> u64 {
        self.last_attempted_query = query;
        self.begin_initial_request()
    }

    fn filter_session_blocked(&self, mut page: SearchPage) -> SearchPage {
        if !self.blocked_channels.is_empty() {
            page.items.retain(|item| {
                item.channel_id
                    .as_deref()
                    .map(|cid| !self.blocked_channels.contains(cid))
                    .unwrap_or(true)
            });
        }
        page
    }

    /// 初回検索応答を適用する。旧世代なら破棄して `false` を返す。
    pub fn apply_initial(&mut self, seq: u64, query: String, page: SearchPage) -> bool {
        if seq != self.search_seq {
            return false;
        }
        self.searching = false;
        self.last_error = None;
        let filtered = self.filter_session_blocked(page);
        self.pagination = apply_initial_search(filtered);
        self.searched_query = query;
        self.searched_once = true;
        self.prefetch_guard.clear();
        true
    }

    /// バックエンド通信なしで `pending` バッファから次ページ分を追記する。
    pub fn consume_pending(&mut self) {
        self.pagination = consume_pending_only(&self.pagination);
    }

    /// 追加読み込み応答を適用する。旧世代なら破棄して `false` を返す。
    pub fn apply_load_more(&mut self, seq: u64, page: SearchPage, requested_count: usize) -> bool {
        if seq != self.search_seq {
            return false;
        }
        self.searching = false;
        self.last_error = None;
        let filtered = self.filter_session_blocked(page);
        self.pagination = apply_load_more_search(&self.pagination, filtered, requested_count);
        true
    }

    /// 検索・追加読み込み失敗完了を処理する。最新世代なら `searching` を解除し `true` を返す。
    pub fn finish_err(&mut self, seq: u64) -> bool {
        if seq != self.search_seq {
            return false;
        }
        self.searching = false;
        true
    }

    /// エラーメッセージ付きで初回検索失敗完了を処理する。最新世代なら `last_error` を更新し `true` を返す。
    pub fn finish_err_with_message(&mut self, seq: u64, message: impl Into<String>) -> bool {
        if seq != self.search_seq {
            return false;
        }
        self.searching = false;
        self.last_error = Some(message.into());
        true
    }

    /// 現在の `/search` 画面表示状態（エラー/再試行・結果・検索中・空・初期ヒント）を判定する。
    ///
    /// 前回の結果が残っている状態で新しい初回検索が失敗した場合も、`last_error` と再試行導線を
    /// 隠さないよう `Error` 状態を `!results.is_empty()` より優先する。
    pub fn view_state(&self) -> SearchViewState {
        if self.last_error.is_some() && !self.searching {
            SearchViewState::Error
        } else if !self.pagination.results.is_empty() {
            SearchViewState::Results
        } else if self.searching {
            SearchViewState::Searching
        } else if self.searched_once || self.pagination.has_more {
            SearchViewState::Empty
        } else {
            SearchViewState::InitialHint
        }
    }

    /// チャンネルブロック成功時に表示済み一覧と `pending` 双方から該当チャンネルを除外し、
    /// 進行中の検索・追加読み込み完了時の再混入を防ぐ。
    pub fn remove_blocked_channel(&mut self, channel_id: &str) {
        self.blocked_channels.insert(channel_id.to_string());
        self.pagination = remove_blocked_channel_from_search(&self.pagination, channel_id);
        self.prefetch_guard.clear();
    }

    /// 仮想リストの表示行数（表示中結果が 1 件以上ある場合のみ末尾「さらに読み込む」行を含む）。
    pub fn display_row_count(&self) -> usize {
        if self.pagination.results.is_empty() {
            0
        } else {
            self.pagination.results.len() + usize::from(self.pagination.has_more)
        }
    }
}

/// `/search` 画面全体の状態一式（GPUI 入力エンティティ・スクロールハンドル含む）。
pub struct SearchPageState {
    pub query_input: Entity<TextInput>,
    pub session: SearchSessionState,
    pub list_scroll_handle: UniformListScrollHandle,
    pub list_scrollbar: Entity<VerticalScrollbarView>,
    pub list_pane: Entity<ScrollablePane>,
}

impl SearchPageState {
    pub fn new(query_input: Entity<TextInput>, cx: &mut App) -> Self {
        Self {
            query_input,
            session: SearchSessionState::new(),
            list_scroll_handle: UniformListScrollHandle::new(),
            list_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            list_pane: cx.new(|_| ScrollablePane::new()),
        }
    }

    /// 初回検索結果を反映し、適用できた場合はスクロール位置を先頭へ戻す。
    pub fn apply_initial(&mut self, seq: u64, query: String, page: SearchPage) -> bool {
        if self.session.apply_initial(seq, query, page) {
            self.list_scroll_handle = UniformListScrollHandle::new();
            true
        } else {
            false
        }
    }

    /// テーマ・言語変更を検索語入力欄へ反映する。
    pub fn sync_theme_and_lang(&self, theme: Theme, lang: Language, cx: &mut App) {
        let ph = SharedString::new_static(t(lang, "search.placeholder"));
        self.query_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(ph, cx);
        });
    }

    /// テーマ変更のみを検索語入力欄へ反映する。
    pub fn sync_theme(&self, theme: Theme, cx: &mut App) {
        self.query_input
            .update(cx, |inp, cx| inp.set_theme(theme, cx));
    }
}

pub type SearchClickCb = Rc<dyn Fn(&mut Window, &mut App) + 'static>;
pub type SearchPlayCb = Rc<dyn Fn(String, &mut Window, &mut App) + 'static>;
pub type SearchSubscribeCb = Rc<dyn Fn(String, String, &mut Window, &mut App) + 'static>;
pub type SearchBlockCb = Rc<dyn Fn(String, String, &mut Window, &mut App) + 'static>;
pub type SearchVideoToggleCb = Rc<dyn Fn(VideoRef, bool, &mut Window, &mut App) + 'static>;
pub type SearchVideoActionCb = Rc<dyn Fn(VideoRef, &mut Window, &mut App) + 'static>;
pub type SearchPlaylistMenuCb =
    Rc<dyn Fn(String, VideoRef, f32, f32, &mut Window, &mut App) + 'static>;
pub type SearchContextMenuCb = Rc<dyn Fn(VideoRef, f32, f32, &mut Window, &mut App) + 'static>;
pub type SearchHoverCb = Rc<dyn Fn(String, bool, &mut Window, &mut App) + 'static>;

/// 検索結果行の操作コールバック群。
#[derive(Clone)]
pub struct SearchRowCallbacks {
    pub on_play: SearchPlayCb,
    pub on_subscribe: SearchSubscribeCb,
    pub on_block: SearchBlockCb,
    pub on_toggle_fav: SearchVideoToggleCb,
    pub on_toggle_playlist_menu: SearchPlaylistMenuCb,
    pub on_open_context_menu: SearchContextMenuCb,
    pub on_toggle_watch_later: SearchVideoToggleCb,
    pub on_queue_add: SearchVideoActionCb,
    pub on_queue_play_next: SearchVideoActionCb,
    pub on_toggle_live_wait: SearchVideoToggleCb,
    pub on_hover: SearchHoverCb,
}

/// `/search` 画面全体の操作コールバック群。
pub struct SearchPageCallbacks {
    pub on_search: SearchClickCb,
    pub on_load_more: SearchClickCb,
    pub on_retry: SearchClickCb,
}

/// `/search` 画面の表示状態。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchViewState {
    InitialHint,
    Searching,
    Error,
    Results,
    Empty,
}

/// 検索結果行描画に必要な共有読み取りコンテキスト。
pub struct SearchRowRenderCtx<'a> {
    pub state: &'a SearchPageState,
    pub image_cache: &'a ImageCache,
    pub thumbs: &'a ThumbnailTracker,
    pub waiting_ids: &'a HashSet<String>,
    pub active_menu_trigger_key: Option<&'a str>,
    pub selected_video_id: Option<&'a str>,
    pub metrics: DensityMetrics,
    pub theme: Theme,
    pub lang: Language,
}

/// 検索結果 1 行の補足メタ行（チャンネル名・再生数・長さ）を 1 行非折り返しで組み立てる。
fn build_search_sub_row(item: &SearchResult, theme: Theme, lang: Language) -> gpui::Div {
    let mut sub_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_nowrap()
        .overflow_hidden()
        .gap_1()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted);

    let mut has_prev = false;
    if let Some(ch) = item
        .channel_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sub_row = sub_row.child(div().min_w_0().truncate().child(ch.to_string()));
        has_prev = true;
    }

    let views = fmt_views(lang, item.view_count);
    if !views.is_empty() {
        let text = if has_prev {
            format!("· {views}")
        } else {
            views
        };
        sub_row = sub_row.child(div().flex_shrink_0().child(text));
        has_prev = true;
    }

    if let Some(dur_sec) = item.duration_sec {
        let dur = fmt_duration(dur_sec as f64);
        if !dur.is_empty() {
            let text = if has_prev { format!("· {dur}") } else { dur };
            sub_row = sub_row.child(div().flex_shrink_0().child(text));
        }
    }

    sub_row
}

/// 検索結果動画行 1 件を描画する（固定高仮想リスト用）。
pub fn render_search_row(
    idx: usize,
    item: &SearchResult,
    ctx: &SearchRowRenderCtx<'_>,
    callbacks: &SearchRowCallbacks,
    fixed_height: Option<f32>,
    actions_placement: ActionsPlacement,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let vref = Rc::new(video_ref_from_search(item));
    let vid = item.video_id.clone();
    let faved = ctx.state.session.video_actions.is_faved(&vid);
    let watch_later = ctx.state.session.video_actions.is_watch_later(&vid);
    let waiting = ctx.waiting_ids.contains(&vid);
    // クリック対象位置・行インデックスに依存しない動画 ID ベースのトリガーキー
    let trigger_key = format!("search-{vid}");
    let menu_open_here = ctx.active_menu_trigger_key == Some(trigger_key.as_str());
    let selected = ctx.selected_video_id == Some(vid.as_str());

    let thumb = match ctx
        .thumbs
        .resolve(ctx.image_cache, &vid, item.thumbnail_url.as_deref())
    {
        ThumbResolve::Ready(img) => Some(img),
        _ => None,
    };

    let sub_row = build_search_sub_row(item, theme, lang);

    // アクション行: 再生 + 購読（UC/@handle ありのみ）+ ブロック（UC ありのみ）+ VideoActions（livewait = true）
    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    let on_play_btn = Rc::clone(&callbacks.on_play);
    let vid_btn = vid.clone();
    actions_row = actions_row.child(compact_action_chip(
        SharedString::from(format!("search-play-{idx}-{vid}")),
        SharedString::new_static(t(lang, "search.play")),
        false,
        false,
        false,
        theme,
        move |_, win, cx| on_play_btn(vid_btn.clone(), win, cx),
    ));

    if let Some(sub_input) = item
        .channel_id
        .as_deref()
        .or(item.uploader_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    {
        let sub_disabled = ctx.state.session.subscribe_in_flight.contains(&sub_input);
        let sub_title = item
            .channel_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&sub_input)
            .to_string();
        let on_sub = Rc::clone(&callbacks.on_subscribe);
        actions_row = actions_row.child(compact_action_chip(
            SharedString::from(format!("search-sub-{idx}-{vid}")),
            SharedString::new_static(t(lang, "search.subscribe")),
            false,
            false,
            sub_disabled,
            theme,
            move |_, win, cx| on_sub(sub_input.clone(), sub_title.clone(), win, cx),
        ));
    }

    if let Some(ch_id) = item
        .channel_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    {
        let block_disabled = ctx.state.session.block_in_flight.contains(&ch_id);
        let block_title = item
            .channel_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ch_id)
            .to_string();
        let on_block = Rc::clone(&callbacks.on_block);
        actions_row = actions_row.child(compact_action_chip(
            SharedString::from(format!("search-block-{idx}-{vid}")),
            SharedString::new_static(t(lang, "search.block")),
            false,
            true,
            block_disabled,
            theme,
            move |_, win, cx| on_block(ch_id.clone(), block_title.clone(), win, cx),
        ));
    }

    let on_fav = Rc::clone(&callbacks.on_toggle_fav);
    let vref_fav = Rc::clone(&vref);
    let on_pl = Rc::clone(&callbacks.on_toggle_playlist_menu);
    let vref_pl = Rc::clone(&vref);
    let tk_pl = trigger_key.clone();
    let on_wl = Rc::clone(&callbacks.on_toggle_watch_later);
    let vref_wl = Rc::clone(&vref);
    let on_qadd = Rc::clone(&callbacks.on_queue_add);
    let vref_qadd = Rc::clone(&vref);
    let on_qnext = Rc::clone(&callbacks.on_queue_play_next);
    let vref_qnext = Rc::clone(&vref);
    let on_lw = Rc::clone(&callbacks.on_toggle_live_wait);
    let vref_lw = Rc::clone(&vref);

    actions_row = actions_row.child(video_actions(
        VideoActionsProps {
            id_prefix: SharedString::from(format!("search-va-{idx}-{vid}")),
            faved,
            watch_later,
            livewait: true,
            waiting,
            menu_open_here,
            theme,
            lang,
        },
        VideoActionsCallbacks {
            on_toggle_fav: Box::new(move |_, win, cx| on_fav((*vref_fav).clone(), faved, win, cx)),
            on_toggle_playlist_menu: Box::new(move |x, y, win, cx| {
                on_pl(tk_pl.clone(), (*vref_pl).clone(), x, y, win, cx);
            }),
            on_toggle_watch_later: Box::new(move |_, win, cx| {
                on_wl((*vref_wl).clone(), watch_later, win, cx);
            }),
            on_queue_add: Box::new(move |_, win, cx| on_qadd((*vref_qadd).clone(), win, cx)),
            on_queue_play_next: Box::new(move |_, win, cx| {
                on_qnext((*vref_qnext).clone(), win, cx)
            }),
            on_toggle_live_wait: Some(Box::new(move |_, win, cx| {
                on_lw((*vref_lw).clone(), waiting, win, cx);
            })),
        },
    ));

    let on_play_title = Rc::clone(&callbacks.on_play);
    let vid_title = vid.clone();
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let vref_ctx = vref;
    let on_hover_row = (item.duration_sec != Some(0)).then(|| {
        let on_hover = Rc::clone(&callbacks.on_hover);
        let vid_hover = vid.clone();
        Box::new(move |hovered: &bool, win: &mut Window, cx: &mut App| {
            on_hover(vid_hover.clone(), *hovered, win, cx);
        }) as crate::components::video_row::RowHoverCallback
    });

    let row = video_row(
        VideoRowProps {
            id: SharedString::from(format!("search-row-{idx}-{vid}")).into(),
            title: SharedString::from(item.title.clone()),
            thumb,
            thumb_size: ThumbSize::Lg,
            dimmed: false,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            service_badge: crate::components::video_row::service_badge_for_video_id(&vid, lang),
            metrics: ctx.metrics,
            theme,
        },
        VideoRowSlots {
            leading: None,
            sub: sub_row.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play_title(vid_title.clone(), win, cx);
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
            on_hover: on_hover_row,
        },
    );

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
        row.into_any_element()
    }
}

/// 仮想リスト末尾の「さらに読み込む」行を描画する。
pub fn render_search_load_more_row(
    searching: bool,
    fixed_height: f32,
    theme: Theme,
    lang: Language,
    on_load_more: SearchClickCb,
) -> AnyElement {
    let label = if searching {
        SharedString::new_static(t(lang, "search.searching"))
    } else {
        SharedString::new_static(t(lang, "search.loadMore"))
    };
    div()
        .h(px(fixed_height))
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .child(button(
            "search-load-more-vlist",
            label,
            ButtonVariant::Default,
            searching,
            theme,
            move |_, win, cx| on_load_more(win, cx),
        ))
        .into_any_element()
}

/// `/search` 画面全体を描画する。
///
/// `list_el` は `!state.session.pagination.results.is_empty()` のときに
/// 呼び出し側（`ShellView`）が構築した `virtual_list` を受け取る。
pub fn render_search_page(
    state: &SearchPageState,
    query_non_empty: bool,
    list_el: Option<AnyElement>,
    theme: Theme,
    lang: Language,
    callbacks: SearchPageCallbacks,
) -> impl IntoElement {
    let session = &state.session;
    let search_label = if session.searching {
        SharedString::new_static(t(lang, "search.searching"))
    } else {
        SharedString::new_static(t(lang, "search.button"))
    };
    let on_search = Rc::clone(&callbacks.on_search);

    let search_form = div()
        .flex()
        .items_center()
        .gap_2()
        .flex_shrink_0()
        .child(div().flex_1().min_w_0().child(state.query_input.clone()))
        .child(button(
            "search-submit-btn",
            search_label,
            ButtonVariant::Primary,
            session.searching || !query_non_empty,
            theme,
            move |_, win, cx| on_search(win, cx),
        ));

    let mut page = div()
        .id("ytb-search-page")
        .w_full()
        .h_full()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(search_form);

    match session.view_state() {
        SearchViewState::Results => {
            if let Some(vlist) = list_el {
                page = page.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .rounded_md()
                        .bg(theme.bg_panel)
                        .border_1()
                        .border_color(theme.border)
                        .px_2()
                        .child(vlist),
                );
            }
        }
        SearchViewState::Searching => {
            page = page.child(
                div().py_4().child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(SharedString::new_static(t(lang, "search.searching"))),
                ),
            );
        }
        SearchViewState::Error => {
            let err_msg = session.last_error.as_deref().unwrap_or("");
            let on_retry = Rc::clone(&callbacks.on_retry);
            let retry_disabled =
                session.searching || session.last_attempted_query.trim().is_empty();
            page = page.child(
                div()
                    .py_4()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.danger)
                            .child(crate::i18n::t_fmt(
                                lang,
                                "search.failed",
                                &[("message", err_msg)],
                            )),
                    )
                    .child(button(
                        "search-retry-btn",
                        SharedString::new_static(t(lang, "search.retry")),
                        ButtonVariant::Default,
                        retry_disabled,
                        theme,
                        move |_, win, cx| on_retry(win, cx),
                    )),
            );
        }
        SearchViewState::Empty => {
            let mut empty_box = div().py_4().flex().flex_col().items_start().gap_3();
            if session.searched_once && !session.searching {
                empty_box = empty_box.child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(SharedString::new_static(t(lang, "search.empty"))),
                );
            }
            if session.pagination.has_more {
                let load_more_label = if session.searching {
                    SharedString::new_static(t(lang, "search.searching"))
                } else {
                    SharedString::new_static(t(lang, "search.loadMore"))
                };
                let on_more = Rc::clone(&callbacks.on_load_more);
                empty_box = empty_box.child(button(
                    "search-empty-load-more-btn",
                    load_more_label,
                    ButtonVariant::Default,
                    session.searching,
                    theme,
                    move |_, win, cx| on_more(win, cx),
                ));
            }
            page = page.child(empty_box);
        }
        SearchViewState::InitialHint => {
            page = page.child(
                div().py_4().child(
                    div()
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(SharedString::new_static(t(lang, "search.initialHint"))),
                ),
            );
        }
    }

    page
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sr(id: &str, channel_id: Option<&str>) -> SearchResult {
        SearchResult {
            video_id: id.to_string(),
            title: format!("Title {id}"),
            channel_id: channel_id.map(str::to_string),
            uploader_id: None,
            channel_title: channel_id.map(|c| format!("Ch {c}")),
            duration_sec: Some(120),
            view_count: Some(5000),
            thumbnail_url: None,
        }
    }

    /// SP-01: `SearchSessionState` の世代管理が古い検索／追加読み込み応答を破棄し最新世代のみ適用する。
    #[test]
    fn sp_01_search_session_generation_guard() {
        let mut st = SearchSessionState::new();
        assert!(!st.searched_once);
        assert!(st.video_actions.resync_on_change);

        let seq1 = st.begin_request();
        assert!(st.searching);
        let seq2 = st.begin_request();
        assert_ne!(seq1, seq2);

        // 旧世代 seq1 の成功・失敗は無視される
        assert!(!st.apply_initial(
            seq1,
            "old".to_string(),
            SearchPage {
                items: vec![sample_sr("vidOld00001", Some("UC1"))],
                has_more: true,
            },
        ));
        assert!(!st.finish_err(seq1));
        assert!(st.searching);
        assert!(st.pagination.results.is_empty());

        // 最新世代 seq2 のみ適用される
        assert!(st.apply_initial(
            seq2,
            "rust".to_string(),
            SearchPage {
                items: vec![sample_sr("vidNew00001", Some("UC2"))],
                has_more: true,
            },
        ));
        assert!(!st.searching);
        assert!(st.searched_once);
        assert_eq!(st.searched_query, "rust");
        assert_eq!(st.display_row_count(), 2);

        // 追加読み込みでも旧世代は拒否され、最新世代で追記される
        let seq3 = st.begin_request();
        let seq4 = st.begin_request();
        assert!(!st.apply_load_more(
            seq3,
            SearchPage {
                items: vec![sample_sr("vidStale001", Some("UC2"))],
                has_more: false,
            },
            40,
        ));
        assert!(st.apply_load_more(
            seq4,
            SearchPage {
                items: vec![
                    sample_sr("vidNew00001", Some("UC2")),
                    sample_sr("vidNew00002", Some("UC3")),
                ],
                has_more: false,
            },
            40,
        ));
        assert!(!st.searching);
        assert_eq!(st.pagination.results.len(), 2);
        assert!(!st.pagination.has_more);
        assert_eq!(st.display_row_count(), 2);
    }

    /// SP-02: 全表示行がブロックで 0 件になっても `has_more=true` なら継続可能（仮想リスト行数は 0 で空欄側ボタンへ委ねる）。
    #[test]
    fn sp_02_blocked_all_rows_preserves_has_more_and_resets_prefetch_bucket() {
        let mut st = SearchSessionState::new();
        let seq = st.begin_request();
        assert!(st.apply_initial(
            seq,
            "query".to_string(),
            SearchPage {
                items: vec![
                    sample_sr("vidB0000001", Some("UCbad")),
                    sample_sr("vidB0000002", Some("UCbad")),
                ],
                has_more: true,
            },
        ));
        st.prefetch_guard
            .record(0..2, SEARCH_PREFETCH_BUCKET_SIZE, 0..2);
        st.remove_blocked_channel("UCbad");

        assert!(st.pagination.results.is_empty());
        assert!(st.pagination.has_more);
        assert_eq!(st.display_row_count(), 0);
        assert_eq!(st.prefetch_guard, PrefetchGuard::default());
    }

    /// SP-03: 4 帯域の仮想リスト固定行高・境界値・`ActionsPlacement`・両密度での見切れゼロを検証する。
    #[test]
    fn sp_03_virtual_row_height_fits_lg_thumb_and_wrapped_chips() {
        // キューパネル幅減算と狭幅判定の整合
        assert_eq!(search_effective_width(980.0, false), 980.0);
        assert_eq!(search_effective_width(980.0, true), 640.0);
        assert_eq!(search_effective_width(860.0, true), 520.0);
        assert_eq!(search_effective_width(680.0, true), 340.0);
        assert_eq!(search_effective_width(600.0, true), 260.0);
        assert_eq!(search_effective_width(200.0, true), 0.0);

        assert!(!search_is_narrow_layout(600.0, false));
        assert!(search_is_narrow_layout(600.0, true));
        assert!(!search_is_narrow_layout(860.0, true));
        assert!(search_is_narrow_layout(859.9, true));
        assert!(!search_is_narrow_layout(520.0, false));
        assert!(search_is_narrow_layout(519.9, false));

        // 4 帯域の境界値・配置・両密度の固定行高
        let cases = [
            (
                1280.0,
                SearchRowWidthBand::Wide,
                ActionsPlacement::Below,
                112.0,
                94.0,
                1usize,
            ),
            (
                640.0,
                SearchRowWidthBand::Wide,
                ActionsPlacement::Below,
                112.0,
                94.0,
                1,
            ),
            (
                639.9,
                SearchRowWidthBand::Medium,
                ActionsPlacement::Below,
                136.0,
                120.0,
                2,
            ),
            (
                520.0,
                SearchRowWidthBand::Medium,
                ActionsPlacement::Below,
                136.0,
                120.0,
                2,
            ),
            (
                519.9,
                SearchRowWidthBand::Narrow,
                ActionsPlacement::FullWidthBelow,
                166.0,
                134.0,
                2,
            ),
            (
                340.0,
                SearchRowWidthBand::Narrow,
                ActionsPlacement::FullWidthBelow,
                166.0,
                134.0,
                2,
            ),
            (
                339.9,
                SearchRowWidthBand::UltraNarrow,
                ActionsPlacement::FullWidthBelow,
                192.0,
                160.0,
                3,
            ),
            (
                0.0,
                SearchRowWidthBand::UltraNarrow,
                ActionsPlacement::FullWidthBelow,
                192.0,
                160.0,
                3,
            ),
        ];

        for (eff, expected_band, expected_placement, expected_comf, expected_comp, chip_rows) in
            cases
        {
            let band = search_row_width_band(eff);
            assert_eq!(band, expected_band, "eff={eff}");
            assert_eq!(band.actions_placement(), expected_placement, "eff={eff}");
            assert_eq!(
                search_actions_placement(eff),
                expected_placement,
                "eff={eff}"
            );
            assert_eq!(
                search_virtual_row_height(eff, Density::Comfortable),
                expected_comf,
                "eff={eff} comfortable"
            );
            assert_eq!(
                search_virtual_row_height(eff, Density::Compact),
                expected_comp,
                "eff={eff} compact"
            );

            // 見切れゼロ検証: パディング + コンテンツ高さ + 境界線(1px) を下回らないこと
            let chips_h = chip_rows as f32 * 22.0 + (chip_rows.saturating_sub(1)) as f32 * 4.0;
            for density in [Density::Comfortable, Density::Compact] {
                let m = density.metrics();
                let thumb_h = ThumbSize::Lg.height_px(m);
                let sub_h = m.row_sub_margin_top + 16.0 + m.row_sub_margin_bottom;
                let required_h = match expected_placement {
                    ActionsPlacement::Below => {
                        let meta_h = 38.0 + sub_h + chips_h;
                        m.row_pad_y * 2.0 + thumb_h.max(meta_h) + 1.0
                    }
                    ActionsPlacement::FullWidthBelow => {
                        let top_h = thumb_h.max(38.0 + sub_h);
                        m.row_pad_y * 2.0 + top_h + 6.0 + chips_h + 1.0
                    }
                    ActionsPlacement::Side => unreachable!(),
                };
                let row_h = search_virtual_row_height(eff, density);
                assert!(
                    row_h >= required_h,
                    "eff={eff} band={band:?} density={density:?}: row_h={row_h}, required_h={required_h}"
                );
            }
        }
    }

    /// SP-04: 検索・追加読み込み実行中に別経路からブロックされたチャンネルは完了応答に混入しても再表示されない。
    #[test]
    fn sp_04_in_flight_block_prevents_resurrection_on_load_more_and_initial() {
        let mut st = SearchSessionState::new();
        let seq1 = st.begin_initial_request();
        assert!(st.apply_initial(
            seq1,
            "rust".to_string(),
            SearchPage {
                items: vec![
                    sample_sr("vidBad00001", Some("UCbad")),
                    sample_sr("vidGood0001", Some("UCgood")),
                ],
                has_more: true,
            },
        ));

        // 追加読み込み中に UCbad をブロックすると即座に除外され、
        // ブロック前スナップショットを含む load_more 応答が返っても復活しない
        let seq2 = st.begin_request();
        st.remove_blocked_channel("UCbad");
        assert!(st.apply_load_more(
            seq2,
            SearchPage {
                items: vec![
                    sample_sr("vidBad00001", Some("UCbad")),
                    sample_sr("vidGood0001", Some("UCgood")),
                    sample_sr("vidGood0002", Some("UCgood")),
                    sample_sr("vidBad00002", Some("UCbad")),
                ],
                has_more: false,
            },
            40,
        ));
        let ids: Vec<&str> = st
            .pagination
            .results
            .iter()
            .map(|r| r.video_id.as_str())
            .collect();
        assert_eq!(ids, vec!["vidGood0001", "vidGood0002"]);

        // 新規検索が走っている最中にブロックされた場合も、apply_initial 時に除外される
        let seq3 = st.begin_initial_request();
        st.remove_blocked_channel("UCbad2");
        assert!(st.apply_initial(
            seq3,
            "tokio".to_string(),
            SearchPage {
                items: vec![
                    sample_sr("vidBad00003", Some("UCbad2")),
                    sample_sr("vidGood0003", Some("UCgood")),
                ],
                has_more: false,
            },
        ));
        let ids2: Vec<&str> = st
            .pagination
            .results
            .iter()
            .map(|r| r.video_id.as_str())
            .collect();
        assert_eq!(ids2, vec!["vidGood0003"]);
    }

    /// SP-STATE-01: `/search` の 4 状態（初期ヒント・検索中・エラー/再試行・結果/空）が厳密に分離される。
    #[test]
    fn sp_state_01_search_four_states_and_retry_query() {
        let mut st = SearchSessionState::new();
        assert_eq!(st.view_state(), SearchViewState::InitialHint);
        assert!(st.last_error.is_none());
        assert!(st.last_attempted_query.is_empty());

        let seq1 = st.begin_initial_request_for("rust gpui".to_string());
        assert_eq!(st.view_state(), SearchViewState::Searching);
        assert_eq!(st.last_attempted_query, "rust gpui");
        assert!(st.last_error.is_none());

        // 旧世代エラーは無視される
        let seq2 = st.begin_initial_request_for("tokio".to_string());
        assert!(!st.finish_err_with_message(seq1, "stale error"));
        assert_eq!(st.view_state(), SearchViewState::Searching);
        assert!(st.last_error.is_none());

        // 最新世代エラーは Error 状態へ遷移し、試行クエリとエラーメッセージを保持
        assert!(st.finish_err_with_message(seq2, "network down"));
        assert_eq!(st.view_state(), SearchViewState::Error);
        assert_eq!(st.last_error.as_deref(), Some("network down"));
        assert_eq!(st.last_attempted_query, "tokio");

        // 空結果で成功すると Empty へ遷移し、last_error は消去される
        let seq3 = st.begin_initial_request_for("empty".to_string());
        assert!(st.last_error.is_none());
        assert!(st.apply_initial(
            seq3,
            "empty".to_string(),
            SearchPage {
                items: Vec::new(),
                has_more: false,
            },
        ));
        assert_eq!(st.view_state(), SearchViewState::Empty);

        // 件数あり成功は Results へ遷移
        let seq4 = st.begin_initial_request_for("ok".to_string());
        assert!(st.apply_initial(
            seq4,
            "ok".to_string(),
            SearchPage {
                items: vec![sample_sr("vidOk000001", Some("UC1"))],
                has_more: false,
            },
        ));
        assert_eq!(st.view_state(), SearchViewState::Results);
        assert!(st.last_error.is_none());

        // 前回結果が残っている状態で別クエリの新規検索が失敗しても Error 状態と再試行クエリを隠さない
        let seq5 = st.begin_initial_request_for("travel".to_string());
        assert!(st.finish_err_with_message(seq5, "offline"));
        assert_eq!(st.view_state(), SearchViewState::Error);
        assert_eq!(st.last_error.as_deref(), Some("offline"));
        assert_eq!(st.last_attempted_query, "travel");
        // 再試行開始で searching 中は last_error をクリアして再表示を防ぐ
        let _seq6 = st.begin_initial_request_for("travel".to_string());
        assert!(st.last_error.is_none());
        assert_eq!(st.view_state(), SearchViewState::Results);
    }
}
