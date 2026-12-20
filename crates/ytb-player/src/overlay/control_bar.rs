//! 下部コントロールバーの量子化視覚キー、時刻フォーマット、RGBA8 ラスタライズ、および差分キャッシュ。

use fontdue::Font;

use crate::subtitle::shared_system_font_for_overlay;

use super::layout::{
    compute_control_bar_layout, ControlBarLayout, ControlWidget, PopoverKind, MAX_VOLUME_PERCENT,
};
use super::raster::{
    draw_circle_sdf, draw_fullscreen_icon, draw_pause_icon, draw_play_icon, draw_rounded_rect_sdf,
    draw_subtitle_icon, draw_text_in_box, draw_volume_icon, measure_text_width, TextAlign,
};
use super::RenderedOverlay;

/// 下部コントロールバー描画内容の一意キー（量子化済み）。
/// 生の `f64` を持たず、視覚的に変化したときのみ CPU ラスタライズと GPU 転送を行う。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlBarVisualKey {
    pub surface_width: u32,
    pub surface_height: u32,
    pub bar_height_px: u32,
    pub scale_milli: u32,
    pub paused: bool,
    pub is_live: bool,
    pub position_sec: u64,
    pub duration_sec: Option<u64>,
    pub seek_fill_px: u32,
    pub hover_preview_sec: Option<u64>,
    pub hover_x_px: Option<u32>,
    pub volume_percent: u16,
    pub muted: bool,
    pub speed_centi: u16,
    pub subtitle_active: bool,
    pub open_popover: Option<PopoverKind>,
    pub fullscreen: bool,
    pub hovered_widget: Option<ControlWidget>,
    pub pressed_widget: Option<ControlWidget>,
    pub seeking: bool,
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
    speed_centi: u16,
    subtitle_active: bool,
    open_popover: Option<PopoverKind>,
    fullscreen: bool,
    hovered_static_widget: Option<ControlWidget>,
    pressed_static_widget: Option<ControlWidget>,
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
            speed_centi: key.speed_centi,
            subtitle_active: key.subtitle_active,
            open_popover: key.open_popover,
            fullscreen: key.fullscreen,
            // SeekTrack のホバー・押下は動的シークバーのみに効くため静的キーから除外する
            hovered_static_widget: key
                .hovered_widget
                .filter(|w| *w != ControlWidget::SeekTrack),
            pressed_static_widget: key
                .pressed_widget
                .filter(|w| *w != ControlWidget::SeekTrack),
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
        let height = key.bar_height_px;
        let byte_len = width as usize * height as usize * 4;
        let static_key = ControlBarStaticKey::from_visual_key(key.as_ref(), font_ready);

        let static_rebuilt = self.last_static_key.as_ref() != Some(&static_key)
            || self.static_rgba.len() != byte_len
            || self.rgba.len() != byte_len;

        if static_rebuilt {
            self.static_rgba.resize(byte_len, 0);
            self.dynamic_bottom_row =
                rasterize_control_bar_static(&mut self.static_rgba, key.as_ref(), font.as_deref());
            self.rgba.resize(byte_len, 0);
            self.rgba.copy_from_slice(&self.static_rgba);
            self.last_static_key = Some(static_key);
            self.static_rasterize_count += 1;
        } else if !key.is_live {
            // ホバー時刻ピル消去時の残像を防ぐため、動的変更行帯（0..=max(seek_track_bottom, time_text_bottom)）
            // を静的ベース RGBA から丸ごと復元してから動的要素を再描画する。
            let restore_rows = (self.dynamic_bottom_row + 1).min(height as usize);
            let restore_bytes = restore_rows * width as usize * 4;
            self.rgba[..restore_bytes].copy_from_slice(&self.static_rgba[..restore_bytes]);
        }

        if !key.is_live {
            rasterize_control_bar_dynamic(&mut self.rgba, key.as_ref(), font.as_deref());
        }

        crate::model::perf_stages::record_overlay_raster(raster_started);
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
        let pill_y = (1.0 * s).max(0.0);
        let pill_h = (13.0 * s).clamp(11.0, (ty + th * 0.5 - 2.0).max(11.0));
        let pill_bottom = pill_y + pill_h + 1.5;
        let seek_track_bottom =
            (ty + th).max(thumb_bottom).max(pill_bottom).ceil().max(0.0) as usize + 1;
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

    // 1) 背景縦グラデーション: 上端ほぼ透明 -> 下端 rgba(12, 12, 14, 215/255 ≈ 0.84)
    let denom = h.saturating_sub(1).max(1) as f32;
    for y in 0..h {
        let t = y as f32 / denom;
        let alpha = ((0.10 * (1.0 - t) + (215.0 / 255.0) * t) * 255.0).round() as u8;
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
                [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.98],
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
                if let Some(font) = font {
                    let font_size = (11.0 * s).clamp(9.0, 26.0);
                    draw_text_in_box(
                        buf,
                        w,
                        h,
                        font,
                        "ライブ先頭へ",
                        font_size,
                        rx0 + 3.0 * s,
                        ry0,
                        (rw - 6.0 * s).max(0.0),
                        rh,
                        TextAlign::Center,
                        [1.0, 1.0, 1.0, 0.98],
                    );
                }
            }
            ControlWidget::PlayPause | ControlWidget::Mute | ControlWidget::Fullscreen => {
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
            ControlWidget::SpeedButton => {
                let active = key.open_popover == Some(PopoverKind::Speed);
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
                if let Some(font) = font {
                    let label = format_speed_label(key.speed_centi);
                    let font_size = (11.0 * s).clamp(9.0, 26.0);
                    let color = if active || hovered || pressed || key.speed_centi != 100 {
                        [1.0, 1.0, 1.0, 0.98]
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
                        rx0,
                        ry0,
                        rw,
                        rh,
                        TextAlign::Center,
                        color,
                    );
                }
            }
            ControlWidget::SubtitleButton => {
                let active = key.open_popover == Some(PopoverKind::Subtitle);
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
                let icon_color = if active || hovered || pressed || key.subtitle_active {
                    [1.0, 1.0, 1.0, 0.98]
                } else {
                    [238.0 / 255.0, 238.0 / 255.0, 244.0 / 255.0, 0.90]
                };
                draw_subtitle_icon(
                    buf,
                    w,
                    h,
                    rx0 + rw * 0.5,
                    ry0 + rh * 0.5,
                    s,
                    key.subtitle_active,
                    icon_color,
                );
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

    dynamic_bottom_row
}

/// 動的レイヤ（VOD のシークバー・つまみ・ホバー時刻ピル・経過/総尺テキスト）のみを描画する。
fn rasterize_control_bar_dynamic(buf: &mut [u8], key: &ControlBarVisualKey, font: Option<&Font>) {
    let w = key.surface_width as usize;
    let h = key.bar_height_px as usize;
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
        let ty = ((track_rect.y - bar_top) * scale) as f32;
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
        // ホバー時刻プレビュー（VOD のみ）
        if let (Some(preview_sec), Some(hover_x_px), Some(font)) =
            (key.hover_preview_sec, key.hover_x_px, font)
        {
            let label = format_timestamp_seconds(preview_sec);
            let font_size = (10.5 * s).clamp(9.0, 24.0);
            let label_w = measure_text_width(font, &label, font_size);
            let pad_x = (5.0 * s).max(3.0);
            let pill_w = (label_w + pad_x * 2.0).min(w as f32);
            let pill_h = (13.0 * s).clamp(11.0, (ty + th * 0.5 - 2.0).max(11.0));
            let pill_x =
                (hover_x_px as f32 - pill_w * 0.5).clamp(2.0, (w as f32 - pill_w - 2.0).max(2.0));
            let pill_y = (1.0 * s).max(0.0);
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
                pill_x,
                pill_y,
                pill_w,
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
            ((time_rect.y - bar_top) * scale) as f32,
            (time_rect.width * scale) as f32,
            (time_rect.height * scale) as f32,
            TextAlign::Right,
            [236.0 / 255.0, 236.0 / 255.0, 242.0 / 255.0, 0.94],
        );
    }
}
