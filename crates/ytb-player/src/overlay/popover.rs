//! 再生速度・字幕トラック選択ポップオーバーの視覚キー構築、RGBA8 ラスタライズ、および差分キャッシュ。

use fontdue::Font;

use crate::model::{OverlaySubTrack, SidSelection};
use crate::subtitle::shared_system_font_for_overlay;

use super::control_bar::{format_speed_label, quantize_speed_centi};
use super::layout::{
    effective_overlay_scale, quantize_scale_milli, PopoverItemId, PopoverKind, PopoverLayout,
    POPOVER_PADDING_Y_LOGICAL, POPOVER_ROW_HEIGHT_LOGICAL, POPOVER_SCROLLBAR_MARGIN_LOGICAL,
    POPOVER_SCROLLBAR_TEXT_GAP_LOGICAL, POPOVER_SCROLLBAR_WIDTH_LOGICAL,
};
use super::raster::{
    draw_checkmark_icon, draw_rounded_rect_sdf, draw_text_in_box, truncate_title_with_ellipsis,
    TextAlign,
};
use super::RenderedOverlay;

/// 再生速度ポップオーバーのプリセット一覧（`ytb-gpui` の速度一覧と一致）。
pub const SPEED_PRESETS: &[f64] = &[0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

/// 字幕トラックの表示ラベルを生成する（自動生成字幕は `(自動)` を付与して区別する）。
pub fn format_subtitle_track_label(track: &OverlaySubTrack) -> String {
    let lang = track.language.trim();
    if lang.is_empty() {
        if track.automatic {
            format!("トラック {} (自動)", track.id)
        } else {
            format!("トラック {}", track.id)
        }
    } else if track.automatic {
        format!("{lang} (自動)")
    } else {
        lang.to_string()
    }
}

/// ポップオーバー種別と字幕トラック一覧から全アイテム ID 一覧を構築する。
pub fn build_popover_item_ids(
    kind: PopoverKind,
    sub_tracks: &[OverlaySubTrack],
) -> Vec<PopoverItemId> {
    match kind {
        PopoverKind::Speed => SPEED_PRESETS
            .iter()
            .map(|&s| PopoverItemId::Speed(quantize_speed_centi(s)))
            .collect(),
        PopoverKind::Subtitle => {
            let mut ids = Vec::with_capacity(sub_tracks.len() + 2);
            ids.push(PopoverItemId::SubtitleNo);
            ids.push(PopoverItemId::SubtitleAuto);
            for track in sub_tracks {
                ids.push(PopoverItemId::SubtitleTrack(track.id));
            }
            ids
        }
    }
}

/// 現在の再生速度または `SidSelection` に対応する選択済みポップオーバー項目を返す。
pub fn selected_popover_item(
    kind: PopoverKind,
    speed_centi: u16,
    sid: SidSelection,
) -> Option<PopoverItemId> {
    match kind {
        PopoverKind::Speed => SPEED_PRESETS
            .iter()
            .map(|&s| quantize_speed_centi(s))
            .min_by_key(|&preset| preset.abs_diff(speed_centi))
            .filter(|&preset| preset.abs_diff(speed_centi) <= 1)
            .map(PopoverItemId::Speed),
        PopoverKind::Subtitle => Some(match sid {
            SidSelection::No => PopoverItemId::SubtitleNo,
            SidSelection::Auto => PopoverItemId::SubtitleAuto,
            SidSelection::Track(id) => PopoverItemId::SubtitleTrack(id),
        }),
    }
}

/// ポップオーバー内に現在可視表示される 1 行分の視覚情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopoverVisibleItem {
    pub id: PopoverItemId,
    pub label: String,
    pub selected: bool,
}

/// ポップオーバー描画内容の一意キー（可視行のみを保持して比較コストを有界化する）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopoverVisualKey {
    pub kind: PopoverKind,
    pub x_px: i32,
    pub y_px: i32,
    pub width_px: u32,
    pub height_px: u32,
    pub scale_milli: u32,
    pub total_items: usize,
    pub scroll_offset: usize,
    pub items: Vec<PopoverVisibleItem>,
    pub hovered_item: Option<PopoverItemId>,
    pub pressed_item: Option<PopoverItemId>,
}

/// 計算済み `PopoverLayout` と現在状態から `PopoverVisualKey` を構築する。
#[allow(clippy::too_many_arguments)]
pub fn build_popover_visual_key(
    layout: &PopoverLayout,
    surface_width: u32,
    surface_height: u32,
    scale: f64,
    speed_centi: u16,
    sid: SidSelection,
    sub_tracks: &[OverlaySubTrack],
    hovered_item: Option<PopoverItemId>,
    pressed_item: Option<PopoverItemId>,
) -> Option<PopoverVisualKey> {
    if surface_width == 0 || surface_height == 0 || layout.items.is_empty() {
        return None;
    }
    let scale_milli = quantize_scale_milli(scale);
    let scale = effective_overlay_scale(scale);
    let x_px = (layout.rect.x * scale)
        .round()
        .clamp(0.0, surface_width.saturating_sub(1) as f64) as i32;
    let y_px = (layout.rect.y * scale)
        .round()
        .clamp(0.0, surface_height.saturating_sub(1) as f64) as i32;
    let max_w = (surface_width as i32 - x_px).max(0) as f64;
    let max_h = (surface_height as i32 - y_px).max(0) as f64;
    let width_px = (layout.rect.width * scale).round().clamp(0.0, max_w) as u32;
    let height_px = (layout.rect.height * scale).round().clamp(0.0, max_h) as u32;
    if width_px == 0 || height_px == 0 {
        return None;
    }

    let selected = selected_popover_item(layout.kind, speed_centi, sid);
    let mut visible_items = Vec::with_capacity(layout.items.len());
    for item in &layout.items {
        let label = match item.id {
            PopoverItemId::Speed(centi) => format_speed_label(centi),
            PopoverItemId::SubtitleNo => "なし".to_string(),
            PopoverItemId::SubtitleAuto => "自動".to_string(),
            PopoverItemId::SubtitleTrack(id) => sub_tracks
                .iter()
                .find(|t| t.id == id)
                .map(format_subtitle_track_label)
                .unwrap_or_else(|| format!("トラック {id}")),
        };
        visible_items.push(PopoverVisibleItem {
            id: item.id,
            label,
            selected: selected == Some(item.id),
        });
    }

    Some(PopoverVisualKey {
        kind: layout.kind,
        x_px,
        y_px,
        width_px,
        height_px,
        scale_milli,
        total_items: layout.total_items,
        scroll_offset: layout.scroll_offset,
        items: visible_items,
        hovered_item,
        pressed_item,
    })
}

/// ポップオーバーの RGBA8 CPU ラスタライズ結果と差分キャッシュを保持する。
#[derive(Debug, Default)]
pub struct PopoverOverlayCache {
    last_key: Option<PopoverVisualKey>,
    last_font_ready: bool,
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    revision: u64,
    rasterize_count: u64,
}

impl PopoverOverlayCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 累計再ラスタライズ回数を返す（キャッシュ検証用）。
    pub fn rasterize_count(&self) -> u64 {
        self.rasterize_count
    }

    /// 最後に描画した視覚キーを返す。
    pub fn last_key(&self) -> Option<&PopoverVisualKey> {
        self.last_key.as_ref()
    }

    /// キーが一致すればキャッシュを返し、変化時のみ RGBA8 バッファを再生成して `revision` を進める。
    pub fn ensure_rendered(&mut self, key: PopoverVisualKey) -> Option<RenderedOverlay<'_>> {
        self.ensure_rendered_impl(std::borrow::Cow::Owned(key))
    }

    /// 参照渡し版。キャッシュ命中時は `PopoverVisualKey` のクローンなしで既存バッファを返す。
    pub fn ensure_rendered_ref(&mut self, key: &PopoverVisualKey) -> Option<RenderedOverlay<'_>> {
        self.ensure_rendered_impl(std::borrow::Cow::Borrowed(key))
    }

    fn ensure_rendered_impl(
        &mut self,
        key: std::borrow::Cow<'_, PopoverVisualKey>,
    ) -> Option<RenderedOverlay<'_>> {
        if key.width_px == 0 || key.height_px == 0 || key.items.is_empty() {
            return None;
        }
        let font = shared_system_font_for_overlay();
        let font_ready = font.is_some();
        if self.last_key.as_ref() == Some(key.as_ref())
            && self.last_font_ready == font_ready
            && !self.rgba.is_empty()
        {
            return Some(RenderedOverlay {
                width: self.width,
                height: self.height,
                rgba: &self.rgba,
                revision: self.revision,
            });
        }
        let width = key.width_px;
        let height = key.height_px;
        let byte_len = width as usize * height as usize * 4;
        self.rgba.resize(byte_len, 0);
        rasterize_popover(&mut self.rgba, key.as_ref(), font.as_deref());
        self.width = width;
        self.height = height;
        self.revision = self.revision.wrapping_add(1).max(1);
        self.rasterize_count += 1;
        self.last_font_ready = font_ready;
        self.last_key = Some(key.into_owned());
        Some(RenderedOverlay {
            width: self.width,
            height: self.height,
            rgba: &self.rgba,
            revision: self.revision,
        })
    }
}

fn rasterize_popover(buf: &mut [u8], key: &PopoverVisualKey, font: Option<&Font>) {
    buf.fill(0);
    let w = key.width_px as usize;
    let h = key.height_px as usize;
    let scale = (key.scale_milli as f64 / 1000.0).max(0.25);
    let s = scale as f32;

    // 1) 角丸ダークパネル背景 + 細線枠
    let radius = (6.0 * s).min(w as f32 * 0.25).min(h as f32 * 0.25);
    draw_rounded_rect_sdf(
        buf,
        w,
        h,
        0.0,
        0.0,
        w as f32,
        h as f32,
        radius,
        [1.0, 1.0, 1.0, 0.16],
    );
    let border = (1.0 * s).max(1.0);
    if (w as f32) > border * 2.0 && (h as f32) > border * 2.0 {
        draw_rounded_rect_sdf(
            buf,
            w,
            h,
            border,
            border,
            w as f32 - border * 2.0,
            h as f32 - border * 2.0,
            (radius - border).max(1.0),
            [20.0 / 255.0, 20.0 / 255.0, 24.0 / 255.0, 0.95],
        );
    }

    let pad_y = (POPOVER_PADDING_Y_LOGICAL * scale) as f32;
    let row_h = (POPOVER_ROW_HEIGHT_LOGICAL * scale) as f32;
    let visible_count = key.items.len();
    let has_scrollbar = key.total_items > visible_count && visible_count > 0;
    let sb_w = (POPOVER_SCROLLBAR_WIDTH_LOGICAL * scale) as f32;
    let sb_margin = (POPOVER_SCROLLBAR_MARGIN_LOGICAL * scale) as f32;
    let sb_x = (w as f32 - sb_margin - sb_w).max(0.0);

    // 2) スクロールバー（全件数 > 可視件数のときのみ右端へ描画）
    if has_scrollbar {
        let track_y = pad_y + 2.0 * s;
        let track_h = (h as f32 - track_y * 2.0).max(8.0 * s);
        let sb_r = sb_w * 0.5;
        draw_rounded_rect_sdf(
            buf,
            w,
            h,
            sb_x,
            track_y,
            sb_w,
            track_h,
            sb_r,
            [1.0, 1.0, 1.0, 0.10],
        );
        let max_scroll = key.total_items.saturating_sub(visible_count).max(1);
        let ratio = (visible_count as f32 / key.total_items as f32).clamp(0.05, 1.0);
        let thumb_h = (track_h * ratio).max(14.0 * s).min(track_h);
        let scroll_t =
            (key.scroll_offset.min(max_scroll) as f32 / max_scroll as f32).clamp(0.0, 1.0);
        let thumb_y = track_y + (track_h - thumb_h) * scroll_t;
        draw_rounded_rect_sdf(
            buf,
            w,
            h,
            sb_x,
            thumb_y,
            sb_w,
            thumb_h,
            sb_r,
            [1.0, 1.0, 1.0, 0.52],
        );
    }

    // 3) 可視アイテム行の描画（ホバー / 押下 / 選択チェックマーク / 末尾 … 省略）
    let font_size = (12.0 * s).clamp(10.0, 28.0);
    let row_x = 4.0 * s;
    let content_right = if has_scrollbar {
        (sb_x - (POPOVER_SCROLLBAR_TEXT_GAP_LOGICAL * scale) as f32).max(row_x)
    } else {
        (w as f32 - 4.0 * s).max(row_x)
    };
    let row_w = (content_right - row_x).max(0.0);

    for (idx, item) in key.items.iter().enumerate() {
        let row_y = pad_y + idx as f32 * row_h;
        let hovered = key.hovered_item == Some(item.id);
        let pressed = key.pressed_item == Some(item.id);

        if pressed {
            draw_rounded_rect_sdf(
                buf,
                w,
                h,
                row_x,
                row_y + 1.0 * s,
                row_w,
                (row_h - 2.0 * s).max(2.0),
                4.0 * s,
                [1.0, 1.0, 1.0, 0.24],
            );
        } else if hovered {
            draw_rounded_rect_sdf(
                buf,
                w,
                h,
                row_x,
                row_y + 1.0 * s,
                row_w,
                (row_h - 2.0 * s).max(2.0),
                4.0 * s,
                [1.0, 1.0, 1.0, 0.14],
            );
        } else if item.selected {
            draw_rounded_rect_sdf(
                buf,
                w,
                h,
                row_x,
                row_y + 1.0 * s,
                row_w,
                (row_h - 2.0 * s).max(2.0),
                4.0 * s,
                [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.22],
            );
        }

        if item.selected {
            draw_checkmark_icon(
                buf,
                w,
                h,
                row_x + 11.0 * s,
                row_y + row_h * 0.5,
                s,
                [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.98],
            );
        }

        if let Some(font) = font {
            let text_x = row_x + 22.0 * s;
            let text_w = (content_right - text_x - 6.0 * s).max(0.0);
            if text_w > 0.0 {
                let display = truncate_title_with_ellipsis(font, &item.label, font_size, text_w);
                let text_color = if item.selected || hovered || pressed {
                    [1.0, 1.0, 1.0, 0.98]
                } else {
                    [228.0 / 255.0, 228.0 / 255.0, 236.0 / 255.0, 0.92]
                };
                draw_text_in_box(
                    buf,
                    w,
                    h,
                    font,
                    &display,
                    font_size,
                    text_x,
                    row_y,
                    text_w,
                    row_h,
                    TextAlign::Left,
                    text_color,
                );
            }
        }
    }
}
