//! 購読フィード画面 `/feed`（`src/routes/feed/+page.svelte` 準拠）。
//!
//! 左列（購読管理：購読フォーム・カテゴリ追加・購読チャンネル一覧）と
//! 右列（フィルタバー・チャンネル絞り込みチップ・バックフィル・仮想化動画一覧・グループ表示・さらに読み込む）を
//! 独立モジュールとして提供する。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    div, prelude::*, px, AnyElement, App, ClickEvent, Entity, FontWeight, IntoElement,
    ScrollHandle, SharedString, UniformListScrollHandle, Window,
};
use ytb_core::model::{Category, Channel, FeedCursor, FeedFilter, FeedItem, VideoRef};

use crate::components::button::{button, ButtonVariant};
use crate::components::dropdown::{
    dropdown_trigger_button, render_dropdown_overlay, DropdownOption,
};
use crate::components::scrollbar::{
    wrap_scroll_fit, wrap_scroll_flex1, AutoScrollBind, ScrollablePane, ScrollbarSource,
    VerticalScrollbarView,
};
use crate::components::text_input::TextInput;
use crate::components::toggle::toggle;
use crate::components::tooltip::text_tooltip;
use crate::components::video_actions::{
    video_actions_with_uid, VideoActionsCallbacks, VideoActionsProps,
};
use crate::components::video_row::{
    video_row_with_uid, ActionsPlacement, ThumbResolve, ThumbSize, ThumbnailTracker, VideoRowProps,
    VideoRowSlots,
};
use crate::i18n::{t, t_fmt, Language};
use crate::image_cache::ImageCache;
use crate::logic::feed::{
    broadcast_display_of, build_feed_display_rows, can_load_more_feed,
    channel_matches_category_filter, feed_filter_key, fmt_published_date_time, mark_feed_item_read,
    merge_feed_load_more, merge_feed_reload, should_show_empty_load_more, BroadcastBadge,
    BroadcastTimeKind, ChannelCategoryQueue, FeedDisplayRow, FeedKindFilter, FeedLoadMoreParams,
    FeedReloadParams, PrefetchGuard,
};
use crate::logic::video_actions::{video_ref_from_feed, VideoActionState};
use crate::theme::{Density, DensityMetrics, Theme};

/// 左列＋右列の 2 カラムから縦積み 1 カラムへ切り替える幅閾値（`+page.svelte` と同一 760px）。
pub const FEED_NARROW_BREAKPOINT_PX: f32 = 760.0;

/// 右側キューパネル展開時の固定幅（`shell/queue.rs` のパネル幅 340px と一致）。
pub const FEED_QUEUE_PANEL_WIDTH_PX: f32 = 340.0;

/// 2 カラム時の左列（購読管理パネル）の固定幅（px）。
pub const FEED_LEFT_COL_WIDTH_PX: f32 = 340.0;

/// 2 カラム時の左右カラム間ギャップ（`gap_3` = 12px）。
pub const FEED_GRID_GAP_PX: f32 = 12.0;

/// 仮想リストでサムネイル先読みする 1 ウィンドウあたりの上限件数（LRU 上限 256 件より十分小さく保つ）。
pub const FEED_THUMB_PREFETCH_WINDOW: usize = 32;

/// 可視範囲変化でサムネイル先読みを再評価するスクロールバケット幅（行数）。
pub const FEED_PREFETCH_BUCKET_SIZE: usize = 8;

/// ドロップダウン幅（px）。
const FEED_DROPDOWN_WIDTH: f32 = 210.0;

/// キューパネル開閉を考慮した `/feed` の実効コンテンツ幅（px）を返す。
pub fn feed_effective_width(viewport_width: f32, queue_open: bool) -> f32 {
    if queue_open {
        (viewport_width - FEED_QUEUE_PANEL_WIDTH_PX).max(0.0)
    } else {
        viewport_width.max(0.0)
    }
}

/// 実効幅が `FEED_NARROW_BREAKPOINT_PX`（760px）未満のため縦積み 1 カラムへ切り替えるべきか。
pub fn feed_is_narrow_layout(viewport_width: f32, queue_open: bool) -> bool {
    feed_effective_width(viewport_width, queue_open) < FEED_NARROW_BREAKPOINT_PX
}

/// 購読チャンネル行を 2 段積み（上段: チャンネル名、下段: カテゴリ＋購読解除）へ切り替える幅閾値（px）。
///
/// 1 カラム時の外側・パネル余白（計約 `54px`）と英語 `Unsubscribe`・長大カテゴリを差し引いても
/// チャンネル名に十分な幅（約 `100px` 以上）を確保するため、実効幅 `420px` 未満で 2 段構成へ切り替える。
pub const FEED_CHANNEL_ROW_STACK_BREAKPOINT_PX: f32 = 420.0;

/// 購読チャンネル行を 2 段積みで描画すべきか判定する。
pub fn feed_channel_row_is_stacked(viewport_width: f32, queue_open: bool) -> bool {
    feed_effective_width(viewport_width, queue_open) < FEED_CHANNEL_ROW_STACK_BREAKPOINT_PX
}

/// `/feed` 動画リスト領域（2 カラム時は右リストペイン、狭幅 1 カラム時は全幅）の実効幅（px）を返す。
pub fn feed_list_effective_width(viewport_width: f32, queue_open: bool) -> f32 {
    let eff = feed_effective_width(viewport_width, queue_open);
    if eff < FEED_NARROW_BREAKPOINT_PX {
        eff
    } else {
        (eff - FEED_LEFT_COL_WIDTH_PX - FEED_GRID_GAP_PX).max(0.0)
    }
}

/// `/feed` 動画リスト領域の幅帯（4 帯域）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedRowWidthBand {
    /// `pane_w >= 540.0`: `ActionsPlacement::Below`（アクション 1 段想定）。
    Wide,
    /// `440.0 <= pane_w < 540.0`: `ActionsPlacement::Below`（アクション最大 2 段想定）。
    Medium,
    /// `340.0 <= pane_w < 440.0`: `ActionsPlacement::FullWidthBelow`（全幅アクション最大 2 段想定）。
    Narrow,
    /// `pane_w < 340.0`: `ActionsPlacement::FullWidthBelow`（全幅アクション最大 3 段想定）。
    UltraNarrow,
}

impl FeedRowWidthBand {
    /// 幅帯に対応する `VideoRow` のアクション配置を返す。
    pub fn actions_placement(self) -> ActionsPlacement {
        match self {
            Self::Wide | Self::Medium => ActionsPlacement::Below,
            Self::Narrow | Self::UltraNarrow => ActionsPlacement::FullWidthBelow,
        }
    }
}

/// リストペイン実効幅 `pane_w` から `/feed` 動画行の幅帯を決定する。
pub fn feed_row_width_band(pane_w: f32) -> FeedRowWidthBand {
    if pane_w >= 540.0 {
        FeedRowWidthBand::Wide
    } else if pane_w >= 440.0 {
        FeedRowWidthBand::Medium
    } else if pane_w >= 340.0 {
        FeedRowWidthBand::Narrow
    } else {
        FeedRowWidthBand::UltraNarrow
    }
}

/// 仮想リスト 1 行の固定高さ（`uniform_list` 用）。
/// リストペイン実効幅 `pane_w` の 4 帯域と密度に応じて、
/// `ThumbSize::Sm` サムネイル・2 行クランプ済みタイトル・1 行補足行・折り返しアクションチップ群・
/// 下罫線（1px）をクリップせず収める高さを確保する。
pub fn feed_virtual_row_height(pane_w: f32, density: Density) -> f32 {
    match (feed_row_width_band(pane_w), density) {
        (FeedRowWidthBand::Wide, Density::Comfortable) => 110.0,
        (FeedRowWidthBand::Wide, Density::Compact) => 94.0,
        (FeedRowWidthBand::Medium, Density::Comfortable) => 136.0,
        (FeedRowWidthBand::Medium, Density::Compact) => 120.0,
        (FeedRowWidthBand::Narrow, Density::Comfortable) => 142.0,
        (FeedRowWidthBand::Narrow, Density::Compact) => 126.0,
        (FeedRowWidthBand::UltraNarrow, Density::Comfortable) => 168.0,
        (FeedRowWidthBand::UltraNarrow, Density::Compact) => 152.0,
    }
}

/// `/feed` 画面内のドロップダウン識別子。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedDropdownKind {
    SubCategory,
    ChanCatFilter,
    ChannelCategory(String),
    FeedFilterCat,
    FeedFilterKind,
}

/// 現在開いているドロップダウンのアンカー情報。
#[derive(Clone, Debug, PartialEq)]
pub struct FeedDropdownState {
    pub kind: FeedDropdownKind,
    pub anchor_x: f32,
    pub anchor_y: f32,
}

/// 現在の購読チャンネル一覧および左列カテゴリ絞込条件に照らし、
/// 開いている `/feed` 共有ドロップダウンの表示対象が失われたかを判定する。
///
/// - `FeedDropdownKind::ChannelCategory(cid)`: 対象チャンネルが購読解除または
///   `chan_cat_filter` 条件外となって左列から消滅した場合に `true`。
/// - `FeedDropdownKind::ChanCatFilter`: 購読チャンネルが 0 件となり、
///   左列チャンネル一覧パネルごと消滅した場合に `true`。
/// - それ以外の常設ドロップダウン（`SubCategory`・`FeedFilterCat`・`FeedFilterKind`）は
///   常にトリガーが存在するため `false`。
pub fn should_close_feed_dropdown(
    dropdown: Option<&FeedDropdownState>,
    channels: &[Channel],
    chan_cat_filter: Option<i64>,
) -> bool {
    let Some(dd) = dropdown else {
        return false;
    };
    match &dd.kind {
        FeedDropdownKind::ChannelCategory(channel_id) => !channels.iter().any(|c| {
            c.channel_id == *channel_id
                && channel_matches_category_filter(c.category_id, chan_cat_filter)
        }),
        FeedDropdownKind::ChanCatFilter => channels.is_empty(),
        FeedDropdownKind::SubCategory
        | FeedDropdownKind::FeedFilterCat
        | FeedDropdownKind::FeedFilterKind => false,
    }
}

/// 先頭ページ再取得（`apply_reload`）の適用結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedReloadApplyResult {
    /// 旧世代のため破棄した。
    Stale,
    /// 最新世代として反映した（`same_filter` はフィルタ条件が変化していないか）。
    Applied { same_filter: bool },
}

/// メタ再取得後に存在しなくなったカテゴリ ID の選択フィルタを `None` へ正規化する。
/// `filter_cat`・`chan_cat_filter` の `Some(0)`（未分類）は保持し、正の ID のみ `categories` と照合する。
pub fn normalize_feed_category_filters(
    filter_cat: &mut Option<i64>,
    chan_cat_filter: &mut Option<i64>,
    sub_category: &mut Option<i64>,
    categories: &[Category],
) {
    if let Some(id) = *filter_cat {
        if id > 0 && !categories.iter().any(|c| c.id == id) {
            *filter_cat = None;
        }
    }
    if let Some(id) = *chan_cat_filter {
        if id > 0 && !categories.iter().any(|c| c.id == id) {
            *chan_cat_filter = None;
        }
    }
    if let Some(id) = *sub_category {
        if !categories.iter().any(|c| c.id == id) {
            *sub_category = None;
        }
    }
}

/// VOD/アーカイブ行の日時整形キャッシュエントリ（`published_at` と `tz_offset_minutes` キー付き）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct VodTimeCacheEntry {
    tz_offset_minutes: i32,
    published_at: Option<String>,
    /// `"· <formatted>"` を事前結合した表示文字列（空時は `None`）。
    dot_label: Option<SharedString>,
}

fn build_vod_time_cache(published_at: Option<&str>, tz_offset_minutes: i32) -> VodTimeCacheEntry {
    let formatted = fmt_published_date_time(published_at, tz_offset_minutes);
    let dot_label = if formatted.is_empty() {
        None
    } else {
        Some(SharedString::from(format!("· {formatted}")))
    };
    VodTimeCacheEntry {
        tz_offset_minutes,
        published_at: published_at.map(str::to_string),
        dot_label,
    }
}

/// `/feed` 仮想リスト動画行のプリコンピュート ViewModel。
///
/// データロード時に構築し、単調採番 `row_uid: u64` を `("feed-row", row_uid)` /
/// `("va-fav", row_uid)` 等の `ElementId` に採用して毎フレーム文字列確保と
/// リスト変動時のホバー/ツールチップずれを同時に排除する。
#[derive(Clone, Debug)]
pub struct FeedRowDisplay {
    pub row_uid: u64,
    pub video_id: SharedString,
    pub title: SharedString,
    pub channel_id: SharedString,
    pub channel_name: SharedString,
    pub trigger_key: SharedString,
    pub video_ref: Rc<VideoRef>,
    pub item_rc: Rc<FeedItem>,
    /// `Live` / `Upcoming` 行は現在時刻依存のため VOD 事前キャッシュ対象外とし軽量再計算する。
    pub is_live_or_upcoming: bool,
    vod_time_cache: RefCell<Option<VodTimeCacheEntry>>,
}

impl FeedRowDisplay {
    pub fn from_item(row_uid: u64, item: &FeedItem, tz_offset_minutes: Option<i32>) -> Self {
        let is_live_or_upcoming = matches!(
            item.broadcast_state.as_deref(),
            Some("live") | Some("upcoming")
        );
        let vod_time_cache = if !is_live_or_upcoming {
            tz_offset_minutes.map(|tz| build_vod_time_cache(item.published_at.as_deref(), tz))
        } else {
            None
        };
        let channel_name = item.channel_title.as_deref().unwrap_or(&item.channel_id);
        Self {
            row_uid,
            video_id: SharedString::from(item.video_id.clone()),
            title: SharedString::from(item.title.clone()),
            channel_id: SharedString::from(item.channel_id.clone()),
            channel_name: SharedString::from(channel_name.to_string()),
            trigger_key: SharedString::from(format!("feed-{}", item.video_id)),
            video_ref: Rc::new(video_ref_from_feed(item)),
            item_rc: Rc::new(item.clone()),
            is_live_or_upcoming,
            vod_time_cache: RefCell::new(vod_time_cache),
        }
    }

    /// VOD/アーカイブ行向けの事前整形済み `"· YYYY/MM/DD HH:MM"` を返す。
    ///
    /// `published_at` と `tz_offset_minutes` が一致すれば 0-alloc でキャッシュを返し、
    /// `tz_offset_minutes` 変更や `published_at` 変化時のみ再整形して更新する。
    pub fn vod_dot_time(&self, item: &FeedItem, tz_offset_minutes: i32) -> Option<SharedString> {
        debug_assert!(!self.is_live_or_upcoming);
        if let Some(ref entry) = *self.vod_time_cache.borrow() {
            if entry.tz_offset_minutes == tz_offset_minutes
                && entry.published_at.as_deref() == item.published_at.as_deref()
            {
                return entry.dot_label.clone();
            }
        }
        let next = build_vod_time_cache(item.published_at.as_deref(), tz_offset_minutes);
        let res = next.dot_label.clone();
        *self.vod_time_cache.borrow_mut() = Some(next);
        res
    }

    /// タイムゾーン変更時に VOD 日時キャッシュを無効化する。
    pub fn invalidate_vod_time_cache(&self) {
        *self.vod_time_cache.borrow_mut() = None;
    }
}

/// `items` から `FeedRowDisplay` 一覧を構築し、既存 `video_id` の `row_uid` を維持しつつ新規項目へ単調採番する。
fn build_feed_row_displays(
    items: &[FeedItem],
    prev_uids: &HashMap<String, u64>,
    next_row_uid: &mut u64,
    tz_offset_minutes: Option<i32>,
) -> (Vec<FeedRowDisplay>, HashMap<String, u64>) {
    let mut next_uid_map = HashMap::with_capacity(items.len());
    let mut displays = Vec::with_capacity(items.len());
    for item in items {
        let row_uid = if let Some(&existing) = prev_uids.get(&item.video_id) {
            existing
        } else {
            let uid = *next_row_uid;
            *next_row_uid = next_row_uid.wrapping_add(1).max(1);
            uid
        };
        next_uid_map.insert(item.video_id.clone(), row_uid);
        displays.push(FeedRowDisplay::from_item(row_uid, item, tz_offset_minutes));
    }
    (displays, next_uid_map)
}

/// `chan_cat_filter` に一致する `channels` のインデックス列を `out` へ再構築する。
fn fill_visible_channel_indices(
    channels: &[Channel],
    chan_cat_filter: Option<i64>,
    out: &mut Vec<usize>,
) {
    out.clear();
    for (idx, ch) in channels.iter().enumerate() {
        if channel_matches_category_filter(ch.category_id, chan_cat_filter) {
            out.push(idx);
        }
    }
}

/// 購読チャンネル一覧行のプリコンピュート ViewModel（毎フレームの `Rc::new(ch.clone())` を廃止）。
#[derive(Clone, Debug)]
pub struct FeedChannelDisplay {
    pub row_uid: u64,
    pub channel: Rc<Channel>,
    pub title: SharedString,
    pub dd_kind: FeedDropdownKind,
}

/// `/feed` 画面の状態一式。
pub struct FeedPageState {
    pub items: Vec<FeedItem>,
    pub channels: Vec<Channel>,
    pub categories: Vec<Category>,
    pub sub_input: Entity<TextInput>,
    pub sub_category: Option<i64>,
    pub new_cat_input: Entity<TextInput>,
    pub unread_only: bool,
    /// `None` = すべて / `Some(0)` = 未分類 / `Some(id)` = カテゴリ ID。
    pub filter_cat: Option<i64>,
    pub filter_kind: FeedKindFilter,
    /// 登録チャンネル一覧の表示用カテゴリ絞込（`None` = すべて / `Some(0)` = 未分類 / `Some(id)`）。
    pub chan_cat_filter: Option<i64>,
    pub group_by_channel: bool,
    pub filter_channel: Option<Channel>,
    pub backfilling: bool,
    pub subscribe_busy: bool,
    pub create_cat_busy: bool,
    pub mark_all_read_busy: bool,
    pub unsubscribe_in_flight: HashSet<String>,
    pub mark_read_in_flight: HashSet<String>,
    pub channel_category_queue: ChannelCategoryQueue,
    pub feed_cursor: Option<FeedCursor>,
    pub feed_has_more: bool,
    pub gap_boundary: Option<FeedCursor>,
    pub deep_cursor: Option<FeedCursor>,
    pub deep_has_more: bool,
    pub loading_more: bool,
    /// 先頭ページの再取得（フィルタ切替・イベント再同期等）が進行中か。
    pub reloading: bool,
    /// フィルタ切替・再取得の完了順逆転を防ぐ単調増加世代。
    pub load_seq: u64,
    /// チャンネル・カテゴリ一覧の再取得競合を防ぐ単調増加世代。
    pub meta_seq: u64,
    pub items_filter_key: String,
    /// 初回データ読込を実行済みか。
    pub initialized: bool,
    /// 行アクション（お気に入り・プレイリスト・あとで見る）の状態。
    pub video_actions: VideoActionState,
    /// 通常・グループ両モード共用の仮想リスト表示行キャッシュ。
    pub display_rows: Vec<FeedDisplayRow>,
    /// `items` と 1:1 対応するプリコンピュート行 ViewModel キャッシュ。
    pub row_displays: Vec<FeedRowDisplay>,
    /// `display_rows` / `items` 変化ごとに単調増加する世代（`ProtectedThumbScope` 先行ガード用）。
    pub display_generation: u64,
    /// 動画行 `ElementId` 用の単調増加採番カウンタ。
    next_row_uid: u64,
    /// `video_id -> row_uid` の安定対応表（リスト先頭増減時も既存行の `row_uid` を維持）。
    row_uid_by_video_id: HashMap<String, u64>,
    /// VOD 日時キャッシュ構築済みのタイムゾーンオフセット（変更時に一括無効化）。
    cached_tz_offset_minutes: Option<i32>,
    /// `channels` と 1:1 対応するプリコンピュートチャンネル行キャッシュ。
    pub channel_displays: Vec<FeedChannelDisplay>,
    /// チャンネル行用の単調増加採番カウンタ。
    next_channel_uid: u64,
    /// `channel_id -> row_uid` の安定対応表。
    channel_uid_by_id: HashMap<String, u64>,
    /// `filter_channels_by_category` 結果のインデックスキャッシュ。
    visible_channel_indices: Vec<usize>,
    /// 仮想リスト用スクロールハンドル（通常・グループ両モード共用）。
    pub list_scroll_handle: UniformListScrollHandle,
    /// 仮想リスト用スクロールバー状態。
    pub list_scrollbar: Entity<VerticalScrollbarView>,
    /// 仮想リスト用スクロールペイン。
    pub list_pane: Entity<ScrollablePane>,
    /// 購読チャンネル一覧用スクロールハンドル。
    pub channels_scroll_handle: ScrollHandle,
    /// 購読チャンネル一覧用スクロールバー状態。
    pub channels_scrollbar: Entity<VerticalScrollbarView>,
    /// 購読チャンネル一覧用スクロールペイン。
    pub channels_pane: Entity<ScrollablePane>,
    /// サムネイル先読み済みの直近スクロールバケットおよび被覆範囲ガード（毎フレーム再取得防止）。
    pub prefetch_guard: PrefetchGuard,
    /// 開いているドロップダウン状態。
    pub dropdown: Option<FeedDropdownState>,
}

impl FeedPageState {
    pub fn new(
        sub_input: Entity<TextInput>,
        new_cat_input: Entity<TextInput>,
        cx: &mut App,
    ) -> Self {
        Self {
            items: Vec::new(),
            channels: Vec::new(),
            categories: Vec::new(),
            sub_input,
            sub_category: None,
            new_cat_input,
            unread_only: true,
            filter_cat: None,
            filter_kind: FeedKindFilter::All,
            chan_cat_filter: None,
            group_by_channel: false,
            filter_channel: None,
            backfilling: false,
            subscribe_busy: false,
            create_cat_busy: false,
            mark_all_read_busy: false,
            unsubscribe_in_flight: HashSet::new(),
            mark_read_in_flight: HashSet::new(),
            channel_category_queue: ChannelCategoryQueue::new(),
            feed_cursor: None,
            feed_has_more: false,
            gap_boundary: None,
            deep_cursor: None,
            deep_has_more: false,
            loading_more: false,
            reloading: false,
            load_seq: 0,
            meta_seq: 0,
            items_filter_key: String::new(),
            initialized: false,
            video_actions: VideoActionState::new(true),
            display_rows: Vec::new(),
            row_displays: Vec::new(),
            display_generation: 0,
            next_row_uid: 1,
            row_uid_by_video_id: HashMap::new(),
            cached_tz_offset_minutes: None,
            channel_displays: Vec::new(),
            next_channel_uid: 1,
            channel_uid_by_id: HashMap::new(),
            visible_channel_indices: Vec::new(),
            list_scroll_handle: UniformListScrollHandle::new(),
            list_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            list_pane: cx.new(|_| ScrollablePane::new()),
            channels_scroll_handle: ScrollHandle::new(),
            channels_scrollbar: cx.new(|_| VerticalScrollbarView::new()),
            channels_pane: cx.new(|_| ScrollablePane::new()),
            prefetch_guard: PrefetchGuard::default(),
            dropdown: None,
        }
    }

    /// 現在のフィルタ条件から `FeedFilter` を組み立てる。
    pub fn build_filter(&self, cursor: Option<FeedCursor>) -> FeedFilter {
        FeedFilter {
            unread_only: self.unread_only,
            category_id: self.filter_cat,
            days: None,
            kind: self.filter_kind.as_api_str().map(str::to_string),
            cursor,
            channel_id: self.filter_channel.as_ref().map(|c| c.channel_id.clone()),
        }
    }

    /// 現在のフィルタキーを返す。
    pub fn current_filter_key(&self) -> String {
        feed_filter_key(
            self.unread_only,
            self.filter_cat,
            self.filter_kind,
            self.filter_channel.as_ref().map(|c| c.channel_id.as_str()),
        )
    }

    /// 仮想リスト用の表示行配列とプリコンピュート ViewModel 群を現在の状態から再構築する。
    pub fn rebuild_display_rows(&mut self) {
        self.display_rows =
            build_feed_display_rows(&self.items, self.group_by_channel, self.feed_has_more);
        let (displays, next_uid_map) = build_feed_row_displays(
            &self.items,
            &self.row_uid_by_video_id,
            &mut self.next_row_uid,
            self.cached_tz_offset_minutes,
        );
        self.row_uid_by_video_id = next_uid_map;
        self.row_displays = displays;
        self.display_generation = self.display_generation.wrapping_add(1);
    }

    /// タイムゾーンオフセットを同期し、変化時は全行の VOD 日時キャッシュを無効化する。
    pub fn sync_tz_offset_minutes(&mut self, tz_offset_minutes: i32) {
        if self.cached_tz_offset_minutes == Some(tz_offset_minutes) {
            return;
        }
        self.cached_tz_offset_minutes = Some(tz_offset_minutes);
        for disp in &self.row_displays {
            disp.invalidate_vod_time_cache();
        }
    }

    /// 購読チャンネル一覧のプリコンピュート表示キャッシュと可視インデックスキャッシュを再構築する。
    pub fn rebuild_channel_cache(&mut self) {
        let mut next_uid_map = HashMap::with_capacity(self.channels.len());
        let mut displays = Vec::with_capacity(self.channels.len());
        for ch in &self.channels {
            let row_uid = if let Some(&existing) = self.channel_uid_by_id.get(&ch.channel_id) {
                existing
            } else {
                let uid = self.next_channel_uid;
                self.next_channel_uid = self.next_channel_uid.wrapping_add(1).max(1);
                uid
            };
            next_uid_map.insert(ch.channel_id.clone(), row_uid);
            displays.push(FeedChannelDisplay {
                row_uid,
                channel: Rc::new(ch.clone()),
                title: SharedString::from(ch.title.clone()),
                dd_kind: FeedDropdownKind::ChannelCategory(ch.channel_id.clone()),
            });
        }
        self.channel_uid_by_id = next_uid_map;
        self.channel_displays = displays;
        self.rebuild_visible_channel_indices();
    }

    /// `chan_cat_filter` に一致する `channels` のインデックス一覧を再構築する。
    pub fn rebuild_visible_channel_indices(&mut self) {
        fill_visible_channel_indices(
            &self.channels,
            self.chan_cat_filter,
            &mut self.visible_channel_indices,
        );
    }

    /// キャッシュ済みの可視チャンネルインデックス一覧を返す（毎フレーム 0-alloc）。
    pub fn visible_channel_indices(&self) -> &[usize] {
        &self.visible_channel_indices
    }

    /// 購読チャンネル表示用カテゴリ絞込を更新し、可視インデックスキャッシュを即時同期する。
    pub fn set_chan_cat_filter(&mut self, cat: Option<i64>) {
        if self.chan_cat_filter == cat {
            return;
        }
        self.chan_cat_filter = cat;
        self.rebuild_visible_channel_indices();
    }

    /// 指定チャンネルのローカルカテゴリを更新し、共有キャッシュ・可視インデックスを同期する。
    pub fn set_channel_category_local(&mut self, channel_id: &str, category_id: Option<i64>) {
        if let Some((idx, ch)) = self
            .channels
            .iter_mut()
            .enumerate()
            .find(|(_, c)| c.channel_id == channel_id)
        {
            ch.category_id = category_id;
            if let Some(disp) = self.channel_displays.get_mut(idx) {
                disp.channel = Rc::new(ch.clone());
            }
            self.rebuild_visible_channel_indices();
        }
    }

    /// 先頭ページ再取得を開始し、新世代 `(seq, filter, filter_key)` を返す。
    pub fn begin_reload(&mut self) -> (u64, FeedFilter, String) {
        self.load_seq = self.load_seq.wrapping_add(1);
        self.reloading = true;
        self.loading_more = false;
        (
            self.load_seq,
            self.build_filter(None),
            self.current_filter_key(),
        )
    }

    /// 次ページ追記（「さらに読み込む」）を発火してよい状態か。
    /// 先頭再取得中やフィルタ条件と表示中一覧の不一致時は誤カーソル送信を防ぐため `false`。
    pub fn can_load_more(&self) -> bool {
        can_load_more_feed(
            self.feed_cursor.is_some(),
            self.loading_more,
            self.reloading,
            &self.current_filter_key(),
            &self.items_filter_key,
        )
    }

    /// 先頭ページ再取得の失敗完了を処理する。最新世代なら `reloading` を解除し `true` を返す。
    pub fn finish_reload_err(&mut self, seq: u64) -> bool {
        if seq != self.load_seq {
            return false;
        }
        self.reloading = false;
        true
    }

    /// チャンネル・カテゴリメタの世代を進めて返す。
    pub fn bump_meta_seq(&mut self) -> u64 {
        self.meta_seq = self.meta_seq.wrapping_add(1);
        self.meta_seq
    }

    /// チャンネル・カテゴリ一覧の再取得結果を反映する。旧世代なら破棄して `false`。
    pub fn apply_meta(
        &mut self,
        seq: u64,
        channels: Vec<Channel>,
        categories: Vec<Category>,
    ) -> bool {
        if seq != self.meta_seq {
            return false;
        }
        if let Some(fc) = &self.filter_channel {
            if let Some(updated) = channels.iter().find(|c| c.channel_id == fc.channel_id) {
                self.filter_channel = Some(updated.clone());
            } else {
                self.filter_channel = None;
            }
        }
        normalize_feed_category_filters(
            &mut self.filter_cat,
            &mut self.chan_cat_filter,
            &mut self.sub_category,
            &categories,
        );
        self.channels = channels;
        self.categories = categories;
        self.rebuild_channel_cache();
        true
    }

    /// 先頭ページ再取得の結果を反映する。旧世代なら破棄して `FeedReloadApplyResult::Stale` を返す。
    pub fn apply_reload(
        &mut self,
        seq: u64,
        filter_key: String,
        res: Vec<FeedItem>,
    ) -> FeedReloadApplyResult {
        if seq != self.load_seq {
            return FeedReloadApplyResult::Stale;
        }
        self.reloading = false;
        let same_filter = filter_key == self.items_filter_key;
        let merged = merge_feed_reload(FeedReloadParams {
            res,
            prev_items: &self.items,
            same_filter,
            prev_feed_cursor: self.feed_cursor.clone(),
            prev_feed_has_more: self.feed_has_more,
            prev_gap_boundary: self.gap_boundary.clone(),
            prev_deep_cursor: self.deep_cursor.clone(),
            prev_deep_has_more: self.deep_has_more,
            page_size: None,
        });
        self.items = merged.items;
        self.feed_cursor = merged.feed_cursor;
        self.feed_has_more = merged.feed_has_more;
        self.gap_boundary = merged.gap_boundary;
        self.deep_cursor = merged.deep_cursor;
        self.deep_has_more = merged.deep_has_more;
        self.items_filter_key = filter_key;
        self.prefetch_guard.clear();
        self.rebuild_display_rows();
        if !same_filter {
            self.list_scroll_handle = UniformListScrollHandle::new();
        }
        FeedReloadApplyResult::Applied { same_filter }
    }

    /// 次ページ追記（「さらに読み込む」）の結果を反映する。旧世代なら破棄して `false` を返す。
    pub fn apply_load_more(&mut self, seq: u64, res: Vec<FeedItem>) -> bool {
        if seq != self.load_seq {
            return false;
        }
        let merged = merge_feed_load_more(FeedLoadMoreParams {
            res,
            prev_items: &self.items,
            prev_feed_cursor: self.feed_cursor.clone(),
            gap_boundary: self.gap_boundary.clone(),
            deep_cursor: self.deep_cursor.clone(),
            deep_has_more: self.deep_has_more,
            page_size: None,
        });
        self.items = merged.items;
        self.feed_cursor = merged.feed_cursor;
        self.feed_has_more = merged.feed_has_more;
        self.gap_boundary = merged.gap_boundary;
        self.deep_cursor = merged.deep_cursor;
        self.deep_has_more = merged.deep_has_more;
        self.rebuild_display_rows();
        true
    }

    /// 指定動画を一覧上で既読化する（未読のみ表示中は除去）。
    pub fn mark_item_read_local(&mut self, video_id: &str) {
        self.items = mark_feed_item_read(&self.items, video_id, self.unread_only);
        self.rebuild_display_rows();
    }

    /// チャンネルブロック成功時に該当チャンネルの項目を一覧から即時除外する。
    pub fn remove_channel_items(&mut self, channel_id: &str) {
        self.items.retain(|x| x.channel_id != channel_id);
        self.rebuild_display_rows();
    }

    /// チャンネル別グループ表示トグルを切り替える。
    pub fn toggle_group_by_channel(&mut self) {
        self.group_by_channel = !self.group_by_channel;
        self.dropdown = None;
        self.prefetch_guard.clear();
        self.list_scroll_handle = UniformListScrollHandle::new();
        self.rebuild_display_rows();
    }

    /// チャンネル購読解除後にチャンネル一覧・絞り込み状態・一覧内キャッシュ項目を更新する。
    pub fn remove_unsubscribed_channel(&mut self, channel_id: &str) {
        self.channels.retain(|c| c.channel_id != channel_id);
        self.rebuild_channel_cache();
        if self
            .filter_channel
            .as_ref()
            .is_some_and(|c| c.channel_id == channel_id)
        {
            self.filter_channel = None;
        }
        self.remove_channel_items(channel_id);
    }

    /// チャンネル別フィードへ切り替える（カテゴリ解除＋未読のみ解除）。
    pub fn select_channel_feed(&mut self, ch: Channel) {
        self.filter_channel = Some(ch);
        self.filter_cat = None;
        self.unread_only = false;
        self.dropdown = None;
    }

    /// チャンネル絞り込みを解除する。
    pub fn clear_channel_feed(&mut self) {
        self.filter_channel = None;
        self.dropdown = None;
    }

    /// ドロップダウンを開閉する。同一種別が既に開いていれば閉じる。
    pub fn toggle_dropdown(
        &mut self,
        kind: FeedDropdownKind,
        anchor_x: f32,
        anchor_y: f32,
    ) -> bool {
        if self.dropdown.as_ref().is_some_and(|d| d.kind == kind) {
            self.dropdown = None;
            return false;
        }
        self.dropdown = Some(FeedDropdownState {
            kind,
            anchor_x,
            anchor_y,
        });
        true
    }

    /// ドロップダウンを閉じる。閉じた場合 `true`。
    pub fn close_dropdown(&mut self) -> bool {
        self.dropdown.take().is_some()
    }

    /// 現在の表示順（通常・グループ両モード共通の `display_rows` 順）で
    /// 動画行の `(display_row_index, FeedItem)` を返す（一覧ショートカット・スクロール追従用）。
    pub fn display_order_items(&self) -> Vec<(usize, FeedItem)> {
        self.display_rows
            .iter()
            .enumerate()
            .filter_map(|(display_idx, row)| match row {
                FeedDisplayRow::Item { item_index } => self
                    .items
                    .get(*item_index)
                    .map(|it| (display_idx, it.clone())),
                FeedDisplayRow::ChannelHeader { .. } | FeedDisplayRow::LoadMore => None,
            })
            .collect()
    }

    /// テーマ・言語変更を `/feed` 内の入力欄へ反映する。
    pub fn sync_theme_and_lang(&self, theme: Theme, lang: Language, cx: &mut App) {
        let sub_ph = SharedString::new_static(t(lang, "feed.subscribe.placeholder"));
        let cat_ph = SharedString::new_static(t(lang, "feed.category.placeholder"));
        self.sub_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(sub_ph, cx);
        });
        self.new_cat_input.update(cx, |inp, cx| {
            inp.set_theme(theme, cx);
            inp.set_placeholder(cat_ph, cx);
        });
    }

    /// テーマ変更のみを入力欄へ反映する。
    pub fn sync_theme(&self, theme: Theme, cx: &mut App) {
        self.sub_input
            .update(cx, |inp, cx| inp.set_theme(theme, cx));
        self.new_cat_input
            .update(cx, |inp, cx| inp.set_theme(theme, cx));
    }

    /// M6 計測用に表示済みフィード一覧をクリアして再読込可能な状態へ戻す。
    pub fn reset_for_m6_run(&mut self) {
        self.items.clear();
        self.display_rows.clear();
        self.row_displays.clear();
        self.row_uid_by_video_id.clear();
        self.display_generation = self.display_generation.wrapping_add(1);
        self.feed_cursor = None;
        self.feed_has_more = false;
        self.gap_boundary = None;
        self.deep_cursor = None;
        self.deep_has_more = false;
        self.reloading = false;
        self.loading_more = false;
        self.items_filter_key.clear();
        self.prefetch_guard.clear();
        self.list_scroll_handle = UniformListScrollHandle::new();
    }

    /// `data_import` 後の全再同期向けに選択フィルタ・一覧・カーソルを初期化する。
    pub fn reset_for_import(&mut self) {
        self.filter_cat = None;
        self.chan_cat_filter = None;
        self.rebuild_visible_channel_indices();
        self.sub_category = None;
        self.filter_channel = None;
        self.dropdown = None;
        self.reset_for_m6_run();
    }
}

pub type FeedClickCb = Rc<dyn Fn(&mut Window, &mut App) + 'static>;
pub type FeedDropdownToggleCb =
    Rc<dyn Fn(FeedDropdownKind, f32, f32, &mut Window, &mut App) + 'static>;
pub type FeedChannelCb = Rc<dyn Fn(Channel, &mut Window, &mut App) + 'static>;
pub type FeedPlayCb = Rc<dyn Fn(FeedItem, &mut Window, &mut App) + 'static>;
pub type FeedMarkReadCb = Rc<dyn Fn(String, &mut Window, &mut App) + 'static>;
pub type FeedBlockCb = Rc<dyn Fn(String, String, &mut Window, &mut App) + 'static>;
pub type FeedVideoToggleCb = Rc<dyn Fn(VideoRef, bool, &mut Window, &mut App) + 'static>;
pub type FeedVideoActionCb = Rc<dyn Fn(VideoRef, &mut Window, &mut App) + 'static>;
pub type FeedPlaylistMenuCb =
    Rc<dyn Fn(String, VideoRef, f32, f32, &mut Window, &mut App) + 'static>;
pub type FeedContextMenuCb = Rc<dyn Fn(VideoRef, f32, f32, &mut Window, &mut App) + 'static>;

/// 動画行ごとのコールバック群（仮想リスト・グループ一覧で共用）。
#[derive(Clone)]
pub struct FeedRowCallbacks {
    pub on_play: FeedPlayCb,
    pub on_mark_read: FeedMarkReadCb,
    pub on_block: FeedBlockCb,
    pub on_toggle_fav: FeedVideoToggleCb,
    pub on_toggle_playlist_menu: FeedPlaylistMenuCb,
    pub on_open_context_menu: FeedContextMenuCb,
    pub on_toggle_watch_later: FeedVideoToggleCb,
    pub on_queue_add: FeedVideoActionCb,
    pub on_queue_play_next: FeedVideoActionCb,
    pub on_toggle_live_wait: FeedVideoToggleCb,
}

/// `/feed` 画面全体の操作コールバック群。
pub struct FeedPageCallbacks {
    pub on_subscribe: FeedClickCb,
    pub on_create_category: FeedClickCb,
    pub on_toggle_dropdown: FeedDropdownToggleCb,
    pub on_select_channel_feed: FeedChannelCb,
    pub on_unsubscribe: FeedChannelCb,
    pub on_toggle_unread_only: FeedClickCb,
    pub on_toggle_group_by_channel: FeedClickCb,
    pub on_refresh_now: FeedClickCb,
    pub on_mark_all_read: FeedClickCb,
    pub on_backfill: FeedClickCb,
    pub on_clear_channel_feed: FeedClickCb,
    pub on_load_more: FeedClickCb,
    pub channels_autoscroll: Option<AutoScrollBind>,
}

pub type FeedCatSelectCb = Rc<dyn Fn(Option<i64>, &mut Window, &mut App) + 'static>;
pub type FeedChannelCatSelectCb = Rc<dyn Fn(String, Option<i64>, &mut Window, &mut App) + 'static>;
pub type FeedKindSelectCb = Rc<dyn Fn(FeedKindFilter, &mut Window, &mut App) + 'static>;

/// ドロップダウン選択時のコールバック群。
pub struct FeedDropdownCallbacks {
    pub on_select_sub_category: FeedCatSelectCb,
    pub on_select_chan_cat_filter: FeedCatSelectCb,
    pub on_select_channel_category: FeedChannelCatSelectCb,
    pub on_select_feed_filter_cat: FeedCatSelectCb,
    pub on_select_feed_filter_kind: FeedKindSelectCb,
}

/// 動画行描画に必要な共有読み取りコンテキスト。
pub struct FeedRowRenderCtx<'a> {
    pub state: &'a FeedPageState,
    pub image_cache: &'a ImageCache,
    pub thumbs: &'a ThumbnailTracker,
    pub waiting_ids: &'a HashSet<String>,
    pub block_in_flight: &'a HashSet<String>,
    pub active_menu_trigger_key: Option<&'a str>,
    pub selected_video_id: Option<&'a str>,
    pub tz_offset_minutes: i32,
    pub now_ms: i64,
    pub metrics: DensityMetrics,
    pub theme: Theme,
    pub lang: Language,
}

/// 指定チャンネルのブロック処理が飛行中か（`feed-block` チップを無効化すべきか）を判定する。
fn feed_block_disabled(block_in_flight: &HashSet<String>, channel_id: &str) -> bool {
    block_in_flight.contains(channel_id)
}

/// 現在時刻（UTC epoch ms）を返す。
pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// カテゴリ選択肢の表示ラベルを解決する。
fn category_label(
    cat_id: Option<i64>,
    include_all_option: bool,
    categories: &[Category],
    lang: Language,
) -> SharedString {
    match cat_id {
        None => {
            if include_all_option {
                SharedString::new_static(t(lang, "feed.filters.all"))
            } else {
                SharedString::new_static(t(lang, "feed.category.none"))
            }
        }
        Some(0) if include_all_option => SharedString::new_static(t(lang, "feed.category.none")),
        Some(id) => categories
            .iter()
            .find(|c| c.id == id)
            .map(|c| SharedString::from(c.name.clone()))
            .unwrap_or_else(|| SharedString::new_static(t(lang, "feed.category.none"))),
    }
}

/// 共通ドロップダウントリガーへ `/feed` の種別をバインドする薄いアダプタ。
fn feed_dropdown_trigger(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    open: bool,
    max_label_width: Option<f32>,
    theme: Theme,
    kind: FeedDropdownKind,
    on_toggle: FeedDropdownToggleCb,
) -> impl IntoElement {
    dropdown_trigger_button(
        id,
        label,
        open,
        max_label_width,
        theme,
        move |x, y, win, cx| {
            on_toggle(kind.clone(), x, y, win, cx);
        },
    )
}

/// `video_actions` と同じ高さ（22px）に揃えたフィード行専用コンパクトボタン。
fn feed_action_chip(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    danger: bool,
    disabled: bool,
    theme: Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (bg, border, fg) = if danger {
        (theme.bg_button, theme.danger_border, theme.danger)
    } else {
        (theme.bg_button, theme.border_row, theme.fg)
    };
    let mut chip = div()
        .id(id)
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_xs()
        .line_height(px(16.0))
        .text_color(fg)
        .child(label);
    if disabled {
        chip = chip.opacity(0.45);
    } else {
        chip = chip
            .hover(move |s| {
                if danger {
                    s.bg(theme.bg_hover)
                } else {
                    s.bg(theme.bg_hover).text_color(theme.warn_soft)
                }
            })
            .active(move |s| s.bg(theme.bg_active))
            .on_click(on_click);
    }
    chip
}

/// フィード動画行 1 件を描画する（仮想リスト・グループモード共用）。
pub fn render_feed_row(
    item: &FeedItem,
    display: &FeedRowDisplay,
    ctx: &FeedRowRenderCtx<'_>,
    callbacks: &FeedRowCallbacks,
    actions_placement: ActionsPlacement,
    fixed_height: Option<f32>,
) -> AnyElement {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let row_uid = display.row_uid;
    let vid: &str = display.video_id.as_ref();
    let faved = ctx.state.video_actions.is_faved(vid);
    let watch_later = ctx.state.video_actions.is_watch_later(vid);
    let waiting = ctx.waiting_ids.contains(vid);
    let menu_open_here = ctx.active_menu_trigger_key == Some(display.trigger_key.as_ref());
    let selected = ctx.selected_video_id == Some(vid);

    let thumb = match ctx
        .thumbs
        .resolve(ctx.image_cache, vid, item.thumbnail_url.as_deref())
    {
        ThumbResolve::Ready(img) => Some(img),
        _ => None,
    };

    // 放送バッジ・チャンネル名・時刻表示（VOD/アーカイブは事前キャッシュ、Live/Upcoming のみ軽量再計算）
    let mut sub_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_nowrap()
        .overflow_hidden()
        .gap_1p5()
        .text_xs()
        .line_height(px(16.0))
        .text_color(theme.fg_muted);

    if display.is_live_or_upcoming {
        let disp = broadcast_display_of(item, ctx.now_ms, ctx.tz_offset_minutes);
        if let Some(badge) = disp.badge {
            let (badge_bg, badge_fg, badge_text) = match badge {
                BroadcastBadge::Live => (
                    theme.live_badge_bg,
                    theme.live_badge_fg,
                    SharedString::new_static(t(lang, "feed.badge.live")),
                ),
                BroadcastBadge::Upcoming => (
                    theme.warn,
                    theme.on_warn,
                    SharedString::new_static(t(lang, "feed.badge.upcoming")),
                ),
            };
            sub_row = sub_row.child(
                div()
                    .flex_shrink_0()
                    .px_1p5()
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(badge_bg)
                    .text_color(badge_fg)
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .line_height(px(14.0))
                    .child(badge_text),
            );
        }

        sub_row = sub_row.child(
            div()
                .min_w_0()
                .truncate()
                .child(display.channel_name.clone()),
        );

        let time_text: Option<std::borrow::Cow<'static, str>> = match disp.time_kind {
            BroadcastTimeKind::Started => Some(std::borrow::Cow::Owned(t_fmt(
                lang,
                "feed.broadcast.startedAt",
                &[("time", &disp.formatted_time)],
            ))),
            BroadcastTimeKind::Scheduled => Some(std::borrow::Cow::Owned(t_fmt(
                lang,
                "feed.broadcast.scheduledAt",
                &[("time", &disp.formatted_time)],
            ))),
            BroadcastTimeKind::ScheduledUnknown => Some(std::borrow::Cow::Borrowed(t(
                lang,
                "feed.broadcast.scheduledUnknown",
            ))),
            BroadcastTimeKind::Published => Some(std::borrow::Cow::Owned(disp.formatted_time)),
            BroadcastTimeKind::None => None,
        };
        if let Some(ts) = time_text {
            sub_row = sub_row.child(div().flex_shrink_0().child(format!("· {ts}")));
        }
    } else {
        sub_row = sub_row.child(
            div()
                .min_w_0()
                .truncate()
                .child(display.channel_name.clone()),
        );
        if let Some(dot_ts) = display.vod_dot_time(item, ctx.tz_offset_minutes) {
            sub_row = sub_row.child(div().flex_shrink_0().child(dot_ts));
        }
    }

    // アクション行: 個別既読（未読のみ）＋ブロック＋VideoActions（livewait = true）
    let mut actions_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1();

    if !item.is_read {
        let read_disabled = ctx.state.mark_read_in_flight.contains(vid);
        let on_read = Rc::clone(&callbacks.on_mark_read);
        let vid_read = display.video_id.clone();
        actions_row = actions_row.child(feed_action_chip(
            ("feed-read", row_uid),
            t(lang, "feed.items.markRead"),
            false,
            read_disabled,
            theme,
            move |_, win, cx| on_read(vid_read.to_string(), win, cx),
        ));
    }

    let on_block = Rc::clone(&callbacks.on_block);
    let block_ch_id = display.channel_id.clone();
    let block_ch_title = display.channel_name.clone();
    let block_disabled = feed_block_disabled(ctx.block_in_flight, &display.channel_id);
    actions_row = actions_row.child(feed_action_chip(
        ("feed-block", row_uid),
        t(lang, "search.block"),
        true,
        block_disabled,
        theme,
        move |_, win, cx| on_block(block_ch_id.to_string(), block_ch_title.to_string(), win, cx),
    ));

    let on_fav = Rc::clone(&callbacks.on_toggle_fav);
    let vref_fav = Rc::clone(&display.video_ref);
    let on_pl = Rc::clone(&callbacks.on_toggle_playlist_menu);
    let vref_pl = Rc::clone(&display.video_ref);
    let tk_pl = display.trigger_key.clone();
    let on_wl = Rc::clone(&callbacks.on_toggle_watch_later);
    let vref_wl = Rc::clone(&display.video_ref);
    let on_qadd = Rc::clone(&callbacks.on_queue_add);
    let vref_qadd = Rc::clone(&display.video_ref);
    let on_qnext = Rc::clone(&callbacks.on_queue_play_next);
    let vref_qnext = Rc::clone(&display.video_ref);
    let on_lw = Rc::clone(&callbacks.on_toggle_live_wait);
    let vref_lw = Rc::clone(&display.video_ref);

    actions_row = actions_row.child(video_actions_with_uid(
        VideoActionsProps {
            id_prefix: SharedString::new_static(""),
            faved,
            watch_later,
            livewait: true,
            waiting,
            menu_open_here,
            theme,
            lang,
        },
        Some(row_uid),
        VideoActionsCallbacks {
            on_toggle_fav: Box::new(move |_, win, cx| on_fav((*vref_fav).clone(), faved, win, cx)),
            on_toggle_playlist_menu: Box::new(move |x, y, win, cx| {
                on_pl(tk_pl.to_string(), (*vref_pl).clone(), x, y, win, cx);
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

    let on_play = Rc::clone(&callbacks.on_play);
    let play_item = Rc::clone(&display.item_rc);
    let on_ctx = Rc::clone(&callbacks.on_open_context_menu);
    let vref_ctx = Rc::clone(&display.video_ref);

    let row = video_row_with_uid(
        VideoRowProps {
            id: ("feed-row", row_uid).into(),
            title: display.title.clone(),
            thumb,
            thumb_size: ThumbSize::Sm,
            dimmed: item.is_read,
            dense: false,
            actions_placement,
            selected,
            max_title_lines: Some(2),
            hide_bottom_border: fixed_height.is_some(),
            metrics: ctx.metrics,
            theme,
        },
        Some(row_uid),
        VideoRowSlots {
            leading: None,
            sub: sub_row.into_any_element(),
            actions: actions_row.into_any_element(),
            on_play: Some(Box::new(move |_, win, cx| {
                on_play((*play_item).clone(), win, cx);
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

/// 仮想リスト内のチャンネル別見出し行を描画する（グループ表示モード用）。
pub fn render_feed_channel_header_row(
    idx: usize,
    title: &str,
    count: usize,
    fixed_height: f32,
    theme: Theme,
) -> AnyElement {
    div()
        .id(("feed-chan-group-hdr", idx))
        .h(px(fixed_height))
        .w_full()
        .px_2()
        .pb_2()
        .flex()
        .items_end()
        .child(
            div()
                .w_full()
                .pb_1p5()
                .border_b_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_strong)
                        .truncate()
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .px_1p5()
                        .py(px(1.0))
                        .rounded(px(999.0))
                        .bg(theme.bg_inset)
                        .border_1()
                        .border_color(theme.border)
                        .text_xs()
                        .text_color(theme.fg_muted)
                        .child(count.to_string()),
                ),
        )
        .into_any_element()
}

/// 仮想リスト末尾の「さらに読み込む」行を描画する。
pub fn render_feed_load_more_row(
    loading_more: bool,
    disabled: bool,
    fixed_height: f32,
    theme: Theme,
    lang: Language,
    on_load_more: FeedClickCb,
) -> AnyElement {
    let label = if loading_more {
        SharedString::new_static(t(lang, "common.loading"))
    } else {
        SharedString::new_static(t(lang, "feed.items.loadMore"))
    };
    div()
        .h(px(fixed_height))
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .child(button(
            "feed-load-more-vlist",
            label,
            ButtonVariant::Default,
            loading_more || disabled,
            theme,
            move |_, win, cx| on_load_more(win, cx),
        ))
        .into_any_element()
}

/// `/feed` 画面全体を描画する。
///
/// `flat_list_el` は `!state.group_by_channel && !state.items.is_empty()` のときに
/// 呼び出し側（`ShellView`）が構築した `virtual_list` を受け取る。
#[allow(clippy::too_many_arguments)]
pub fn render_feed_page(
    ctx: &FeedRowRenderCtx<'_>,
    sub_input_non_empty: bool,
    new_cat_non_empty: bool,
    viewport_width: f32,
    viewport_height: f32,
    queue_open: bool,
    flat_list_el: Option<AnyElement>,
    callbacks: FeedPageCallbacks,
    cx: &mut App,
) -> impl IntoElement {
    let state = ctx.state;
    let theme = ctx.theme;
    let lang = ctx.lang;
    let narrow = feed_is_narrow_layout(viewport_width, queue_open);

    let open_dd = state.dropdown.as_ref().map(|d| &d.kind);

    // ---- 左列: 購読管理 ----
    let sub_cat_label = category_label(state.sub_category, false, &state.categories, lang);
    let sub_cb = Rc::clone(&callbacks.on_subscribe);
    let create_cat_cb = Rc::clone(&callbacks.on_create_category);

    let subscribe_panel = div()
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
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_strong)
                .child(SharedString::new_static(t(lang, "feed.subscribe.title"))),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(div().w_full().min_w_0().child(state.sub_input.clone()))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .child(feed_dropdown_trigger(
                            "feed-sub-cat-btn",
                            sub_cat_label,
                            open_dd == Some(&FeedDropdownKind::SubCategory),
                            Some(160.0),
                            theme,
                            FeedDropdownKind::SubCategory,
                            Rc::clone(&callbacks.on_toggle_dropdown),
                        ))
                        .child(button(
                            "feed-subscribe-btn",
                            SharedString::new_static(t(lang, "feed.subscribe.button")),
                            ButtonVariant::Primary,
                            state.subscribe_busy || !sub_input_non_empty,
                            theme,
                            move |_, win, cx| sub_cb(win, cx),
                        )),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(div().flex_1().min_w_0().child(state.new_cat_input.clone()))
                .child(button(
                    "feed-cat-add-btn",
                    SharedString::new_static(t(lang, "feed.category.add")),
                    ButtonVariant::Ghost,
                    state.create_cat_busy || !new_cat_non_empty,
                    theme,
                    move |_, win, cx| create_cat_cb(win, cx),
                )),
        );

    let mut left_col = div().flex().flex_col().gap_3().child(subscribe_panel);

    if narrow {
        left_col = left_col.w_full();
    } else {
        left_col = left_col
            .w(px(FEED_LEFT_COL_WIDTH_PX))
            .flex_shrink_0()
            .h_full()
            .min_h_0();
    }

    if !state.channels.is_empty() {
        let visible_channel_indices = state.visible_channel_indices();
        let chan_filter_label =
            category_label(state.chan_cat_filter, true, &state.categories, lang);

        let mut ch_panel = div()
            .p_3()
            .rounded_md()
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            .when(!narrow, |d| d.flex_1().min_h_0())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_strong)
                            .child(SharedString::new_static(t(lang, "feed.channels.title"))),
                    )
                    .child(feed_dropdown_trigger(
                        "feed-chan-cat-filter-btn",
                        chan_filter_label,
                        open_dd == Some(&FeedDropdownKind::ChanCatFilter),
                        Some(160.0),
                        theme,
                        FeedDropdownKind::ChanCatFilter,
                        Rc::clone(&callbacks.on_toggle_dropdown),
                    )),
            );

        if visible_channel_indices.is_empty() {
            ch_panel = ch_panel.child(
                div()
                    .text_xs()
                    .text_color(theme.fg_muted)
                    .child(SharedString::new_static(t(lang, "feed.channels.empty"))),
            );
        } else {
            let mut ch_list = div()
                .id("feed-channels-scroll")
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .track_scroll(&state.channels_scroll_handle)
                // 右端スクロールバーの 10px ヒット帯と購読解除ボタンの物理干渉を避ける
                .pr(px(10.0));
            if narrow {
                ch_list = ch_list.max_h(px(240.0));
            } else {
                ch_list = ch_list.flex_1().min_h_0();
            }

            let ch_row_stacked = feed_channel_row_is_stacked(viewport_width, queue_open);
            for &ch_idx in visible_channel_indices {
                let Some(ch_disp) = state.channel_displays.get(ch_idx) else {
                    continue;
                };
                let ch = ch_disp.channel.as_ref();
                let ch_uid = ch_disp.row_uid;
                let is_active = state
                    .filter_channel
                    .as_ref()
                    .is_some_and(|fc| fc.channel_id == ch.channel_id);
                let ch_cat_label = category_label(ch.category_id, false, &state.categories, lang);
                let unsub_disabled = state.unsubscribe_in_flight.contains(&ch.channel_id);

                let on_sel_ch = Rc::clone(&callbacks.on_select_channel_feed);
                let ch_for_sel = Rc::clone(&ch_disp.channel);
                let on_unsub = Rc::clone(&callbacks.on_unsubscribe);
                let ch_for_unsub = Rc::clone(&ch_disp.channel);
                let ch_dd_open = open_dd == Some(&ch_disp.dd_kind);

                let mut title_btn = div()
                    .id(("feed-ch-title", ch_uid))
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .cursor_pointer()
                    .text_color(if is_active {
                        theme.accent_bright
                    } else {
                        theme.fg
                    })
                    .hover(move |s| s.text_color(theme.accent_bright))
                    .on_click(move |_, win, cx| on_sel_ch((*ch_for_sel).clone(), win, cx))
                    .child(ch_disp.title.clone());
                if ch_row_stacked {
                    title_btn = title_btn.w_full();
                } else {
                    title_btn = title_btn.flex_1();
                }
                if is_active {
                    title_btn = title_btn.font_weight(FontWeight::SEMIBOLD);
                }

                let cat_trigger = feed_dropdown_trigger(
                    ("feed-ch-cat", ch_uid),
                    ch_cat_label,
                    ch_dd_open,
                    Some(96.0),
                    theme,
                    ch_disp.dd_kind.clone(),
                    Rc::clone(&callbacks.on_toggle_dropdown),
                );
                let unsub_btn = button(
                    ("feed-ch-unsub", ch_uid),
                    SharedString::new_static(t(lang, "feed.unsubscribe")),
                    ButtonVariant::Danger,
                    unsub_disabled,
                    theme,
                    move |_, win, cx| on_unsub((*ch_for_unsub).clone(), win, cx),
                )
                .flex_shrink_0();

                let row = if ch_row_stacked {
                    div()
                        .id(("feed-ch-row", ch_uid))
                        .min_w_0()
                        .py_1p5()
                        .border_t_1()
                        .border_color(theme.border_row)
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(title_btn)
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .child(cat_trigger)
                                .child(unsub_btn),
                        )
                } else {
                    div()
                        .id(("feed-ch-row", ch_uid))
                        .min_w_0()
                        .py_1p5()
                        .border_t_1()
                        .border_color(theme.border_row)
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(title_btn)
                        .child(cat_trigger)
                        .child(unsub_btn)
                };
                ch_list = ch_list.child(row);
            }
            let ch_source = ScrollbarSource::Scroll(state.channels_scroll_handle.clone());
            let ch_wrapped = if narrow {
                wrap_scroll_fit(
                    ch_list,
                    "feed-channels-scrollbar",
                    ch_source,
                    state.channels_scrollbar.clone(),
                    state.channels_pane.clone(),
                    theme,
                    callbacks.channels_autoscroll,
                    cx,
                )
            } else {
                wrap_scroll_flex1(
                    ch_list,
                    "feed-channels-scrollbar",
                    ch_source,
                    state.channels_scrollbar.clone(),
                    state.channels_pane.clone(),
                    theme,
                    callbacks.channels_autoscroll,
                    cx,
                )
            };
            ch_panel = ch_panel.child(ch_wrapped);
        }

        left_col = left_col.child(ch_panel);
    }

    // ---- 右列: フィード一覧 ----
    let filter_cat_label = category_label(state.filter_cat, true, &state.categories, lang);
    let filter_kind_label = format!(
        "{}: {}",
        t(lang, "feed.filters.kind"),
        t(lang, state.filter_kind.label_key())
    );
    let on_unread = Rc::clone(&callbacks.on_toggle_unread_only);
    let on_group = Rc::clone(&callbacks.on_toggle_group_by_channel);
    let on_refresh = Rc::clone(&callbacks.on_refresh_now);
    let on_mark_all = Rc::clone(&callbacks.on_mark_all_read);

    let filter_row_top = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap_3()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_strong)
                .child(SharedString::new_static(t(lang, "feed.items.title"))),
        )
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(button(
                    "feed-refresh-btn",
                    SharedString::new_static(t(lang, "feed.refresh")),
                    ButtonVariant::Ghost,
                    false,
                    theme,
                    move |_, win, cx| on_refresh(win, cx),
                ))
                .child(button(
                    "feed-mark-all-read-btn",
                    SharedString::new_static(t(lang, "feed.items.markAllRead")),
                    ButtonVariant::Ghost,
                    state.mark_all_read_busy,
                    theme,
                    move |_, win, cx| on_mark_all(win, cx),
                )),
        );

    let filter_row_bottom = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_4()
                .child(toggle(
                    "feed-filter-unread",
                    SharedString::new_static(t(lang, "feed.filters.unreadOnly")),
                    state.unread_only,
                    false,
                    theme,
                    move |_, win, cx| on_unread(win, cx),
                ))
                .child(toggle(
                    "feed-filter-group",
                    SharedString::new_static(t(lang, "feed.filters.groupByChannel")),
                    state.group_by_channel,
                    false,
                    theme,
                    move |_, win, cx| on_group(win, cx),
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(feed_dropdown_trigger(
                    "feed-filter-cat-btn",
                    format!("{}: {}", t(lang, "feed.filters.category"), filter_cat_label),
                    open_dd == Some(&FeedDropdownKind::FeedFilterCat),
                    Some(160.0),
                    theme,
                    FeedDropdownKind::FeedFilterCat,
                    Rc::clone(&callbacks.on_toggle_dropdown),
                ))
                .child(feed_dropdown_trigger(
                    "feed-filter-kind-btn",
                    filter_kind_label,
                    open_dd == Some(&FeedDropdownKind::FeedFilterKind),
                    Some(160.0),
                    theme,
                    FeedDropdownKind::FeedFilterKind,
                    Rc::clone(&callbacks.on_toggle_dropdown),
                )),
        );

    let filter_bar = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2p5()
        .child(filter_row_top)
        .child(filter_row_bottom);

    let mut right_panel = div()
        .p_3()
        .rounded_md()
        .bg(theme.bg_panel)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_2()
        .when(!narrow, |d| d.flex_1().min_w_0().h_full().min_h_0())
        .when(narrow, |d| d.w_full())
        .child(filter_bar);

    // チャンネル絞り込みチップ行（対象チャンネル名・過去動画バックフィル・解除 ×）
    if let Some(ch) = &state.filter_channel {
        let on_bf = Rc::clone(&callbacks.on_backfill);
        let on_clr = Rc::clone(&callbacks.on_clear_channel_feed);
        let bf_label = if state.backfilling {
            SharedString::new_static(t(lang, "feed.backfilling"))
        } else {
            SharedString::new_static(t(lang, "feed.backfill"))
        };
        let chip_narrow = feed_channel_row_is_stacked(viewport_width, queue_open);
        let mut backfill_btn = div()
            .id("feed-backfill-btn")
            .max_w_full()
            .min_w_0()
            .px_3()
            .py_1p5()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg_button)
            .text_color(theme.fg)
            .text_sm()
            .line_height(px(18.0))
            .flex()
            .items_center()
            .justify_center()
            .tooltip(text_tooltip(bf_label.clone(), theme))
            .child(div().min_w_0().truncate().child(bf_label));
        if state.backfilling {
            backfill_btn = backfill_btn.opacity(0.55);
        } else {
            backfill_btn = backfill_btn
                .hover(move |s| s.bg(theme.bg_hover))
                .active(move |s| s.bg(theme.bg_active))
                .on_click(move |_, win, cx| on_bf(win, cx));
        }

        right_panel = right_panel.child(
            div()
                .min_w_0()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .when(!chip_narrow, |el| el.max_w(px(320.0)))
                        .px_2p5()
                        .py_0p5()
                        .rounded(px(999.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.bg_inset)
                        .text_xs()
                        .text_color(theme.fg)
                        .truncate()
                        .child(t_fmt(
                            lang,
                            "feed.channelFilter.label",
                            &[("title", &ch.title)],
                        )),
                )
                .child(backfill_btn)
                .child(
                    button(
                        "feed-ch-filter-clear-btn",
                        "×",
                        ButtonVariant::Ghost,
                        false,
                        theme,
                        move |_, win, cx| on_clr(win, cx),
                    )
                    .flex_shrink_0(),
                ),
        );
    }

    // フィード一覧本体（通常・グループ両モードとも仮想リスト経由で定数コスト描画）
    if state.items.is_empty() {
        let mut empty_box = div().py_4().flex().flex_col().items_start().gap_3().child(
            div()
                .text_xs()
                .text_color(theme.fg_muted)
                .child(SharedString::new_static(t(lang, "feed.items.empty"))),
        );
        if should_show_empty_load_more(state.items.len(), state.feed_has_more) {
            let label = if state.loading_more {
                SharedString::new_static(t(lang, "common.loading"))
            } else {
                SharedString::new_static(t(lang, "feed.items.loadMore"))
            };
            let on_more = Rc::clone(&callbacks.on_load_more);
            empty_box = empty_box.child(button(
                "feed-empty-load-more-btn",
                label,
                ButtonVariant::Ghost,
                state.loading_more || state.reloading,
                theme,
                move |_, win, cx| on_more(win, cx),
            ));
        }
        right_panel = right_panel.child(empty_box);
    } else if let Some(vlist) = flat_list_el {
        let list_wrap = if narrow {
            div()
                .w_full()
                .h(px((viewport_height - 260.0).max(320.0)))
                .child(vlist)
        } else {
            div().flex_1().min_h_0().w_full().child(vlist)
        };
        right_panel = right_panel.child(list_wrap);
    }

    // ページルート: タイトル＋レスポンシブ 2 カラム / 縦積み
    let mut grid = div().gap_3();
    if narrow {
        grid = grid.flex().flex_col().w_full();
    } else {
        grid = grid.flex().flex_row().flex_1().min_h_0().w_full();
    }
    grid = grid.child(left_col).child(right_panel);

    let mut page = div()
        .id("ytb-feed-page")
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .child(grid);
    if !narrow {
        page = page.h_full().min_h_0();
    }
    page
}

/// ルートレベルへ描画する `/feed` ドロップダウンオーバーレイ（スクロールクリップ回避）。
#[allow(clippy::too_many_arguments)]
pub fn render_feed_dropdown_overlay(
    dropdown: &FeedDropdownState,
    state: &FeedPageState,
    viewport_width: f32,
    viewport_height: f32,
    theme: Theme,
    lang: Language,
    callbacks: FeedDropdownCallbacks,
) -> AnyElement {
    let mut options: Vec<DropdownOption> = Vec::new();

    match &dropdown.kind {
        FeedDropdownKind::SubCategory => {
            let cb0 = Rc::clone(&callbacks.on_select_sub_category);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.category.none")),
                selected: state.sub_category.is_none(),
                on_select: Box::new(move |_, win, cx| cb0(None, win, cx)),
            });
            for cat in &state.categories {
                let id = cat.id;
                let cb = Rc::clone(&callbacks.on_select_sub_category);
                options.push(DropdownOption {
                    label: SharedString::from(cat.name.clone()),
                    selected: state.sub_category == Some(id),
                    on_select: Box::new(move |_, win, cx| cb(Some(id), win, cx)),
                });
            }
        }
        FeedDropdownKind::ChanCatFilter => {
            let cb_all = Rc::clone(&callbacks.on_select_chan_cat_filter);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.filters.all")),
                selected: state.chan_cat_filter.is_none(),
                on_select: Box::new(move |_, win, cx| cb_all(None, win, cx)),
            });
            let cb_none = Rc::clone(&callbacks.on_select_chan_cat_filter);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.category.none")),
                selected: state.chan_cat_filter == Some(0),
                on_select: Box::new(move |_, win, cx| cb_none(Some(0), win, cx)),
            });
            for cat in &state.categories {
                let id = cat.id;
                let cb = Rc::clone(&callbacks.on_select_chan_cat_filter);
                options.push(DropdownOption {
                    label: SharedString::from(cat.name.clone()),
                    selected: state.chan_cat_filter == Some(id),
                    on_select: Box::new(move |_, win, cx| cb(Some(id), win, cx)),
                });
            }
        }
        FeedDropdownKind::ChannelCategory(channel_id) => {
            let current = state
                .channels
                .iter()
                .find(|c| &c.channel_id == channel_id)
                .and_then(|c| c.category_id);
            let ch_id0 = channel_id.clone();
            let cb0 = Rc::clone(&callbacks.on_select_channel_category);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.category.none")),
                selected: current.is_none(),
                on_select: Box::new(move |_, win, cx| cb0(ch_id0.clone(), None, win, cx)),
            });
            for cat in &state.categories {
                let id = cat.id;
                let ch_id = channel_id.clone();
                let cb = Rc::clone(&callbacks.on_select_channel_category);
                options.push(DropdownOption {
                    label: SharedString::from(cat.name.clone()),
                    selected: current == Some(id),
                    on_select: Box::new(move |_, win, cx| cb(ch_id.clone(), Some(id), win, cx)),
                });
            }
        }
        FeedDropdownKind::FeedFilterCat => {
            let cb_all = Rc::clone(&callbacks.on_select_feed_filter_cat);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.filters.all")),
                selected: state.filter_cat.is_none(),
                on_select: Box::new(move |_, win, cx| cb_all(None, win, cx)),
            });
            let cb_none = Rc::clone(&callbacks.on_select_feed_filter_cat);
            options.push(DropdownOption {
                label: SharedString::new_static(t(lang, "feed.category.none")),
                selected: state.filter_cat == Some(0),
                on_select: Box::new(move |_, win, cx| cb_none(Some(0), win, cx)),
            });
            for cat in &state.categories {
                let id = cat.id;
                let cb = Rc::clone(&callbacks.on_select_feed_filter_cat);
                options.push(DropdownOption {
                    label: SharedString::from(cat.name.clone()),
                    selected: state.filter_cat == Some(id),
                    on_select: Box::new(move |_, win, cx| cb(Some(id), win, cx)),
                });
            }
        }
        FeedDropdownKind::FeedFilterKind => {
            for &kind in FeedKindFilter::ALL {
                let cb = Rc::clone(&callbacks.on_select_feed_filter_kind);
                options.push(DropdownOption {
                    label: SharedString::new_static(t(lang, kind.label_key())),
                    selected: state.filter_kind == kind,
                    on_select: Box::new(move |_, win, cx| cb(kind, win, cx)),
                });
            }
        }
    }

    render_dropdown_overlay(
        "feed-dropdown",
        dropdown.anchor_x,
        dropdown.anchor_y,
        FEED_DROPDOWN_WIDTH,
        viewport_width,
        viewport_height,
        options,
        theme,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_channel(id: &str, category_id: Option<i64>) -> Channel {
        Channel {
            channel_id: id.to_string(),
            title: id.to_string(),
            thumbnail_url: None,
            category_id,
            subscribed_at: String::new(),
            last_polled_at: None,
        }
    }

    fn dropdown_state(kind: FeedDropdownKind) -> FeedDropdownState {
        FeedDropdownState {
            kind,
            anchor_x: 120.0,
            anchor_y: 240.0,
        }
    }

    /// FP-01: `should_close_feed_dropdown` は購読解除または左列カテゴリ絞込条件外で
    /// 対象行が消滅した `ChannelCategory` ドロップダウンのみ閉じる。
    #[test]
    fn fp_01_should_close_feed_dropdown_on_channel_removal_and_category_filter() {
        let dd_a = dropdown_state(FeedDropdownKind::ChannelCategory("UC_A".to_string()));
        let ch_a_cat10 = sample_channel("UC_A", Some(10));
        let ch_a_cat20 = sample_channel("UC_A", Some(20));
        let ch_a_none = sample_channel("UC_A", None);
        let ch_b_cat10 = sample_channel("UC_B", Some(10));

        // すべて表示（None）: 対象チャンネルが残存すれば維持、購読解除で消滅すれば閉じる
        assert!(!should_close_feed_dropdown(
            Some(&dd_a),
            &[ch_a_cat10.clone(), ch_b_cat10.clone()],
            None
        ));
        assert!(should_close_feed_dropdown(
            Some(&dd_a),
            std::slice::from_ref(&ch_b_cat10),
            None
        ));
        assert!(should_close_feed_dropdown(Some(&dd_a), &[], None));

        // 指定カテゴリ絞込（Some(10)）: 一致なら維持、別カテゴリ・未分類へ変更されたら閉じる
        assert!(!should_close_feed_dropdown(
            Some(&dd_a),
            &[ch_a_cat10.clone(), ch_b_cat10.clone()],
            Some(10)
        ));
        assert!(should_close_feed_dropdown(
            Some(&dd_a),
            &[ch_a_cat20.clone(), ch_b_cat10.clone()],
            Some(10)
        ));
        assert!(should_close_feed_dropdown(
            Some(&dd_a),
            &[ch_a_none.clone(), ch_b_cat10.clone()],
            Some(10)
        ));

        // 未分類絞込（Some(0)）: 未分類なら維持、カテゴリ付与されたら閉じる
        assert!(!should_close_feed_dropdown(
            Some(&dd_a),
            &[ch_a_none, ch_b_cat10.clone()],
            Some(0)
        ));
        assert!(should_close_feed_dropdown(
            Some(&dd_a),
            &[ch_a_cat10, ch_b_cat10],
            Some(0)
        ));
    }

    /// FP-02: `should_close_feed_dropdown` は全チャンネル消滅時のみ `ChanCatFilter` を閉じ、
    /// 常設ドロップダウンおよび未開状態は常に維持する。
    #[test]
    fn fp_02_should_close_feed_dropdown_on_chan_cat_filter_and_persistent_kinds() {
        let dd_chan_filter = dropdown_state(FeedDropdownKind::ChanCatFilter);
        let ch_cat20 = sample_channel("UC_B", Some(20));

        // チャンネルが 1 件以上あれば左列パネルとフィルタボタンは存続する（表示一致 0 件でも維持）
        assert!(!should_close_feed_dropdown(
            Some(&dd_chan_filter),
            &[ch_cat20],
            Some(10)
        ));
        // 最後の 1 件が解除されて channels が空になるとパネルごと消滅するため閉じる
        assert!(should_close_feed_dropdown(Some(&dd_chan_filter), &[], None));

        // 常設ドロップダウンと未開状態は channels が空でも維持
        for persistent_kind in [
            FeedDropdownKind::SubCategory,
            FeedDropdownKind::FeedFilterCat,
            FeedDropdownKind::FeedFilterKind,
        ] {
            let dd = dropdown_state(persistent_kind);
            assert!(!should_close_feed_dropdown(Some(&dd), &[], None));
        }
        assert!(!should_close_feed_dropdown(None, &[], None));
    }

    /// FP-03: `normalize_feed_category_filters` が消滅したカテゴリ ID を `None` へ戻し、`Some(0)`（未分類）と現存 ID は維持する。
    #[test]
    fn fp_03_normalize_feed_category_filters_clears_stale_ids() {
        let cats = vec![Category {
            id: 10,
            name: "Music".to_string(),
            sort_order: 0,
        }];
        let mut filter_cat = Some(99);
        let mut chan_cat_filter = Some(0);
        let mut sub_category = Some(99);
        normalize_feed_category_filters(
            &mut filter_cat,
            &mut chan_cat_filter,
            &mut sub_category,
            &cats,
        );
        assert_eq!(filter_cat, None);
        assert_eq!(chan_cat_filter, Some(0));
        assert_eq!(sub_category, None);

        let mut filter_cat2 = Some(10);
        let mut chan_cat_filter2 = Some(10);
        let mut sub_category2 = Some(10);
        normalize_feed_category_filters(
            &mut filter_cat2,
            &mut chan_cat_filter2,
            &mut sub_category2,
            &cats,
        );
        assert_eq!(filter_cat2, Some(10));
        assert_eq!(chan_cat_filter2, Some(10));
        assert_eq!(sub_category2, Some(10));
    }

    /// FP-04: キュー幅減算・2 カラム／狭幅判定・右ペイン実効幅・4 幅帯境界値・
    /// `ActionsPlacement`・両密度行高・見切れゼロ（高さバジェット余裕）を検証する。
    #[test]
    fn fp_04_width_bands_and_virtual_row_heights() {
        // キュー開閉による実効幅減算と下限クランプ
        assert_eq!(feed_effective_width(1280.0, false), 1280.0);
        assert_eq!(feed_effective_width(1280.0, true), 940.0);
        assert_eq!(feed_effective_width(600.0, false), 600.0);
        assert_eq!(feed_effective_width(600.0, true), 260.0);
        assert_eq!(feed_effective_width(300.0, true), 0.0);
        assert_eq!(feed_effective_width(-10.0, false), 0.0);

        // 狭幅 1 カラム境界（最小幅 600px はキュー開閉とも狭幅、キュー閉: 760px、キュー開: 1100px）
        assert!(feed_is_narrow_layout(600.0, false));
        assert!(feed_is_narrow_layout(600.0, true));
        assert!(feed_is_narrow_layout(759.0, false));
        assert!(!feed_is_narrow_layout(760.0, false));
        assert!(feed_is_narrow_layout(1099.0, true));
        assert!(!feed_is_narrow_layout(1100.0, true));

        // 購読チャンネル行の 2 段積み境界（実効幅 420px 未満、キュー開時は 760px 未満で 2 段化）
        assert_eq!(FEED_CHANNEL_ROW_STACK_BREAKPOINT_PX, 420.0);
        assert!(feed_channel_row_is_stacked(419.9, false));
        assert!(!feed_channel_row_is_stacked(420.0, false));
        assert!(!feed_channel_row_is_stacked(600.0, false));
        assert!(feed_channel_row_is_stacked(600.0, true));
        assert!(feed_channel_row_is_stacked(759.9, true));
        assert!(!feed_channel_row_is_stacked(760.0, true));
        assert!(!feed_channel_row_is_stacked(1280.0, true));

        // リスト領域実効幅（狭幅 1 カラム時は全幅、2 カラム時は左列 340 + ギャップ 12 = 352px 減算）
        assert_eq!(feed_list_effective_width(759.0, false), 759.0);
        assert_eq!(feed_list_effective_width(600.0, true), 260.0);
        assert_eq!(feed_list_effective_width(1099.0, true), 759.0);
        assert_eq!(feed_list_effective_width(760.0, false), 408.0);
        assert_eq!(feed_list_effective_width(1100.0, true), 408.0);
        assert_eq!(feed_list_effective_width(1280.0, false), 928.0);
        assert_eq!(feed_list_effective_width(1280.0, true), 588.0);

        // 4 幅帯の境界値と ActionsPlacement・Comfortable / Compact 行高
        let cases = [
            (
                0.0_f32,
                FeedRowWidthBand::UltraNarrow,
                ActionsPlacement::FullWidthBelow,
                168.0_f32,
                152.0_f32,
            ),
            (
                339.9,
                FeedRowWidthBand::UltraNarrow,
                ActionsPlacement::FullWidthBelow,
                168.0,
                152.0,
            ),
            (
                340.0,
                FeedRowWidthBand::Narrow,
                ActionsPlacement::FullWidthBelow,
                142.0,
                126.0,
            ),
            (
                439.9,
                FeedRowWidthBand::Narrow,
                ActionsPlacement::FullWidthBelow,
                142.0,
                126.0,
            ),
            (
                440.0,
                FeedRowWidthBand::Medium,
                ActionsPlacement::Below,
                136.0,
                120.0,
            ),
            (
                539.9,
                FeedRowWidthBand::Medium,
                ActionsPlacement::Below,
                136.0,
                120.0,
            ),
            (
                540.0,
                FeedRowWidthBand::Wide,
                ActionsPlacement::Below,
                110.0,
                94.0,
            ),
            (
                928.0,
                FeedRowWidthBand::Wide,
                ActionsPlacement::Below,
                110.0,
                94.0,
            ),
        ];

        for (pane_w, expected_band, expected_placement, expected_comf, expected_comp) in cases {
            let band = feed_row_width_band(pane_w);
            assert_eq!(band, expected_band, "pane_w={pane_w}");
            assert_eq!(
                band.actions_placement(),
                expected_placement,
                "pane_w={pane_w}"
            );
            assert_eq!(
                feed_virtual_row_height(pane_w, Density::Comfortable),
                expected_comf,
                "pane_w={pane_w} comfortable"
            );
            assert_eq!(
                feed_virtual_row_height(pane_w, Density::Compact),
                expected_comp,
                "pane_w={pane_w} compact"
            );
        }

        // 見切れゼロ検証: 4 帯域 × 両密度で実描画バジェット（パディング・サムネ・2 行タイトル・
        // 1 行メタ・折り返しアクションチップ群・下罫線 1px）以上の固定行高が確保されること
        let band_specs = [
            (540.0_f32, FeedRowWidthBand::Wide, 1_usize),
            (440.0, FeedRowWidthBand::Medium, 2),
            (340.0, FeedRowWidthBand::Narrow, 2),
            (260.0, FeedRowWidthBand::UltraNarrow, 3),
        ];
        for density in [Density::Comfortable, Density::Compact] {
            let m = density.metrics();
            let thumb_h = ThumbSize::Sm.height_px(m);
            let title_h = 19.0 * 2.0;
            let sub_h = m.row_sub_margin_top + 16.0 + m.row_sub_margin_bottom;
            let pad_y = m.row_pad_y * 2.0;
            let border_h = 1.0;

            for (pane_w, band, action_rows) in band_specs {
                let actions_h = 22.0 * action_rows as f32 + 4.0 * (action_rows - 1) as f32;
                let required_h = match band.actions_placement() {
                    ActionsPlacement::Below => {
                        pad_y + thumb_h.max(title_h + sub_h + actions_h) + border_h
                    }
                    ActionsPlacement::FullWidthBelow => {
                        let top_h = thumb_h.max(title_h + sub_h);
                        pad_y + top_h + 6.0 + actions_h + border_h
                    }
                    ActionsPlacement::Side => unreachable!(),
                };
                let actual_h = feed_virtual_row_height(pane_w, density);
                assert!(
                    actual_h >= required_h,
                    "density={density:?} band={band:?}: actual_h={actual_h} < required_h={required_h}"
                );
            }
        }
    }

    #[test]
    fn fp_08_feed_row_display_caches_vod_time_with_tz_invalidation_and_excludes_live() {
        let vod = FeedItem {
            video_id: "jNQXAC9IVRw".to_string(),
            channel_id: "UC1".to_string(),
            channel_title: Some("Ch1".to_string()),
            title: "VOD Video".to_string(),
            thumbnail_url: None,
            published_at: Some("2025-01-15T10:30:00Z".to_string()),
            kind: "video".to_string(),
            is_read: false,
            broadcast_state: None,
            broadcast_start_ms: None,
            description: None,
        };
        let disp = FeedRowDisplay::from_item(42, &vod, Some(0));
        assert_eq!(disp.row_uid, 42);
        assert!(!disp.is_live_or_upcoming);
        assert_eq!(
            disp.vod_dot_time(&vod, 0).as_deref(),
            Some("· 2025/01/15 10:30")
        );
        // タイムゾーン変更時はキャッシュを自動更新する
        assert_eq!(
            disp.vod_dot_time(&vod, 540).as_deref(),
            Some("· 2025/01/15 19:30")
        );
        // 明示無効化後も再計算できる
        disp.invalidate_vod_time_cache();
        assert_eq!(
            disp.vod_dot_time(&vod, -300).as_deref(),
            Some("· 2025/01/15 05:30")
        );

        // Live / Upcoming 行は VOD キャッシュ対象外
        let mut live = vod.clone();
        live.broadcast_state = Some("live".to_string());
        let live_disp = FeedRowDisplay::from_item(43, &live, Some(0));
        assert!(live_disp.is_live_or_upcoming);
        assert!(live_disp.vod_time_cache.borrow().is_none());

        let mut upcoming = vod;
        upcoming.broadcast_state = Some("upcoming".to_string());
        let upcoming_disp = FeedRowDisplay::from_item(44, &upcoming, Some(0));
        assert!(upcoming_disp.is_live_or_upcoming);
        assert!(upcoming_disp.vod_time_cache.borrow().is_none());
    }

    #[test]
    fn fp_09_row_uid_monotonic_stability_and_visible_channel_indices_match_filter() {
        let mk_item = |vid: &str| FeedItem {
            video_id: vid.to_string(),
            channel_id: "UC1".to_string(),
            channel_title: Some("Ch1".to_string()),
            title: format!("Title {vid}"),
            thumbnail_url: None,
            published_at: None,
            kind: "video".to_string(),
            is_read: false,
            broadcast_state: None,
            broadcast_start_ms: None,
            description: None,
        };
        let mut next_uid = 1u64;
        let items1 = vec![mk_item("v1"), mk_item("v2"), mk_item("v3")];
        let (d1, map1) = build_feed_row_displays(&items1, &HashMap::new(), &mut next_uid, Some(0));
        assert_eq!(
            d1.iter().map(|d| d.row_uid).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        // 先頭行 v1 削除 + 新規行 v4 追加: v2/v3 は既存 UID を維持し、v4 は単調増加 UID=4 を得る
        let items2 = vec![mk_item("v2"), mk_item("v3"), mk_item("v4")];
        let (d2, _map2) = build_feed_row_displays(&items2, &map1, &mut next_uid, Some(0));
        assert_eq!(
            d2.iter().map(|d| d.row_uid).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );

        // チャンネルカテゴリフィルタのインデックスキャッシュが filter_channels_by_category と完全一致する
        let channels = vec![
            sample_channel("UCa", None),
            sample_channel("UCb", Some(10)),
            sample_channel("UCc", Some(20)),
            sample_channel("UCd", Some(10)),
        ];
        let mut cached = Vec::new();
        for filter in [None, Some(0), Some(10), Some(20), Some(99)] {
            fill_visible_channel_indices(&channels, filter, &mut cached);
            let expected_ids: Vec<&str> =
                crate::logic::feed::filter_channels_by_category(&channels, filter)
                    .into_iter()
                    .map(|c| c.channel_id.as_str())
                    .collect();
            let actual_ids: Vec<&str> = cached
                .iter()
                .map(|&i| channels[i].channel_id.as_str())
                .collect();
            assert_eq!(actual_ids, expected_ids, "filter={filter:?}");
        }
    }

    /// GU-14: `feed-block` チップの無効化判定が飛行中ブロック集合と一致することを確認する。
    #[test]
    fn feed_block_disabled_helper_matches_in_flight_set() {
        let mut in_flight = HashSet::new();
        assert!(!feed_block_disabled(&in_flight, "UC1"));
        in_flight.insert("UC1".to_string());
        assert!(feed_block_disabled(&in_flight, "UC1"));
        assert!(!feed_block_disabled(&in_flight, "UC2"));
        in_flight.remove("UC1");
        assert!(!feed_block_disabled(&in_flight, "UC1"));
    }
}
