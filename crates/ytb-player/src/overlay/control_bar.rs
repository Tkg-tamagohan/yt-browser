//! 下部コントロールバーの量子化視覚キー、時刻フォーマット、RGBA8 ラスタライズ、および差分キャッシュ。

use fontdue::Font;

use crate::model::{OverlayLang, OverlaySponsorSegment, PlaybackStatusBadge};
use crate::subtitle::shared_system_font_for_overlay;

use super::layout::{
    compute_control_bar_layout, compute_status_badge_placement, control_bar_badge_headroom_px,
    control_bar_headroom_px, ControlBarLayout, ControlWidget, PopoverKind, StatusBadgeSlot,
    MAX_VOLUME_PERCENT,
};
use super::raster::{
    draw_camera_icon, draw_circle_sdf, draw_fullscreen_icon, draw_gear_icon, draw_pause_icon,
    draw_play_icon, draw_rounded_rect_sdf, draw_text_in_box, draw_volume_icon, measure_text_width,
    truncate_title_with_ellipsis, TextAlign,
};
use super::RenderedOverlay;

/// 下部コントロールバー背景縦グラデーション上端アルファ（純白背景上で `JumpToLive` 最小 4.55:1）。
pub const CONTROL_BAR_BG_ALPHA_TOP: f32 = 0.68;
/// 下部コントロールバー背景縦グラデーション下端アルファ。
pub const CONTROL_BAR_BG_ALPHA_BOTTOM: f32 = 0.90;
/// ライブ状態ドット（`LIVE` バッジおよび狭幅時の `JumpToLive`）の赤色。
const LIVE_DOT_RGBA: [f32; 4] = [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.98];
/// 静的状態バッジ背景色 `rgba(18, 18, 22, 0.92)`。
pub const STATUS_BADGE_BG_RGBA: [f32; 4] = [18.0 / 255.0, 18.0 / 255.0, 22.0 / 255.0, 0.92];
/// 静的状態バッジ（エラー）前景色 `rgba(248, 113, 113, 1.0)`（白背景合成時 5.52:1）。
pub const STATUS_BADGE_ERROR_TEXT_RGBA: [f32; 4] =
    [248.0 / 255.0, 113.0 / 255.0, 113.0 / 255.0, 1.0];
/// 静的状態バッジ（再接続中）前景色 `rgba(251, 191, 36, 1.0)`（白背景合成時 9.15:1）。
pub const STATUS_BADGE_RECONNECTING_TEXT_RGBA: [f32; 4] =
    [251.0 / 255.0, 191.0 / 255.0, 36.0 / 255.0, 1.0];
/// 静的状態バッジ（バッファ中）前景色 `rgba(245, 245, 250, 0.98)`（白背景合成時 13.55:1）。
pub const STATUS_BADGE_BUFFERING_TEXT_RGBA: [f32; 4] =
    [245.0 / 255.0, 245.0 / 255.0, 250.0 / 255.0, 0.98];

/// ホバー時刻ピルとシークバーつまみの縦配置幾何（描画クアッド上端基準・物理 px）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SeekPillGeometry {
    pub headroom_px: u32,
    pub pill_y: f32,
    pub pill_h: f32,
    pub track_center_y: f32,
    pub thumb_top_normal: f32,
    pub thumb_top_active: f32,
}

/// ホバー時刻ピル表示時の透明ヘッドルームとピル・つまみの縦位置を単一ソースで算出する。
pub fn compute_seek_hover_pill_geometry(
    scale_milli: u32,
    surface_height: u32,
    bar_height_px: u32,
    track_y_in_bar_px: f32,
    track_h_px: f32,
) -> SeekPillGeometry {
    let scale = (f64::from(scale_milli) / 1000.0).max(0.25);
    let s = scale as f32;
    let headroom_px = control_bar_headroom_px(scale, surface_height, bar_height_px);
    let track_center_y = headroom_px as f32 + track_y_in_bar_px + track_h_px * 0.5;
    let thumb_r_normal = (4.0 * s).max(3.0);
    let thumb_r_active = (5.5 * s).max(4.0);
    let thumb_top_normal = track_center_y - thumb_r_normal;
    let thumb_top_active = track_center_y - thumb_r_active;
    let min_clearance = 2.0 * s;
    let target_gap = min_clearance + 1.0;
    let pill_h = (13.0 * s).max(11.0);
    let max_pill_y_with_target = thumb_top_active - target_gap - pill_h;
    let max_pill_y_min_clearance = thumb_top_active - min_clearance - pill_h;
    let pill_y = if max_pill_y_with_target >= 0.0 {
        max_pill_y_with_target
    } else {
        max_pill_y_min_clearance.max(0.0)
    };
    SeekPillGeometry {
        headroom_px,
        pill_y,
        pill_h,
        track_center_y,
        thumb_top_normal,
        thumb_top_active,
    }
}

fn effective_control_bar_headroom_breakdown(key: &ControlBarVisualKey) -> (u32, u32) {
    let scale = (f64::from(key.scale_milli) / 1000.0).max(0.25);
    let avail = key.surface_height.saturating_sub(key.bar_height_px);
    let want_badge = if key.status_badge != PlaybackStatusBadge::None {
        let logical_w = f64::from(key.surface_width) / scale;
        let logical_h = f64::from(key.surface_height) / scale;
        let has_hour = key.position_sec >= 3600 || key.duration_sec.unwrap_or(0) >= 3600;
        compute_control_bar_layout((logical_w, logical_h), key.is_live, has_hour)
            .and_then(|layout| compute_status_badge_placement(&layout))
            .is_some_and(|placement| placement.slot == StatusBadgeSlot::AboveBar)
    } else {
        false
    };
    let badge_headroom = if want_badge {
        control_bar_badge_headroom_px(scale, key.surface_height, key.bar_height_px).min(avail)
    } else {
        0
    };
    let seek_headroom =
        if !key.is_live && key.hover_preview_sec.is_some() && key.hover_x_px.is_some() {
            control_bar_headroom_px(scale, key.surface_height, key.bar_height_px)
                .min(avail.saturating_sub(badge_headroom))
        } else {
            0
        };
    (badge_headroom, seek_headroom)
}

/// 表示言語とフォントの全グリフ収録有無に応じて状態バッジのラベルを解決する。
/// 日本語表示時にグリフが欠落している場合のみ収録確認済みの英語ラベルへ切り替える。
pub(super) fn resolve_status_badge_label_with(
    badge: PlaybackStatusBadge,
    lang: OverlayLang,
    mut has_glyph: impl FnMut(char) -> bool,
) -> Option<&'static str> {
    let primary = match lang {
        OverlayLang::Ja => badge.label()?,
        OverlayLang::En => badge.fallback_label()?,
    };
    if primary
        .chars()
        .all(|ch| ch.is_whitespace() || has_glyph(ch))
    {
        return Some(primary);
    }
    if lang == OverlayLang::Ja {
        let fallback = badge.fallback_label()?;
        if fallback
            .chars()
            .all(|ch| ch.is_whitespace() || has_glyph(ch))
        {
            return Some(fallback);
        }
    }
    None
}

pub(super) fn resolve_status_badge_label(
    badge: PlaybackStatusBadge,
    lang: OverlayLang,
    font: &Font,
) -> Option<&'static str> {
    resolve_status_badge_label_with(badge, lang, |ch| font.lookup_glyph_index(ch) != 0)
}

/// 下部シークバー上に描画する量子化済み SponsorBlock 区間帯 1 本（Issue #747）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ControlBarSponsorBand {
    pub start_px: u32,
    pub width_px: u32,
    pub color_rgb: u32,
}

/// 下部コントロールバー描画内容の一意キー（量子化済み）。
/// 生の `f64` を持たず、視覚的に変化したときのみ CPU ラスタライズと GPU 転送を行う。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlBarVisualKey {
    pub surface_width: u32,
    pub surface_height: u32,
    pub bar_height_px: u32,
    pub scale_milli: u32,
    pub lang: OverlayLang,
    pub paused: bool,
    pub is_live: bool,
    pub position_sec: u64,
    pub duration_sec: Option<u64>,
    pub seek_fill_px: u32,
    pub hover_preview_sec: Option<u64>,
    pub hover_x_px: Option<u32>,
    pub sponsor_bands: Vec<ControlBarSponsorBand>,
    pub hover_sponsor_label: Option<String>,
    pub volume_percent: u16,
    pub muted: bool,
    pub open_popover: Option<PopoverKind>,
    pub fullscreen: bool,
    pub hovered_widget: Option<ControlWidget>,
    pub pressed_widget: Option<ControlWidget>,
    pub seeking: bool,
    pub status_badge: PlaybackStatusBadge,
}

/// SponsorBlock 区間をシークバーの物理ピクセル幅へ量子化し、元スライスのインデックスと組で返す。
pub fn quantize_sponsor_bands_with_indices(
    segments: &[OverlaySponsorSegment],
    duration: Option<f64>,
    track_width_px: f64,
    scale: f64,
) -> Vec<(ControlBarSponsorBand, usize)> {
    let Some(dur) = duration.filter(|d| d.is_finite() && *d > 0.0) else {
        return Vec::new();
    };
    if !track_width_px.is_finite() || track_width_px <= 0.0 {
        return Vec::new();
    }
    let track_w_u32 = track_width_px.floor() as u32;
    if track_w_u32 == 0 {
        return Vec::new();
    }
    let effective_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let min_w = (2.0 * effective_scale).round().max(2.0) as u32;
    let clamped_min_w = min_w.min(track_w_u32);
    let mut bands = Vec::with_capacity(segments.len());
    for (idx, seg) in segments.iter().enumerate() {
        if !seg.start.is_finite() || !seg.end.is_finite() {
            continue;
        }
        let s = seg.start.clamp(0.0, dur);
        let e = seg.end.clamp(0.0, dur);
        if e <= s {
            continue;
        }
        let mut start_px = ((s / dur) * f64::from(track_w_u32))
            .floor()
            .clamp(0.0, f64::from(track_w_u32)) as u32;
        let end_px = ((e / dur) * f64::from(track_w_u32))
            .ceil()
            .clamp(0.0, f64::from(track_w_u32)) as u32;
        let raw_w = end_px.saturating_sub(start_px);
        let width_px = raw_w.max(clamped_min_w).min(track_w_u32);
        if start_px + width_px > track_w_u32 {
            start_px = track_w_u32.saturating_sub(width_px);
        }
        if width_px == 0 {
            continue;
        }
        bands.push((
            ControlBarSponsorBand {
                start_px,
                width_px,
                color_rgb: seg.color_rgb & 0x00FF_FFFF,
            },
            idx,
        ));
    }
    bands
}

/// ホバー時刻または最小幅拡大された視覚帯にヒットする SponsorBlock ラベルを返す。
/// 正確な時刻一致（`seg.start <= t && t <= seg.end`）を優先し、未一致時はトラック左端からの
/// 物理ピクセル相対位置（`floor((pos_x_logical - track.x) * scale)`）で視覚帯ヒットへフォールバックする。
pub fn resolve_hover_sponsor_label(
    segments: &[OverlaySponsorSegment],
    indexed_bands: &[(ControlBarSponsorBand, usize)],
    preview_sec_f64: f64,
    hover_rel_x_px: Option<u32>,
) -> Option<String> {
    if preview_sec_f64.is_finite() {
        if let Some(seg) = segments.iter().find(|seg| {
            seg.start.is_finite()
                && seg.end.is_finite()
                && seg.start < seg.end
                && seg.start <= preview_sec_f64
                && preview_sec_f64 <= seg.end
        }) {
            return Some(seg.label.clone());
        }
    }
    let rel_x = hover_rel_x_px?;
    for &(band, seg_idx) in indexed_bands {
        let band_end = band.start_px.saturating_add(band.width_px);
        if rel_x >= band.start_px && rel_x < band_end {
            if let Some(seg) = segments.get(seg_idx) {
                return Some(seg.label.clone());
            }
        }
    }
    None
}

/// 経過秒数を 1 秒単位へ量子化する。
pub fn quantize_position_sec(position: f64) -> u64 {
    if position.is_finite() && position > 0.0 {
        position.floor() as u64
    } else {
        0
    }
}

/// 総尺を 1 秒単位へ量子化する。
pub fn quantize_duration_sec(duration: Option<f64>) -> Option<u64> {
    duration
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(|d| d.floor() as u64)
}

/// 音量を 1% 単位（0..=130）へ量子化する。
pub fn quantize_volume_percent(volume: f64) -> u16 {
    if volume.is_finite() {
        volume.round().clamp(0.0, MAX_VOLUME_PERCENT) as u16
    } else {
        0
    }
}

/// 再生速度を 0.01 倍単位へ量子化する。
pub fn quantize_speed_centi(speed: f64) -> u16 {
    if speed.is_finite() && speed > 0.0 {
        (speed * 100.0).round().clamp(1.0, 1000.0) as u16
    } else {
        100
    }
}

/// 0.01 倍単位の速度値から表示ラベル（例: `1x`, `1.25x`, `0.5x`）を生成する。
pub fn format_speed_label(speed_centi: u16) -> String {
    if speed_centi.is_multiple_of(100) {
        format!("{}x", speed_centi / 100)
    } else if speed_centi.is_multiple_of(10) {
        format!("{}.{}x", speed_centi / 100, (speed_centi % 100) / 10)
    } else {
        format!("{}.{:02}x", speed_centi / 100, speed_centi % 100)
    }
}

/// シークバーの塗り幅を 1 物理ピクセル単位へ量子化する。
pub fn quantize_seek_fill_px(position: f64, duration: Option<f64>, track_width_px: f64) -> u32 {
    if !position.is_finite() || !track_width_px.is_finite() || track_width_px <= 0.0 {
        return 0;
    }
    let Some(dur) = duration.filter(|d| d.is_finite() && *d > 0.0) else {
        return 0;
    };
    let ratio = (position / dur).clamp(0.0, 1.0);
    (ratio * track_width_px).round().clamp(0.0, track_width_px) as u32
}

/// 秒数を `MM:SS` または `H:MM:SS` へフォーマットする。
pub fn format_timestamp_seconds(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// 経過時刻と任意総尺の表示文字列を組み立てる。
pub fn format_time_display(position_sec: u64, duration_sec: Option<u64>) -> String {
    match duration_sec {
        Some(dur) => format!(
            "{} / {}",
            format_timestamp_seconds(position_sec),
            format_timestamp_seconds(dur)
        ),
        None => format_timestamp_seconds(position_sec),
    }
}

/// 静的ベース層（背景グラデーション・下段ボタン群・ライブ表示）のキャッシュキー。
/// 59:59 → 1:00:00 遷移時のレイアウト幅変化を反映するため `has_hour` を必ず含める。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ControlBarStaticKey {
    surface_width: u32,
    surface_height: u32,
    bar_height_px: u32,
    scale_milli: u32,
    paused: bool,
    is_live: bool,
    has_hour: bool,
    volume_percent: u16,
    muted: bool,
    lang: OverlayLang,
    settings_active: bool,
    fullscreen: bool,
    hovered_static_widget: Option<ControlWidget>,
    pressed_static_widget: Option<ControlWidget>,
    status_badge: PlaybackStatusBadge,
    font_ready: bool,
}

impl ControlBarStaticKey {
    fn from_visual_key(key: &ControlBarVisualKey, font_ready: bool) -> Self {
        let has_hour = key.position_sec >= 3600 || key.duration_sec.unwrap_or(0) >= 3600;
        Self {
            surface_width: key.surface_width,
            surface_height: key.surface_height,
            bar_height_px: key.bar_height_px,
            scale_milli: key.scale_milli,
            paused: key.paused,
            is_live: key.is_live,
            has_hour,
            volume_percent: key.volume_percent,
            muted: key.muted,
            lang: key.lang,
            settings_active: key.open_popover.is_some(),
            fullscreen: key.fullscreen,
            // SeekTrack のホバー・押下は動的シークバーのみに効くため静的キーから除外する
            hovered_static_widget: key
                .hovered_widget
                .filter(|w| *w != ControlWidget::SeekTrack),
            pressed_static_widget: key
                .pressed_widget
                .filter(|w| *w != ControlWidget::SeekTrack),
            status_badge: key.status_badge,
            font_ready,
        }
    }
}

/// 下部コントロールバーの RGBA8 CPU ラスタライズ結果と静的/動的差分キャッシュを保持する。
#[derive(Debug, Default)]
pub struct ControlBarOverlayCache {
    last_key: Option<ControlBarVisualKey>,
    last_font_ready: bool,
    last_static_key: Option<ControlBarStaticKey>,
    static_rgba: Vec<u8>,
    dynamic_bottom_row: usize,
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    revision: u64,
    rasterize_count: u64,
    static_rasterize_count: u64,
}

impl ControlBarOverlayCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 累計再ラスタライズ回数を返す（キャッシュ検証用）。
    pub fn rasterize_count(&self) -> u64 {
        self.rasterize_count
    }

    /// 静的ベース層の累計再ラスタライズ回数を返す（静的/動的分離のテスト検証用）。
    #[cfg(test)]
    pub(crate) fn static_rasterize_count(&self) -> u64 {
        self.static_rasterize_count
    }

    /// 最後に描画した視覚キーを返す。
    pub fn last_key(&self) -> Option<&ControlBarVisualKey> {
        self.last_key.as_ref()
    }

    /// キーが一致すればキャッシュを返し、変化時のみ RGBA8 バッファを再生成して `revision` を進める。
    pub fn ensure_rendered(&mut self, key: ControlBarVisualKey) -> Option<RenderedOverlay<'_>> {
        self.ensure_rendered_impl(std::borrow::Cow::Owned(key))
    }

    /// 参照渡し版。キャッシュ命中時はキーを複製せず既存バッファを返す。
    pub fn ensure_rendered_ref(
        &mut self,
        key: &ControlBarVisualKey,
    ) -> Option<RenderedOverlay<'_>> {
        self.ensure_rendered_impl(std::borrow::Cow::Borrowed(key))
    }

    fn ensure_rendered_impl(
        &mut self,
        key: std::borrow::Cow<'_, ControlBarVisualKey>,
    ) -> Option<RenderedOverlay<'_>> {
        if key.surface_width == 0 || key.bar_height_px == 0 {
            return None;
        }
        let font = shared_system_font_for_overlay();
        let font_ready = font.is_some();
        if self.last_key.as_ref() == Some(key.as_ref())
            && self.last_font_ready == font_ready
            && !self.rgba.is_empty()
        {
            crate::model::perf_stages::record_overlay_cache_hit();
            return Some(RenderedOverlay {
                width: self.width,
                height: self.height,
                rgba: &self.rgba,
                revision: self.revision,
            });
        }
        let raster_started = crate::model::perf_stages::start();
        let width = key.surface_width;
        let base_height = key.bar_height_px;
        let (badge_headroom_px, seek_headroom_px) =
            effective_control_bar_headroom_breakdown(key.as_ref());
        let headroom_px = badge_headroom_px + seek_headroom_px;
        let total_height = base_height + headroom_px;
        let base_byte_len = width as usize * base_height as usize * 4;
        let headroom_bytes = width as usize * headroom_px as usize * 4;
        let total_byte_len = headroom_bytes + base_byte_len;
        let static_key = ControlBarStaticKey::from_visual_key(key.as_ref(), font_ready);

        let static_rebuilt = self.last_static_key.as_ref() != Some(&static_key)
            || self.static_rgba.len() != base_byte_len;
        let rgba_resized = self.rgba.len() != total_byte_len;

        if static_rebuilt {
            self.static_rgba.resize(base_byte_len, 0);
            self.dynamic_bottom_row =
                rasterize_control_bar_static(&mut self.static_rgba, key.as_ref(), font.as_deref());
            self.last_static_key = Some(static_key);
            self.static_rasterize_count += 1;
        }

        if static_rebuilt || rgba_resized {
            self.rgba.resize(total_byte_len, 0);
            if headroom_bytes > 0 {
                self.rgba[..headroom_bytes].fill(0);
            }
            self.rgba[headroom_bytes..].copy_from_slice(&self.static_rgba);
        } else {
            // ホバー時刻ピル・狭幅バッジ消去時の残像を防ぐため、ヘッドルーム全体を透明化し、
            // ベースバー内の動的変更行帯を静的ベース RGBA から丸ごと復元する。
            if headroom_bytes > 0 {
                self.rgba[..headroom_bytes].fill(0);
            }
            if !key.is_live {
                let restore_rows = (self.dynamic_bottom_row + 1).min(base_height as usize);
                let restore_bytes = restore_rows * width as usize * 4;
                self.rgba[headroom_bytes..headroom_bytes + restore_bytes]
                    .copy_from_slice(&self.static_rgba[..restore_bytes]);
            }
        }

        if !key.is_live {
            rasterize_control_bar_dynamic(
                &mut self.rgba,
                key.as_ref(),
                font.as_deref(),
                badge_headroom_px,
                seek_headroom_px,
            );
        }
        if key.status_badge != PlaybackStatusBadge::None && badge_headroom_px > 0 {
            rasterize_status_badge_above_bar(
                &mut self.rgba,
                key.as_ref(),
                font.as_deref(),
                badge_headroom_px,
            );
        }

        crate::model::perf_stages::record_overlay_raster(raster_started);
        self.width = width;
        self.height = total_height;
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

/// VOD 動的要素（シークバー・つまみ・ホバー時刻ピル・時刻テキスト）が描画し得る最下行インデックスを返す。
fn compute_dynamic_bottom_row(
    h: usize,
    scale: f64,
    bar_top: f64,
    layout: &ControlBarLayout,
) -> usize {
    if h == 0 {
        return 0;
    }
    let s = scale as f32;
    let mut max_bottom = 0usize;
    if let Some(track_rect) = layout.seek_track_rect {
        let ty = ((track_rect.y - bar_top) * scale) as f32;
        let th = (track_rect.height * scale) as f32;
        let max_thumb_r = (5.5 * s).max(4.0);
        let thumb_bottom = ty + th * 0.5 + max_thumb_r + 1.5;
        let seek_track_bottom = (ty + th).max(thumb_bottom).ceil().max(0.0) as usize + 1;
        max_bottom = max_bottom.max(seek_track_bottom);
    }
    if let Some(time_rect) = layout.time_rect {
        let time_y = ((time_rect.y - bar_top) * scale) as f32;
        let time_h = (time_rect.height * scale) as f32;
        let font_size = (11.5 * s).clamp(9.5, 28.0);
        let text_bottom_f = (time_y + time_h).max(time_y + (time_h + font_size) * 0.5);
        let time_text_bottom = text_bottom_f.ceil().max(0.0) as usize + 2;
        max_bottom = max_bottom.max(time_text_bottom);
    }
    max_bottom.min(h.saturating_sub(1))
}

/// 静的ベース層（背景縦グラデーション・下段ボタン群・音量表示・ライブ上段要素）を描画し、
/// 動的再描画時に復元すべき行帯の終端行インデックスを返す。
fn rasterize_control_bar_static(
    buf: &mut [u8],
    key: &ControlBarVisualKey,
    font: Option<&Font>,
) -> usize {
    let w = key.surface_width as usize;
    let h = key.bar_height_px as usize;
    let scale = (key.scale_milli as f64 / 1000.0).max(0.25);
    let logical_w = key.surface_width as f64 / scale;
    let logical_h = key.surface_height as f64 / scale;
    let s = scale as f32;

    // 1) 背景縦グラデーション: 上端 rgba(12, 12, 14, 0.68) -> 下端 rgba(12, 12, 14, 0.90)
    let denom = h.saturating_sub(1).max(1) as f32;
    for y in 0..h {
        let t = y as f32 / denom;
        let alpha = ((CONTROL_BAR_BG_ALPHA_TOP * (1.0 - t) + CONTROL_BAR_BG_ALPHA_BOTTOM * t)
            * 255.0)
            .round() as u8;
        let row = &mut buf[y * w * 4..(y + 1) * w * 4];
        let pixel = [12, 12, 14, alpha];
        for px in row.as_chunks_mut::<4>().0 {
            *px = pixel;
        }
    }

    let has_hour = key.position_sec >= 3600 || key.duration_sec.unwrap_or(0) >= 3600;
    let Some(layout) = compute_control_bar_layout((logical_w, logical_h), key.is_live, has_hour)
    else {
        return 0;
    };
    let bar_top = layout.bar_rect.y;
    let dynamic_bottom_row = compute_dynamic_bottom_row(h, scale, bar_top, &layout);

    // 2) ライブ時のみ上段（非活性レール・LIVE バッジ）を静的ベースへ描画
    if key.is_live {
        if let Some(track_rect) = layout.seek_track_rect {
            let tx = (track_rect.x * scale) as f32;
            let ty = ((track_rect.y - bar_top) * scale) as f32;
            let tw = (track_rect.width * scale) as f32;
            let th = (track_rect.height * scale) as f32;
            let rail_h = (3.5 * s).max(2.0);
            let rail_y = ty + (th - rail_h) * 0.5;
            let rail_r = rail_h * 0.5;
            draw_rounded_rect_sdf(
                buf,
                w,
                h,
                tx,
                rail_y,
                tw,
                rail_h,
                rail_r,
                [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.45],
            );
        }

        if let Some(badge_rect) = layout.live_badge_rect {
            let bx = (badge_rect.x * scale) as f32;
            let by = ((badge_rect.y - bar_top) * scale) as f32;
            let bw = (badge_rect.width * scale) as f32;
            let bh = (badge_rect.height * scale) as f32;
            let dot_r = (3.5 * s).max(2.5);
            draw_circle_sdf(
                buf,
                w,
                h,
                bx + dot_r + 2.0 * s,
                by + bh * 0.5,
                dot_r,
                LIVE_DOT_RGBA,
            );
            if let Some(font) = font {
                let font_size = (11.5 * s).clamp(9.5, 28.0);
                draw_text_in_box(
                    buf,
                    w,
                    h,
                    font,
                    "LIVE",
                    font_size,
                    bx + dot_r * 2.0 + 5.0 * s,
                    by,
                    (bw - (dot_r * 2.0 + 5.0 * s)).max(0.0),
                    bh,
                    TextAlign::Left,
                    [245.0 / 255.0, 245.0 / 255.0, 250.0 / 255.0, 0.96],
                );
            }
        }
    }

    // 3) ウィジェット描画（下段ボタン群 + 音量スライダー + ライブ先頭へボタン）
    for item in &layout.widgets {
        let rx0 = (item.rect.x * scale) as f32;
        let ry0 = ((item.rect.y - bar_top) * scale) as f32;
        let rw = (item.rect.width * scale) as f32;
        let rh = (item.rect.height * scale) as f32;
        let hovered = key.hovered_widget == Some(item.widget);
        let pressed = key.pressed_widget == Some(item.widget);

        match item.widget {
            ControlWidget::SeekTrack => {}
            ControlWidget::JumpToLive => {
                let bg = if pressed {
                    [220.0 / 255.0, 38.0 / 255.0, 38.0 / 255.0, 0.96]
                } else if hovered {
                    [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.92]
                } else {
                    [1.0, 1.0, 1.0, 0.16]
                };
                draw_rounded_rect_sdf(buf, w, h, rx0, ry0, rw, rh, 4.0 * s, bg);
                let (text_x, text_w) = if layout.jump_to_live_shows_dot {
                    let dot_r = (3.0 * s).max(2.0);
                    let dot_cx = rx0 + 6.0 * s + dot_r;
                    let dot_cy = ry0 + rh * 0.5;
                    let dot_color = if pressed || hovered {
                        [1.0, 1.0, 1.0, 0.98]
                    } else {
                        LIVE_DOT_RGBA
                    };
                    draw_circle_sdf(buf, w, h, dot_cx, dot_cy, dot_r, dot_color);
                    let tx = dot_cx + dot_r + 3.0 * s;
                    (tx, (rx0 + rw - 3.0 * s - tx).max(0.0))
                } else {
                    (rx0 + 3.0 * s, (rw - 6.0 * s).max(0.0))
                };
                if let Some(font) = font {
                    let font_size = (11.0 * s).clamp(9.0, 26.0);
                    let jump_label = match key.lang {
                        OverlayLang::Ja => "ライブ先頭へ",
                        OverlayLang::En => "Jump to Live",
                    };
                    draw_text_in_box(
                        buf,
                        w,
                        h,
                        font,
                        jump_label,
                        font_size,
                        text_x,
                        ry0,
                        text_w,
                        rh,
                        TextAlign::Center,
                        [1.0, 1.0, 1.0, 0.98],
                    );
                }
            }
            ControlWidget::PlayPause
            | ControlWidget::Mute
            | ControlWidget::Screenshot
            | ControlWidget::Fullscreen => {
                if pressed {
                    draw_rounded_rect_sdf(
                        buf,
                        w,
                        h,
                        rx0,
                        ry0,
                        rw,
                        rh,
                        4.0 * s,
                        [1.0, 1.0, 1.0, 0.24],
                    );
                } else if hovered {
                    draw_rounded_rect_sdf(
                        buf,
                        w,
                        h,
                        rx0,
                        ry0,
                        rw,
                        rh,
                        4.0 * s,
                        [1.0, 1.0, 1.0, 0.14],
                    );
                }
                let icon_color = if hovered || pressed {
                    [1.0, 1.0, 1.0, 0.98]
                } else {
                    [238.0 / 255.0, 238.0 / 255.0, 244.0 / 255.0, 0.92]
                };
                let cx = rx0 + rw * 0.5;
                let cy = ry0 + rh * 0.5;
                match item.widget {
                    ControlWidget::PlayPause => {
                        if key.paused {
                            draw_play_icon(buf, w, h, cx, cy, s, icon_color);
                        } else {
                            draw_pause_icon(buf, w, h, cx, cy, s, icon_color);
                        }
                    }
                    ControlWidget::Mute => {
                        draw_volume_icon(
                            buf,
                            w,
                            h,
                            cx,
                            cy,
                            s,
                            key.muted,
                            key.volume_percent,
                            icon_color,
                        );
                    }
                    ControlWidget::Screenshot => {
                        draw_camera_icon(buf, w, h, cx, cy, s, icon_color);
                    }
                    ControlWidget::Fullscreen => {
                        draw_fullscreen_icon(buf, w, h, cx, cy, s, key.fullscreen, icon_color);
                    }
                    _ => {}
                }
            }
            ControlWidget::VolumeTrack => {
                let rail_h = if hovered || pressed {
                    (4.5 * s).max(3.0)
                } else {
                    (3.5 * s).max(2.0)
                };
                let rail_y = ry0 + (rh - rail_h) * 0.5;
                let rail_r = rail_h * 0.5;
                draw_rounded_rect_sdf(
                    buf,
                    w,
                    h,
                    rx0,
                    rail_y,
                    rw,
                    rail_h,
                    rail_r,
                    [1.0, 1.0, 1.0, 0.26],
                );
                let effective_vol = if key.muted {
                    0.0
                } else {
                    (f64::from(key.volume_percent) / MAX_VOLUME_PERCENT).clamp(0.0, 1.0)
                };
                let fill_w = (rw as f64 * effective_vol) as f32;
                if fill_w > 0.0 {
                    draw_rounded_rect_sdf(
                        buf,
                        w,
                        h,
                        rx0,
                        rail_y,
                        fill_w,
                        rail_h,
                        rail_r,
                        [1.0, 1.0, 1.0, 0.94],
                    );
                }
                let thumb_r = if hovered || pressed {
                    (5.0 * s).max(3.5)
                } else {
                    (4.0 * s).max(3.0)
                };
                draw_circle_sdf(
                    buf,
                    w,
                    h,
                    (rx0 + fill_w).clamp(rx0, rx0 + rw),
                    ry0 + rh * 0.5,
                    thumb_r,
                    if key.muted {
                        [190.0 / 255.0, 190.0 / 255.0, 198.0 / 255.0, 0.85]
                    } else {
                        [1.0, 1.0, 1.0, 0.98]
                    },
                );
            }
            ControlWidget::SkipBack | ControlWidget::SkipForward => {
                if pressed {
                    draw_rounded_rect_sdf(
                        buf,
                        w,
                        h,
                        rx0,
                        ry0,
                        rw,
                        rh,
                        4.0 * s,
                        [1.0, 1.0, 1.0, 0.24],
                    );
                } else if hovered {
                    draw_rounded_rect_sdf(
                        buf,
                        w,
                        h,
                        rx0,
                        ry0,
                        rw,
                        rh,
                        4.0 * s,
                        [1.0, 1.0, 1.0, 0.14],
                    );
                }
                if let Some(font) = font {
                    let label = if item.widget == ControlWidget::SkipBack {
                        "-5s"
                    } else {
                        "+5s"
                    };
                    let font_size = (10.5 * s).clamp(9.0, 24.0);
                    let color = if hovered || pressed {
                        [1.0, 1.0, 1.0, 0.98]
                    } else {
                        [236.0 / 255.0, 236.0 / 255.0, 242.0 / 255.0, 0.90]
                    };
                    draw_text_in_box(
                        buf,
                        w,
                        h,
                        font,
                        label,
                        font_size,
                        rx0,
                        ry0,
                        rw,
                        rh,
                        TextAlign::Center,
                        color,
                    );
                }
            }
            ControlWidget::SettingsButton => {
                let active = key.open_popover.is_some();
                if pressed || active {
                    draw_rounded_rect_sdf(
                        buf,
                        w,
                        h,
                        rx0,
                        ry0,
                        rw,
                        rh,
                        4.0 * s,
                        [1.0, 1.0, 1.0, 0.24],
                    );
                } else if hovered {
                    draw_rounded_rect_sdf(
                        buf,
                        w,
                        h,
                        rx0,
                        ry0,
                        rw,
                        rh,
                        4.0 * s,
                        [1.0, 1.0, 1.0, 0.14],
                    );
                }
                let icon_color = if active || hovered || pressed {
                    [1.0, 1.0, 1.0, 0.98]
                } else {
                    [238.0 / 255.0, 238.0 / 255.0, 244.0 / 255.0, 0.90]
                };
                draw_gear_icon(buf, w, h, rx0 + rw * 0.5, ry0 + rh * 0.5, s, icon_color);
            }
        }
    }

    // 4) 音量パーセント数値
    if let (Some(vol_rect), Some(font)) = (layout.volume_label_rect, font) {
        let label = format!("{}%", key.volume_percent);
        let font_size = (11.5 * s).clamp(9.5, 28.0);
        let color = if key.muted {
            [175.0 / 255.0, 175.0 / 255.0, 185.0 / 255.0, 0.72]
        } else {
            [236.0 / 255.0, 236.0 / 255.0, 242.0 / 255.0, 0.92]
        };
        draw_text_in_box(
            buf,
            w,
            h,
            font,
            &label,
            font_size,
            (vol_rect.x * scale) as f32,
            ((vol_rect.y - bar_top) * scale) as f32,
            (vol_rect.width * scale) as f32,
            (vol_rect.height * scale) as f32,
            TextAlign::Left,
            color,
        );
    }

    if key.status_badge != PlaybackStatusBadge::None {
        draw_status_badge(
            buf,
            w,
            h,
            &layout,
            bar_top,
            scale,
            key.status_badge,
            key.lang,
            font,
            StatusBadgeSlot::StaticRow2,
            0.0,
        );
    }

    dynamic_bottom_row
}

fn status_badge_text_rgba(badge: PlaybackStatusBadge) -> [f32; 4] {
    match badge {
        PlaybackStatusBadge::Error => STATUS_BADGE_ERROR_TEXT_RGBA,
        PlaybackStatusBadge::Reconnecting => STATUS_BADGE_RECONNECTING_TEXT_RGBA,
        PlaybackStatusBadge::Buffering => STATUS_BADGE_BUFFERING_TEXT_RGBA,
        PlaybackStatusBadge::None => STATUS_BADGE_BUFFERING_TEXT_RGBA,
    }
}

/// 静的状態バッジ（アニメーションなし）を `StaticRow2`（静的層）または `AboveBar`（上端外透明帯）へ描画する。
#[allow(clippy::too_many_arguments)]
fn draw_status_badge(
    buf: &mut [u8],
    w: usize,
    h: usize,
    layout: &ControlBarLayout,
    bar_top: f64,
    scale: f64,
    badge: PlaybackStatusBadge,
    lang: OverlayLang,
    font: Option<&Font>,
    target_slot: StatusBadgeSlot,
    base_bar_y_offset_px: f32,
) {
    let Some(placement) = compute_status_badge_placement(layout) else {
        return;
    };
    if placement.slot != target_slot {
        return;
    }
    let rect = placement.rect;
    let s = scale as f32;
    let bx = (rect.x * scale) as f32;
    let by = (((rect.y - bar_top) * scale) as f32 + base_bar_y_offset_px).max(0.0);
    let bw = (rect.width * scale) as f32;
    let bh = (rect.height * scale) as f32;
    let fg = status_badge_text_rgba(badge);

    draw_rounded_rect_sdf(
        buf,
        w,
        h,
        bx,
        by,
        bw,
        bh,
        (bh * 0.5).max(3.0 * s),
        STATUS_BADGE_BG_RGBA,
    );

    let pad_x = (7.0 * s).max(4.0);
    let dot_r = (3.0 * s).max(2.0);
    let dot_cx = bx + pad_x + dot_r;
    draw_circle_sdf(buf, w, h, dot_cx, by + bh * 0.5, dot_r, fg);

    if let Some(font) = font {
        if let Some(label) = resolve_status_badge_label(badge, lang, font) {
            let font_size = (10.5 * s).clamp(9.0, 24.0);
            let text_x = dot_cx + dot_r + (4.0 * s).max(2.0);
            let text_w = (bx + bw - pad_x * 0.7 - text_x).max(0.0);
            draw_text_in_box(
                buf,
                w,
                h,
                font,
                label,
                font_size,
                text_x,
                by,
                text_w,
                bh,
                TextAlign::Center,
                fg,
            );
        }
    }
}

fn rasterize_status_badge_above_bar(
    buf: &mut [u8],
    key: &ControlBarVisualKey,
    font: Option<&Font>,
    badge_headroom_px: u32,
) {
    let w = key.surface_width as usize;
    let h = badge_headroom_px as usize;
    let scale = (key.scale_milli as f64 / 1000.0).max(0.25);
    let logical_w = key.surface_width as f64 / scale;
    let logical_h = key.surface_height as f64 / scale;
    let has_hour = key.position_sec >= 3600 || key.duration_sec.unwrap_or(0) >= 3600;
    let Some(layout) = compute_control_bar_layout((logical_w, logical_h), key.is_live, has_hour)
    else {
        return;
    };
    draw_status_badge(
        buf,
        w,
        h,
        &layout,
        layout.bar_rect.y,
        scale,
        key.status_badge,
        key.lang,
        font,
        StatusBadgeSlot::AboveBar,
        badge_headroom_px as f32,
    );
}

/// 動的レイヤ（VOD のシークバー・つまみ・ホバー時刻ピル・経過/総尺テキスト）のみを描画する。
fn seek_hover_pill_geometry_for_key(
    key: &ControlBarVisualKey,
    badge_headroom_px: u32,
    ty_in_bar: f32,
    th: f32,
) -> SeekPillGeometry {
    compute_seek_hover_pill_geometry(
        key.scale_milli,
        key.surface_height.saturating_sub(badge_headroom_px),
        key.bar_height_px,
        ty_in_bar,
        th,
    )
}

fn rasterize_control_bar_dynamic(
    buf: &mut [u8],
    key: &ControlBarVisualKey,
    font: Option<&Font>,
    badge_headroom_px: u32,
    seek_headroom_px: u32,
) {
    let w = key.surface_width as usize;
    let total_headroom_px = badge_headroom_px + seek_headroom_px;
    let h = (key.bar_height_px + total_headroom_px) as usize;
    let y_off = total_headroom_px as f32;
    let scale = (key.scale_milli as f64 / 1000.0).max(0.25);
    let logical_w = key.surface_width as f64 / scale;
    let logical_h = key.surface_height as f64 / scale;
    let s = scale as f32;

    let has_hour = key.position_sec >= 3600 || key.duration_sec.unwrap_or(0) >= 3600;
    let Some(layout) = compute_control_bar_layout((logical_w, logical_h), false, has_hour) else {
        return;
    };
    let bar_top = layout.bar_rect.y;

    if let Some(track_rect) = layout.seek_track_rect {
        let tx = (track_rect.x * scale) as f32;
        let ty_in_bar = ((track_rect.y - bar_top) * scale) as f32;
        let ty = ty_in_bar + y_off;
        let tw = (track_rect.width * scale) as f32;
        let th = (track_rect.height * scale) as f32;
        let active_seek = key.seeking
            || key.hovered_widget == Some(ControlWidget::SeekTrack)
            || key.pressed_widget == Some(ControlWidget::SeekTrack);
        let rail_h = if active_seek {
            (5.0 * s).max(3.0)
        } else {
            (3.5 * s).max(2.0)
        };
        let rail_y = ty + (th - rail_h) * 0.5;
        let rail_r = rail_h * 0.5;

        draw_rounded_rect_sdf(
            buf,
            w,
            h,
            tx,
            rail_y,
            tw,
            rail_h,
            rail_r,
            [1.0, 1.0, 1.0, 0.28],
        );
        let fill_w = (key.seek_fill_px as f32).clamp(0.0, tw);
        if fill_w > 0.0 {
            draw_rounded_rect_sdf(
                buf,
                w,
                h,
                tx,
                rail_y,
                fill_w,
                rail_h,
                rail_r,
                [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.96],
            );
        }
        // SponsorBlock 区間色帯（赤進捗バーの上、白つまみの下）
        for band in &key.sponsor_bands {
            let bx = tx + band.start_px as f32;
            let bw = (band.width_px as f32).min((tx + tw - bx).max(0.0));
            if bw <= 0.0 {
                continue;
            }
            let r = (bw * 0.5).min(rail_r);
            let cr = ((band.color_rgb >> 16) & 0xFF) as f32 / 255.0;
            let cg = ((band.color_rgb >> 8) & 0xFF) as f32 / 255.0;
            let cb = (band.color_rgb & 0xFF) as f32 / 255.0;
            draw_rounded_rect_sdf(buf, w, h, bx, rail_y, bw, rail_h, r, [cr, cg, cb, 0.95]);
        }
        if key.duration_sec.is_some() {
            let thumb_r = if active_seek {
                (5.5 * s).max(4.0)
            } else {
                (4.0 * s).max(3.0)
            };
            draw_circle_sdf(
                buf,
                w,
                h,
                (tx + fill_w).clamp(tx, tx + tw),
                ty + th * 0.5,
                thumb_r,
                [1.0, 1.0, 1.0, 0.98],
            );
        }
        // ホバー時刻プレビュー（VOD のみ・透明ヘッドルームでつまみとの縦重なりをゼロ化）
        if let (Some(preview_sec), Some(hover_x_px), Some(font)) =
            (key.hover_preview_sec, key.hover_x_px, font)
        {
            let geom = seek_hover_pill_geometry_for_key(key, badge_headroom_px, ty_in_bar, th);
            let raw_label = match key.hover_sponsor_label.as_deref() {
                Some(lbl) => format!("{} · {}", format_timestamp_seconds(preview_sec), lbl),
                None => format_timestamp_seconds(preview_sec),
            };
            let font_size = (10.5 * s).clamp(9.0, 24.0);
            let pad_x = (5.0 * s).max(3.0);
            let max_pill_w = (w as f32 - 4.0).max(0.0);
            let max_text_w = (max_pill_w - pad_x * 2.0).max(0.0);
            let label = truncate_title_with_ellipsis(font, &raw_label, font_size, max_text_w);
            let label_w = measure_text_width(font, &label, font_size);
            let pill_w = (label_w + pad_x * 2.0).min(max_pill_w);
            let pill_h = geom.pill_h;
            let pill_x =
                (hover_x_px as f32 - pill_w * 0.5).clamp(2.0, (w as f32 - pill_w - 2.0).max(2.0));
            let pill_y = (badge_headroom_px as f32 + geom.pill_y).max(badge_headroom_px as f32);
            draw_rounded_rect_sdf(
                buf,
                w,
                h,
                pill_x,
                pill_y,
                pill_w,
                pill_h,
                3.0 * s,
                [18.0 / 255.0, 18.0 / 255.0, 22.0 / 255.0, 0.92],
            );
            draw_text_in_box(
                buf,
                w,
                h,
                font,
                &label,
                font_size,
                pill_x + pad_x,
                pill_y,
                (pill_w - pad_x * 2.0).max(0.0),
                pill_h,
                TextAlign::Center,
                [245.0 / 255.0, 245.0 / 255.0, 250.0 / 255.0, 0.98],
            );
        }
    }

    if let (Some(time_rect), Some(font)) = (layout.time_rect, font) {
        let text = if layout.show_duration {
            format_time_display(key.position_sec, key.duration_sec)
        } else {
            format_timestamp_seconds(key.position_sec)
        };
        let font_size = (11.5 * s).clamp(9.5, 28.0);
        draw_text_in_box(
            buf,
            w,
            h,
            font,
            &text,
            font_size,
            (time_rect.x * scale) as f32,
            ((time_rect.y - bar_top) * scale) as f32 + y_off,
            (time_rect.width * scale) as f32,
            (time_rect.height * scale) as f32,
            TextAlign::Right,
            [236.0 / 255.0, 236.0 / 255.0, 242.0 / 255.0, 0.94],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PR-13: 低高さ・狭幅で `AboveBar` 状態バッジが表示される場合、ホバー時刻ピルのヘッドルーム算出で
    /// `badge_headroom_px` を差し引き、つまみとの縦重なりを防ぐことを検証する。
    #[test]
    fn pr13_seek_hover_pill_does_not_overlap_thumb_with_above_bar_badge_at_low_height() {
        let key = ControlBarVisualKey {
            surface_width: 300,
            surface_height: 100,
            bar_height_px: 64,
            scale_milli: 1000,
            lang: OverlayLang::Ja,
            position_sec: 10,
            duration_sec: Some(120),
            seek_fill_px: 20,
            hover_preview_sec: Some(30),
            hover_x_px: Some(80),
            sponsor_bands: Vec::new(),
            hover_sponsor_label: None,
            is_live: false,
            paused: false,
            muted: false,
            volume_percent: 100,
            fullscreen: false,
            status_badge: PlaybackStatusBadge::Buffering,
            hovered_widget: Some(ControlWidget::SeekTrack),
            pressed_widget: None,
            seeking: false,
            open_popover: None,
        };
        let scale = f64::from(key.scale_milli) / 1000.0;
        let logical_w = f64::from(key.surface_width) / scale;
        let logical_h = f64::from(key.surface_height) / scale;
        let layout = compute_control_bar_layout((logical_w, logical_h), false, false)
            .expect("control bar layout should exist");
        let track_rect = layout.seek_track_rect.expect("seek track should exist");
        let ty_in_bar = ((track_rect.y - layout.bar_rect.y) * scale) as f32;
        let th = (track_rect.height * scale) as f32;

        let (badge_headroom_px, seek_headroom_px) = effective_control_bar_headroom_breakdown(&key);
        let unconstrained_seek_headroom =
            control_bar_headroom_px(scale, key.surface_height, key.bar_height_px);
        assert!(badge_headroom_px > 0, "AboveBar badge headroom expected");
        assert!(
            seek_headroom_px < unconstrained_seek_headroom,
            "low height should constrain seek headroom below {unconstrained_seek_headroom}, got {seek_headroom_px}"
        );

        let geom = seek_hover_pill_geometry_for_key(&key, badge_headroom_px, ty_in_bar, th);
        assert_eq!(geom.headroom_px, seek_headroom_px);

        let s = scale as f32;
        let thumb_r_active = (5.5 * s).max(4.0);
        let actual_thumb_top_active =
            (badge_headroom_px + seek_headroom_px) as f32 + ty_in_bar + th * 0.5 - thumb_r_active;
        let fixed_pill_bottom = badge_headroom_px as f32 + geom.pill_y + geom.pill_h;
        assert!(
            fixed_pill_bottom <= actual_thumb_top_active,
            "pill bottom {fixed_pill_bottom} overlaps thumb top {actual_thumb_top_active}"
        );

        // 修正前の第 2 引数（`badge_headroom_px` 未減算）では同じ条件で重なることを確認する。
        let unfixed = compute_seek_hover_pill_geometry(
            key.scale_milli,
            key.surface_height,
            key.bar_height_px,
            ty_in_bar,
            th,
        );
        let unfixed_pill_bottom = badge_headroom_px as f32 + unfixed.pill_y + unfixed.pill_h;
        assert!(
            unfixed_pill_bottom > actual_thumb_top_active,
            "expected pre-fix geometry ({unfixed_pill_bottom}) to overlap thumb top ({actual_thumb_top_active})"
        );
    }

    fn live_bar_key(
        width: u32,
        hovered: Option<ControlWidget>,
        pressed: Option<ControlWidget>,
    ) -> ControlBarVisualKey {
        ControlBarVisualKey {
            surface_width: width,
            surface_height: 200,
            bar_height_px: 64,
            scale_milli: 1000,
            lang: OverlayLang::Ja,
            position_sec: 0,
            duration_sec: None,
            seek_fill_px: 0,
            hover_preview_sec: None,
            hover_x_px: None,
            sponsor_bands: Vec::new(),
            hover_sponsor_label: None,
            is_live: true,
            paused: false,
            muted: false,
            volume_percent: 100,
            fullscreen: false,
            status_badge: PlaybackStatusBadge::None,
            hovered_widget: hovered,
            pressed_widget: pressed,
            seeking: false,
            open_popover: None,
        }
    }

    fn sample_rgba(rendered: &RenderedOverlay<'_>, x: usize, y: usize) -> [u8; 4] {
        let idx = (y * rendered.width as usize + x) * 4;
        [
            rendered.rgba[idx],
            rendered.rgba[idx + 1],
            rendered.rgba[idx + 2],
            rendered.rgba[idx + 3],
        ]
    }

    /// UX-B-11: 幅 < 280 px で `LIVE` バッジ非表示時は `JumpToLive` 内に赤ドットを描画し、
    /// 幅 >= 280 px ではドットを描画しないこと、およびホバー/押下時は白ドットで視認性を保つこと。
    #[test]
    fn ux_b_11_jump_to_live_draws_red_dot_only_when_live_badge_is_hidden() {
        let mut cache = ControlBarOverlayCache::new();

        // 1) 狭幅 (240 px): LIVE バッジなし・赤ドットあり
        let narrow_key = live_bar_key(240, None, None);
        let narrow_layout =
            compute_control_bar_layout((240.0, 200.0), true, false).expect("narrow live layout");
        assert!(narrow_layout.live_badge_rect.is_none());
        assert!(narrow_layout.jump_to_live_shows_dot);
        let narrow_jump = narrow_layout
            .widget_rect(ControlWidget::JumpToLive)
            .expect("JumpToLive rect");
        let dot_x = (narrow_jump.x + 9.0).round() as usize;
        let dot_y =
            (narrow_jump.y - narrow_layout.bar_rect.y + narrow_jump.height * 0.5).round() as usize;
        let narrow_rendered = cache.ensure_rendered(narrow_key).expect("narrow render");
        let dot_px = sample_rgba(&narrow_rendered, dot_x, dot_y);
        assert!(
            dot_px[0] > dot_px[1].saturating_add(80) && dot_px[0] > dot_px[2].saturating_add(80),
            "expected red live dot at ({dot_x}, {dot_y}), got {dot_px:?}"
        );

        // 2) 境界幅 279 px → ドットあり / 280 px → LIVE バッジあり・ドットなし
        let w279 = compute_control_bar_layout((279.0, 200.0), true, false).expect("279 layout");
        assert!(w279.live_badge_rect.is_none());
        assert!(w279.jump_to_live_shows_dot);

        let w280_layout =
            compute_control_bar_layout((280.0, 200.0), true, false).expect("280 layout");
        assert!(w280_layout.live_badge_rect.is_some());
        assert!(!w280_layout.jump_to_live_shows_dot);
        let w280_jump = w280_layout
            .widget_rect(ControlWidget::JumpToLive)
            .expect("280 JumpToLive rect");
        let w280_dot_x = (w280_jump.x + 9.0).round() as usize;
        let w280_dot_y =
            (w280_jump.y - w280_layout.bar_rect.y + w280_jump.height * 0.5).round() as usize;
        let w280_rendered = cache
            .ensure_rendered(live_bar_key(280, None, None))
            .expect("280 render");
        let no_dot_px = sample_rgba(&w280_rendered, w280_dot_x, w280_dot_y);
        assert!(
            no_dot_px[0].abs_diff(no_dot_px[1]) < 20 && no_dot_px[0].abs_diff(no_dot_px[2]) < 20,
            "expected neutral button background without dot at 280px, got {no_dot_px:?}"
        );

        // 3) 狭幅ホバー時は背景が赤くなるため白ドットでコントラストを保つこと
        let hover_rendered = cache
            .ensure_rendered(live_bar_key(240, Some(ControlWidget::JumpToLive), None))
            .expect("hover render");
        let hover_dot_px = sample_rgba(&hover_rendered, dot_x, dot_y);
        assert!(
            hover_dot_px[0] > 230 && hover_dot_px[1] > 230 && hover_dot_px[2] > 230,
            "expected white dot on hovered red button, got {hover_dot_px:?}"
        );
    }
}
