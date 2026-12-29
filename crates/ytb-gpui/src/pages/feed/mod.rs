//! 購読フィード画面 `/feed`（`src/routes/feed/+page.svelte` 準拠）。
//!
//! 左列（購読管理：購読フォーム・カテゴリ追加・購読チャンネル一覧）と
//! 右列（フィルタバー・チャンネル絞り込みチップ・バックフィル・仮想化動画一覧・グループ表示・さらに読み込む）を
//! 独立モジュールとして提供する。

mod layout;
mod panels;
mod rows;
mod state;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{div, prelude::*, AnyElement, App, IntoElement, Window};
use ytb_core::model::{Channel, FeedItem, VideoRef};

use crate::components::video_row::ThumbnailTracker;
use crate::i18n::Language;
use crate::image_cache::ImageCache;
use crate::logic::feed::{FeedKindFilter, FeedServiceFilter};
use crate::theme::{DensityMetrics, Theme};

pub use layout::{
    feed_channel_row_height, feed_channel_row_is_stacked, feed_channels_narrow_list_height,
    feed_effective_width, feed_is_narrow_layout, feed_list_effective_width, feed_row_width_band,
    feed_virtual_row_height, normalize_feed_category_filters, should_close_feed_dropdown,
    FeedDropdownKind, FeedDropdownState, FeedReloadApplyResult, FeedRowWidthBand,
    FEED_CHANNELS_NARROW_MAX_HEIGHT_PX, FEED_CHANNEL_ROW_HEIGHT_PX,
    FEED_CHANNEL_ROW_STACKED_HEIGHT_PX, FEED_CHANNEL_ROW_STACK_BREAKPOINT_PX, FEED_GRID_GAP_PX,
    FEED_LEFT_COL_WIDTH_PX, FEED_NARROW_BREAKPOINT_PX, FEED_PREFETCH_BUCKET_SIZE,
    FEED_QUEUE_PANEL_WIDTH_PX, FEED_THUMB_PREFETCH_WINDOW,
};
pub use panels::render_feed_dropdown_overlay;
pub use rows::{
    now_epoch_ms, render_feed_channel_header_row, render_feed_channel_row,
    render_feed_load_more_row, render_feed_row,
};
pub use state::{FeedChannelDisplay, FeedPageState, FeedRowDisplay};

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
pub type FeedHoverCb = Rc<dyn Fn(String, bool, &mut Window, &mut App) + 'static>;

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
    pub on_hover: FeedHoverCb,
}

pub type FeedServiceSelectCb = Rc<dyn Fn(FeedServiceFilter, &mut Window, &mut App) + 'static>;

/// `/feed` 画面全体の操作コールバック群。
pub struct FeedPageCallbacks {
    pub on_subscribe: FeedClickCb,
    pub on_create_category: FeedClickCb,
    pub on_toggle_dropdown: FeedDropdownToggleCb,
    pub on_select_channel_feed: FeedChannelCb,
    pub on_unsubscribe: FeedChannelCb,
    pub on_toggle_unread_only: FeedClickCb,
    pub on_toggle_group_by_channel: FeedClickCb,
    pub on_select_service: FeedServiceSelectCb,
    pub on_refresh_now: FeedClickCb,
    pub on_mark_all_read: FeedClickCb,
    pub on_backfill: FeedClickCb,
    pub on_clear_channel_feed: FeedClickCb,
    pub on_load_more: FeedClickCb,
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
    channels_list_el: Option<AnyElement>,
    flat_list_el: Option<AnyElement>,
    callbacks: FeedPageCallbacks,
) -> impl IntoElement {
    let narrow = feed_is_narrow_layout(viewport_width, queue_open);

    let left_col = panels::render_feed_left_col(
        ctx,
        sub_input_non_empty,
        new_cat_non_empty,
        narrow,
        channels_list_el,
        &callbacks,
    );
    let right_panel = panels::render_feed_right_panel(
        ctx,
        viewport_width,
        viewport_height,
        queue_open,
        narrow,
        flat_list_el,
        &callbacks,
    );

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
