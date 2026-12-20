//! 上端タイトルバーの視覚キー、RGBA8 ラスタライズ、および差分キャッシュ。

use fontdue::Font;

use crate::subtitle::shared_system_font_for_overlay;

use super::layout::{compute_title_bar_layout, TitleBarButton};
use super::raster::{
    draw_close_icon, draw_minimize_icon, draw_pin_icon, draw_rounded_rect_sdf, draw_text_in_box,
    truncate_title_with_ellipsis, TextAlign,
};
use super::RenderedOverlay;

/// タイトルバー背景縦グラデーション上端アルファ（純白背景上で AA 4.5:1 以上を確保）。
pub const TITLE_BAR_BG_ALPHA_TOP: f32 = 0.88;
/// タイトルバー背景縦グラデーション下端アルファ（純白背景上で AA 4.5:1 以上を確保）。
pub const TITLE_BAR_BG_ALPHA_BOTTOM: f32 = 0.68;

/// タイトルバー描画内容の一意キー。変化したときのみ CPU ラスタライズと GPU 転送を行う。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleBarVisualKey {
    pub surface_width: u32,
    pub bar_height_px: u32,
    pub scale_milli: u32,
    pub title: String,
    pub ontop: bool,
    pub hovered_button: Option<TitleBarButton>,
    pub pressed_button: Option<TitleBarButton>,
}

/// タイトルバーの RGBA8 CPU ラスタライズ結果と差分キャッシュを保持する。
#[derive(Debug, Default)]
pub struct TitleBarOverlayCache {
    last_key: Option<TitleBarVisualKey>,
    last_font_ready: bool,
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    revision: u64,
    rasterize_count: u64,
}

impl TitleBarOverlayCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 累計再ラスタライズ回数を返す（キャッシュ検証用）。
    pub fn rasterize_count(&self) -> u64 {
        self.rasterize_count
    }

    /// 最後に描画した視覚キーを返す。
    pub fn last_key(&self) -> Option<&TitleBarVisualKey> {
        self.last_key.as_ref()
    }

    /// キーが一致すればキャッシュを返し、変化時のみ RGBA8 バッファを再生成して `revision` を進める。
    pub fn ensure_rendered(&mut self, key: TitleBarVisualKey) -> Option<RenderedOverlay<'_>> {
        self.ensure_rendered_impl(std::borrow::Cow::Owned(key))
    }

    /// 参照渡し版。キャッシュ命中時は `TitleBarVisualKey` のクローンなしで既存バッファを返す。
    pub fn ensure_rendered_ref(&mut self, key: &TitleBarVisualKey) -> Option<RenderedOverlay<'_>> {
        self.ensure_rendered_impl(std::borrow::Cow::Borrowed(key))
    }

    fn ensure_rendered_impl(
        &mut self,
        key: std::borrow::Cow<'_, TitleBarVisualKey>,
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
            return Some(RenderedOverlay {
                width: self.width,
                height: self.height,
                rgba: &self.rgba,
                revision: self.revision,
            });
        }
        let width = key.surface_width;
        let height = key.bar_height_px;
        let byte_len = width as usize * height as usize * 4;
        self.rgba.resize(byte_len, 0);
        rasterize_title_bar(&mut self.rgba, key.as_ref(), font.as_deref());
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

fn rasterize_title_bar(buf: &mut [u8], key: &TitleBarVisualKey, font: Option<&Font>) {
    let w = key.surface_width as usize;
    let h = key.bar_height_px as usize;
    let scale = (key.scale_milli as f64 / 1000.0).max(0.25);
    let logical_w = key.surface_width as f64 / scale;

    // 1) 背景縦グラデーション: 上端 rgba(12, 12, 14, 0.88) -> 下端 rgba(12, 12, 14, 0.68)
    let denom = h.saturating_sub(1).max(1) as f32;
    for y in 0..h {
        let t = y as f32 / denom;
        let alpha = ((TITLE_BAR_BG_ALPHA_TOP * (1.0 - t) + TITLE_BAR_BG_ALPHA_BOTTOM * t) * 255.0)
            .round() as u8;
        let row = &mut buf[y * w * 4..(y + 1) * w * 4];
        for px in row.as_chunks_mut::<4>().0 {
            px[0] = 12;
            px[1] = 12;
            px[2] = 14;
            px[3] = alpha;
        }
    }

    let layout = compute_title_bar_layout(logical_w);

    // 2) 3 ボタン背景および SDF 幾何アイコン
    for item in &layout.buttons {
        let hovered = key.hovered_button == Some(item.button);
        let pressed = key.pressed_button == Some(item.button);

        let bg_color: Option<[f32; 4]> = match item.button {
            TitleBarButton::Close => {
                if pressed {
                    Some([179.0 / 255.0, 38.0 / 255.0, 30.0 / 255.0, 0.96])
                } else if hovered {
                    // 設計固定色 #D93025
                    Some([217.0 / 255.0, 48.0 / 255.0, 37.0 / 255.0, 0.94])
                } else {
                    None
                }
            }
            TitleBarButton::ToggleOntop => {
                if key.ontop {
                    if pressed {
                        Some([37.0 / 255.0, 99.0 / 255.0, 235.0 / 255.0, 0.98])
                    } else if hovered {
                        Some([59.0 / 255.0, 130.0 / 255.0, 246.0 / 255.0, 0.92])
                    } else {
                        Some([47.0 / 255.0, 128.0 / 255.0, 237.0 / 255.0, 0.80])
                    }
                } else if pressed {
                    Some([1.0, 1.0, 1.0, 0.24])
                } else if hovered {
                    Some([1.0, 1.0, 1.0, 0.14])
                } else {
                    None
                }
            }
            TitleBarButton::Minimize => {
                if pressed {
                    Some([1.0, 1.0, 1.0, 0.24])
                } else if hovered {
                    Some([1.0, 1.0, 1.0, 0.14])
                } else {
                    None
                }
            }
        };

        let rx0 = (item.rect.x * scale) as f32;
        let ry0 = (item.rect.y * scale) as f32;
        let rw = (item.rect.width * scale) as f32;
        let rh = (item.rect.height * scale) as f32;
        let radius = (4.0 * scale) as f32;

        if let Some(color) = bg_color {
            draw_rounded_rect_sdf(buf, w, h, rx0, ry0, rw, rh, radius, color);
        }

        let icon_color = if item.button == TitleBarButton::ToggleOntop && key.ontop {
            [1.0, 1.0, 1.0, 1.0]
        } else if hovered || pressed {
            [1.0, 1.0, 1.0, 0.98]
        } else {
            [236.0 / 255.0, 236.0 / 255.0, 240.0 / 255.0, 0.90]
        };

        let cx = rx0 + rw * 0.5;
        let cy = ry0 + rh * 0.5;
        let s = scale as f32;

        match item.button {
            TitleBarButton::Close => draw_close_icon(buf, w, h, cx, cy, s, icon_color),
            TitleBarButton::Minimize => draw_minimize_icon(buf, w, h, cx, cy, s, icon_color),
            TitleBarButton::ToggleOntop => {
                draw_pin_icon(buf, w, h, cx, cy, s, key.ontop, icon_color)
            }
        }
    }

    // 3) タイトル文字列（幅 >= 200 px かつシステムフォント利用可能時）
    if layout.show_title && !key.title.is_empty() {
        if let (Some(title_rect), Some(font)) = (layout.title_rect, font) {
            let font_size = (13.0 * scale as f32).clamp(10.0, 36.0);
            let max_w_px = (title_rect.width * scale) as f32;
            let text = truncate_title_with_ellipsis(font, &key.title, font_size, max_w_px);
            if !text.is_empty() {
                draw_text_in_box(
                    buf,
                    w,
                    h,
                    font,
                    &text,
                    font_size,
                    (title_rect.x * scale) as f32,
                    0.0,
                    max_w_px,
                    h as f32,
                    TextAlign::Left,
                    [242.0 / 255.0, 242.0 / 255.0, 246.0 / 255.0, 0.96],
                );
            }
        }
    }
}
