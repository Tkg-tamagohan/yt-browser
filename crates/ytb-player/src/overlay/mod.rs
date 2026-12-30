//! 常時最前面ボーダーレス再生窓の上端タイトルバー・下端コントロールバーレイアウト、
//! 6 段階ヒットテスト、および RGBA8 ラスタライズキャッシュを担う純粋ドメインモジュール。
//!
//! 3 層一方向依存（C-07: rust-cycles）に従い、`crate::model` と `crate::subtitle::shared_system_font` のみを参照し、
//! `window`、`render`、`session` への逆参照を持たない。

mod control_bar;
mod layout;
mod popover;
mod raster;
mod title_bar;

pub use control_bar::{
    compute_seek_hover_pill_geometry, format_speed_label, format_time_display,
    format_timestamp_seconds, quantize_duration_sec, quantize_position_sec, quantize_seek_fill_px,
    quantize_speed_centi, quantize_sponsor_bands_with_indices, quantize_volume_percent,
    resolve_hover_sponsor_label, ControlBarOverlayCache, ControlBarSponsorBand,
    ControlBarVisualKey, SeekPillGeometry, CONTROL_BAR_BG_ALPHA_BOTTOM, CONTROL_BAR_BG_ALPHA_TOP,
    STATUS_BADGE_BG_RGBA, STATUS_BADGE_BUFFERING_TEXT_RGBA, STATUS_BADGE_ERROR_TEXT_RGBA,
    STATUS_BADGE_RECONNECTING_TEXT_RGBA,
};
pub use layout::{
    compute_control_bar_layout, compute_popover_layout, compute_popover_layout_for_status_badge,
    compute_status_badge_placement, compute_title_bar_layout, control_bar_badge_headroom_px,
    control_bar_headroom_px, control_bar_height_px, effective_overlay_scale, hit_test_window,
    hit_test_window_with_context, is_pos_in_window, quantize_scale_milli, seek_ratio_at_x,
    title_bar_height_px, volume_percent_at_x, ButtonLayout, ControlBarLayout, ControlWidget,
    ControlWidgetLayout, HitTestContext, HitZone, LogicalRect, PopoverItemId, PopoverItemLayout,
    PopoverKind, PopoverLayout, ResizeEdge, StatusBadgePlacement, StatusBadgeSlot, TitleBarButton,
    TitleBarLayout, ALL_BUTTONS_MIN_WINDOW_WIDTH_LOGICAL, BUTTON_GAP_LOGICAL,
    BUTTON_HEIGHT_LOGICAL, BUTTON_RIGHT_MARGIN_LOGICAL, BUTTON_TOP_MARGIN_LOGICAL,
    BUTTON_WIDTH_LOGICAL, CONTROL_BAR_BOTTOM_MARGIN_LOGICAL, CONTROL_BAR_BUTTON_ROW_HEIGHT_LOGICAL,
    CONTROL_BAR_HEIGHT_LOGICAL, CONTROL_BAR_MEDIUM_MIN_WIDTH_LOGICAL,
    CONTROL_BAR_NARROW_MIN_WIDTH_LOGICAL, CONTROL_BAR_NORMAL_MIN_WIDTH_LOGICAL,
    CONTROL_BAR_PADDING_X_LOGICAL, CONTROL_BAR_ROW_GAP_LOGICAL,
    CONTROL_BAR_SEEK_ROW_HEIGHT_LOGICAL, CONTROL_BAR_SMALL_MIN_WIDTH_LOGICAL,
    CONTROL_BAR_TOP_PADDING_LOGICAL, CONTROL_BUTTON_GAP_LOGICAL, CONTROL_BUTTON_WIDTH_LOGICAL,
    JUMP_TO_LIVE_WIDTH_LOGICAL, LIVE_BADGE_WIDTH_LOGICAL, MAX_VOLUME_PERCENT,
    POPOVER_GAP_ABOVE_BAR_LOGICAL, POPOVER_GAP_BELOW_TITLE_LOGICAL, POPOVER_MAX_VISIBLE_ITEMS,
    POPOVER_MIN_VISIBLE_ITEMS, POPOVER_PADDING_Y_LOGICAL, POPOVER_ROW_HEIGHT_LOGICAL,
    POPOVER_SCROLLBAR_MARGIN_LOGICAL, POPOVER_SCROLLBAR_RESERVED_WIDTH_LOGICAL,
    POPOVER_SCROLLBAR_TEXT_GAP_LOGICAL, POPOVER_SCROLLBAR_WIDTH_LOGICAL,
    POPOVER_SETTINGS_ROOT_MAX_VISIBLE_ITEMS, POPOVER_SETTINGS_WIDTH_LOGICAL,
    POPOVER_SPEED_WIDTH_LOGICAL, POPOVER_SUBTITLE_MAX_WIDTH_LOGICAL, RESIZE_CORNER_LOGICAL,
    RESIZE_SIDE_BOTTOM_LOGICAL, RESIZE_TOP_LOGICAL, RIGHT_CLICK_SLOP_LOGICAL,
    SEEK_PILL_HEADROOM_LOGICAL, SEEK_SKIP_SECONDS, SKIP_BUTTON_WIDTH_LOGICAL,
    STATUS_BADGE_HEADROOM_LOGICAL, STATUS_BADGE_HEIGHT_LOGICAL, STATUS_BADGE_WIDTH_LOGICAL,
    TITLE_BAR_HEIGHT_LOGICAL, TITLE_BUTTON_GAP_LOGICAL, TITLE_LEFT_MARGIN_LOGICAL,
    TITLE_MIN_WINDOW_WIDTH_LOGICAL, VOLUME_LABEL_WIDTH_LOGICAL, VOLUME_TRACK_WIDTH_LOGICAL,
};
pub use popover::{
    build_popover_item_ids, build_popover_visual_key, format_subtitle_track_label,
    format_subtitle_track_label_for_lang, selected_popover_item, PopoverData, PopoverOverlayCache,
    PopoverVisibleItem, PopoverVisualKey, SPEED_PRESETS,
};
pub use raster::{measure_text_width, truncate_title_with_ellipsis};
pub use title_bar::{
    TitleBarOverlayCache, TitleBarVisualKey, TITLE_BAR_BG_ALPHA_BOTTOM, TITLE_BAR_BG_ALPHA_TOP,
};

/// ラスタライズ済みオーバーレイ画像への借用ビュー。
#[derive(Debug, Clone, Copy)]
pub struct RenderedOverlay<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
    pub revision: u64,
}

/// 1 フレーム分のオーバーレイ視覚キー組（上端・下端・ポップオーバー）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OverlayFrameVisualKeys {
    pub title_bar: Option<TitleBarVisualKey>,
    pub control_bar: Option<ControlBarVisualKey>,
    pub popover: Option<PopoverVisualKey>,
}

#[cfg(test)]
mod tests;
