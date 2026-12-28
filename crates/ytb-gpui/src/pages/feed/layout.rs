//! `/feed` 画面のレイアウト定数・幅帯判定・ドロップダウン状態・カテゴリフィルタ正規化。

use ytb_core::model::{Category, Channel};

use crate::components::video_row::ActionsPlacement;
use crate::logic::feed::channel_matches_category_filter;
use crate::theme::Density;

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
pub(super) const FEED_DROPDOWN_WIDTH: f32 = 210.0;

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

/// 購読チャンネル行（1 段構成）の固定行高（px）。
/// `py_1p5` (12px) + `border_t_1` (1px) + `button` 高 (32px) + 余裕 (1px)。
pub const FEED_CHANNEL_ROW_HEIGHT_PX: f32 = 46.0;

/// 購読チャンネル行（2 段構成）の固定行高（px）。
/// `py_1p5` (12px) + `border_t_1` (1px) + タイトル行 (~18px) + `gap_1` (4px) + `button` 高 (32px) + 余裕 (3px)。
pub const FEED_CHANNEL_ROW_STACKED_HEIGHT_PX: f32 = 70.0;

/// 狭幅縦積みレイアウト時の購読チャンネル一覧最大高さ（px）。
pub const FEED_CHANNELS_NARROW_MAX_HEIGHT_PX: f32 = 240.0;

/// 購読チャンネル行を 2 段積みで描画すべきか判定する。
pub fn feed_channel_row_is_stacked(viewport_width: f32, queue_open: bool) -> bool {
    feed_effective_width(viewport_width, queue_open) < FEED_CHANNEL_ROW_STACK_BREAKPOINT_PX
}

/// 購読チャンネル仮想リストの固定行高（px）を返す。
pub fn feed_channel_row_height(viewport_width: f32, queue_open: bool) -> f32 {
    if feed_channel_row_is_stacked(viewport_width, queue_open) {
        FEED_CHANNEL_ROW_STACKED_HEIGHT_PX
    } else {
        FEED_CHANNEL_ROW_HEIGHT_PX
    }
}

/// 狭幅レイアウト時の購読チャンネル仮想リスト表示高さ（px）を返す。
pub fn feed_channels_narrow_list_height(count: usize, row_height: f32) -> f32 {
    if count == 0 || !row_height.is_finite() || row_height <= 0.0 {
        return 0.0;
    }
    let total = (count as f32) * row_height;
    if !total.is_finite() {
        return FEED_CHANNELS_NARROW_MAX_HEIGHT_PX;
    }
    total.min(FEED_CHANNELS_NARROW_MAX_HEIGHT_PX)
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
    /// 最新世代だが同一フィルタで一覧・ページング状態に変化がなかった。
    Unchanged,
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
