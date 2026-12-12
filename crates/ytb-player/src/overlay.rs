//! 常時最前面ボーダーレス再生窓のタイトルバーレイアウト、4 ゾーンヒットテスト、
//! および RGBA8 ラスタライズキャッシュを担う純粋ドメインモジュール。
//!
//! 3 層一方向依存（C-07: rust-cycles）に従い、`crate::subtitle::shared_system_font` のみを参照し、
//! `window` や `render` への逆参照を持たない。

use fontdue::Font;

use crate::subtitle::shared_system_font;

/// タイトルバーの論理高さ（px）。
pub const TITLE_BAR_HEIGHT_LOGICAL: f64 = 36.0;
/// タイトルバーボタンの論理幅（px）。
pub const BUTTON_WIDTH_LOGICAL: f64 = 28.0;
/// タイトルバーボタンの論理高さ（px）。
pub const BUTTON_HEIGHT_LOGICAL: f64 = 24.0;
/// タイトルバーボタン間の論理間隔（px）。
pub const BUTTON_GAP_LOGICAL: f64 = 2.0;
/// タイトルバーボタンの上余白（px）。Zone 1 上辺リサイズ帯（6 px）と非重複にする。
pub const BUTTON_TOP_MARGIN_LOGICAL: f64 = 6.0;
/// タイトルバーボタンの右余白（px）。Zone 1 右辺リサイズ帯（8 px）と非重複にする。
pub const BUTTON_RIGHT_MARGIN_LOGICAL: f64 = 8.0;
/// タイトル描画の左余白（px）。
pub const TITLE_LEFT_MARGIN_LOGICAL: f64 = 10.0;
/// タイトル末尾とボタン群の間の論理余白（px）。
pub const TITLE_BUTTON_GAP_LOGICAL: f64 = 8.0;
/// タイトル文字列を表示する最小ウィンドウ論理幅（px）。
pub const TITLE_MIN_WINDOW_WIDTH_LOGICAL: f64 = 200.0;
/// 4 ボタンすべてを表示する最小ウィンドウ論理幅（px）。
pub const ALL_BUTTONS_MIN_WINDOW_WIDTH_LOGICAL: f64 = 136.0;

/// Zone 1 上辺リサイズ帯の論理高さ（px）。
pub const RESIZE_TOP_LOGICAL: f64 = 6.0;
/// Zone 1 左右辺および下辺リサイズ帯の論理幅（px）。
pub const RESIZE_SIDE_BOTTOM_LOGICAL: f64 = 8.0;
/// Zone 1 四隅リサイズ判定の論理幅・高さ（px）。
pub const RESIZE_CORNER_LOGICAL: f64 = 14.0;

/// 右クリック一時停止を許容する押下〜解放間の最大移動距離（論理 px）。
pub const RIGHT_CLICK_SLOP_LOGICAL: f64 = 5.0;

/// 8 方向リサイズ境界。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResizeEdge {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

/// タイトルバー右上の 4 ボタン。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TitleBarButton {
    ToggleOntop,
    Minimize,
    ToggleFullscreen,
    Close,
}

/// ウィンドウ内の 4 ゾーンヒットテスト結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitZone {
    Resize(ResizeEdge),
    TitleBarButton(TitleBarButton),
    TitleBarDrag,
    VideoCanvas,
}

/// 論理座標上の矩形。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl LogicalRect {
    pub fn contains(self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

/// 個別ボタンの配置情報。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ButtonLayout {
    pub button: TitleBarButton,
    pub rect: LogicalRect,
}

/// ウィンドウ論理幅に対するタイトルバーの配置計算結果。
#[derive(Debug, Clone, PartialEq)]
pub struct TitleBarLayout {
    pub show_title: bool,
    pub title_rect: Option<LogicalRect>,
    /// 左から右の順に並んだ可視ボタン配置。
    pub buttons: Vec<ButtonLayout>,
}

/// ウィンドウ論理幅に応じてタイトル表示有無と可視ボタン配置を計算する。
///
/// - `>= 200 px`: 左に動画タイトル、右に 4 ボタン
/// - `136..200 px`: タイトル非表示（左をドラッグ余白）、右に 4 ボタン（合計幅 126 px）
/// - `< 136 px`: 生存優先順 `Close > ToggleOntop > ToggleFullscreen > Minimize` で
///   収まらないボタンを左側から非表示化し、`Close` は必ず残す
pub fn compute_title_bar_layout(window_width_logical: f64) -> TitleBarLayout {
    let width = if window_width_logical.is_finite() {
        window_width_logical.max(0.0)
    } else {
        0.0
    };

    // 表示順（左→右）: ToggleOntop, Minimize, ToggleFullscreen, Close
    // 生存優先順（高→低）: Close > ToggleOntop > ToggleFullscreen > Minimize
    let visible_buttons: &[TitleBarButton] = if width >= ALL_BUTTONS_MIN_WINDOW_WIDTH_LOGICAL {
        &[
            TitleBarButton::ToggleOntop,
            TitleBarButton::Minimize,
            TitleBarButton::ToggleFullscreen,
            TitleBarButton::Close,
        ]
    } else {
        let available_for_buttons =
            (width - TITLE_LEFT_MARGIN_LOGICAL - BUTTON_RIGHT_MARGIN_LOGICAL).max(0.0);
        let needed = |count: usize| -> f64 {
            count as f64 * BUTTON_WIDTH_LOGICAL
                + count.saturating_sub(1) as f64 * BUTTON_GAP_LOGICAL
        };
        if available_for_buttons >= needed(3) {
            &[
                TitleBarButton::ToggleOntop,
                TitleBarButton::ToggleFullscreen,
                TitleBarButton::Close,
            ]
        } else if available_for_buttons >= needed(2) {
            &[TitleBarButton::ToggleOntop, TitleBarButton::Close]
        } else {
            &[TitleBarButton::Close]
        }
    };

    let count = visible_buttons.len();
    let total_buttons_w =
        count as f64 * BUTTON_WIDTH_LOGICAL + count.saturating_sub(1) as f64 * BUTTON_GAP_LOGICAL;
    let buttons_start_x = (width - BUTTON_RIGHT_MARGIN_LOGICAL - total_buttons_w).max(0.0);

    let mut buttons = Vec::with_capacity(count);
    for (idx, &button) in visible_buttons.iter().enumerate() {
        let x = buttons_start_x + idx as f64 * (BUTTON_WIDTH_LOGICAL + BUTTON_GAP_LOGICAL);
        buttons.push(ButtonLayout {
            button,
            rect: LogicalRect {
                x,
                y: BUTTON_TOP_MARGIN_LOGICAL,
                width: BUTTON_WIDTH_LOGICAL,
                height: BUTTON_HEIGHT_LOGICAL,
            },
        });
    }

    let show_title = width >= TITLE_MIN_WINDOW_WIDTH_LOGICAL;
    let title_rect = if show_title {
        let max_x = (buttons_start_x - TITLE_BUTTON_GAP_LOGICAL).max(TITLE_LEFT_MARGIN_LOGICAL);
        let title_w = (max_x - TITLE_LEFT_MARGIN_LOGICAL).max(0.0);
        if title_w > 0.0 {
            Some(LogicalRect {
                x: TITLE_LEFT_MARGIN_LOGICAL,
                y: 0.0,
                width: title_w,
                height: TITLE_BAR_HEIGHT_LOGICAL,
            })
        } else {
            None
        }
    } else {
        None
    };

    TitleBarLayout {
        show_title: show_title && title_rect.is_some(),
        title_rect,
        buttons,
    }
}

/// 論理座標がウィンドウクライアント領域 `[0, w) x [0, h)` 内にあるか判定する。
pub fn is_pos_in_window(pos_logical: (f64, f64), window_size_logical: (f64, f64)) -> bool {
    let (x, y) = pos_logical;
    let (w, h) = window_size_logical;
    x.is_finite()
        && y.is_finite()
        && w.is_finite()
        && h.is_finite()
        && w > 0.0
        && h > 0.0
        && (0.0..w).contains(&x)
        && (0.0..h).contains(&y)
}

/// 優先順 `Resize -> TitleBarButton -> TitleBarDrag -> VideoCanvas` で 4 ゾーンヒットテストを行う。
///
/// 四隅リサイズ帯は外周（上 `6 px` / 左右下 `8 px`）上にある端から `14 px` 以内の L 字帯とし、
/// `y = 6..30 px`・右余白 `8 px` に配置された `TitleBarButton` と重複しない。
/// クライアント領域外（`x < 0`, `y < 0`, `x >= w`, `y >= h`）ではリサイズ帯やタイトルバーへ誤ヒットさせない。
pub fn hit_test_window(
    pos_logical: (f64, f64),
    window_size_logical: (f64, f64),
    overlay_visible: bool,
    fullscreen: bool,
    maximized: bool,
) -> HitZone {
    if !is_pos_in_window(pos_logical, window_size_logical) {
        return HitZone::VideoCanvas;
    }
    let (x, y) = pos_logical;
    let (w, h) = window_size_logical;

    // Zone 1: Resize（通常窓のみ。フルスクリーンおよび最大化時は無効）
    if !fullscreen && !maximized {
        let on_top = y < RESIZE_TOP_LOGICAL;
        let on_bottom = y >= h - RESIZE_SIDE_BOTTOM_LOGICAL;
        let on_left = x < RESIZE_SIDE_BOTTOM_LOGICAL;
        let on_right = x >= w - RESIZE_SIDE_BOTTOM_LOGICAL;

        if on_top || on_bottom || on_left || on_right {
            let corner_x = RESIZE_CORNER_LOGICAL.min(w * 0.5);
            let corner_y = RESIZE_CORNER_LOGICAL.min(h * 0.5);
            let near_left = x < corner_x;
            let near_right = x >= w - corner_x;
            let near_top = y < corner_y;
            let near_bottom = y >= h - corner_y;

            let edge = if (on_top && near_left) || (on_left && near_top) {
                ResizeEdge::NorthWest
            } else if (on_top && near_right) || (on_right && near_top) {
                ResizeEdge::NorthEast
            } else if (on_bottom && near_left) || (on_left && near_bottom) {
                ResizeEdge::SouthWest
            } else if (on_bottom && near_right) || (on_right && near_bottom) {
                ResizeEdge::SouthEast
            } else if on_top {
                ResizeEdge::North
            } else if on_bottom {
                ResizeEdge::South
            } else if on_left {
                ResizeEdge::West
            } else {
                ResizeEdge::East
            };
            return HitZone::Resize(edge);
        }
    }

    // Zone 2 & 3: タイトルバー表示中かつ上端 36 論理 px 以内
    if overlay_visible && (0.0..TITLE_BAR_HEIGHT_LOGICAL).contains(&y) {
        let layout = compute_title_bar_layout(w);
        for item in &layout.buttons {
            if item.rect.contains(x, y) {
                return HitZone::TitleBarButton(item.button);
            }
        }
        return HitZone::TitleBarDrag;
    }

    // Zone 4: 映像領域
    HitZone::VideoCanvas
}

/// タイトルバー描画内容の一意キー。変化したときのみ CPU ラスタライズと GPU 転送を行う。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleBarVisualKey {
    pub surface_width: u32,
    pub bar_height_px: u32,
    pub scale_milli: u32,
    pub title: String,
    pub ontop: bool,
    pub fullscreen: bool,
    pub hovered_button: Option<TitleBarButton>,
    pub pressed_button: Option<TitleBarButton>,
}

/// ラスタライズ済みタイトルバー画像への借用ビュー。
#[derive(Debug, Clone, Copy)]
pub struct RenderedOverlay<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
    pub revision: u64,
}

/// タイトルバーの RGBA8 CPU ラスタライズ結果と差分キャッシュを保持する。
#[derive(Debug, Default)]
pub struct TitleBarOverlayCache {
    last_key: Option<TitleBarVisualKey>,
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
        if key.surface_width == 0 || key.bar_height_px == 0 {
            return None;
        }
        if self.last_key.as_ref() == Some(&key) && !self.rgba.is_empty() {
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
        rasterize_title_bar(&mut self.rgba, &key);
        self.width = width;
        self.height = height;
        self.revision = self.revision.wrapping_add(1).max(1);
        self.rasterize_count += 1;
        self.last_key = Some(key);
        Some(RenderedOverlay {
            width: self.width,
            height: self.height,
            rgba: &self.rgba,
            revision: self.revision,
        })
    }
}

/// 論理高さ `36 px` に対する物理ピクセル高さを算出する（サーフェス高さ上限へクランプ）。
pub fn title_bar_height_px(scale_factor: f64, surface_height: u32) -> u32 {
    if surface_height == 0 {
        return 0;
    }
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let px = (TITLE_BAR_HEIGHT_LOGICAL * scale).round().max(1.0) as u32;
    px.min(surface_height)
}

/// `fontdue` の実測幅でタイトル文字列を `max_width` 以内へ収め、超過時は末尾を `…` で省略する。
pub fn truncate_title_with_ellipsis(
    font: &Font,
    title: &str,
    font_size: f32,
    max_width: f32,
) -> String {
    if title.is_empty() || max_width <= 0.0 {
        return String::new();
    }
    let single_line: String = title
        .chars()
        .map(|ch| {
            if ch == '\n' || ch == '\r' || ch == '\t' {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let full_width: f32 = single_line
        .chars()
        .map(|ch| font.metrics(ch, font_size).advance_width)
        .sum();
    if full_width <= max_width {
        return single_line;
    }
    let ellipsis = '…';
    let ellipsis_w = font.metrics(ellipsis, font_size).advance_width;
    if ellipsis_w > max_width {
        return String::new();
    }
    let limit = max_width - ellipsis_w;
    let mut acc = 0.0_f32;
    let mut out = String::new();
    for ch in single_line.chars() {
        let adv = font.metrics(ch, font_size).advance_width;
        if acc + adv > limit {
            break;
        }
        acc += adv;
        out.push(ch);
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out.push(ellipsis);
    out
}

fn rasterize_title_bar(buf: &mut [u8], key: &TitleBarVisualKey) {
    let w = key.surface_width as usize;
    let h = key.bar_height_px as usize;
    let scale = (key.scale_milli as f64 / 1000.0).max(0.25);
    let logical_w = key.surface_width as f64 / scale;

    // 1) 背景縦グラデーション: 上端 rgba(12, 12, 14, 0.82) -> 下端 rgba(12, 12, 14, 0.58)
    let denom = h.saturating_sub(1).max(1) as f32;
    for y in 0..h {
        let t = y as f32 / denom;
        let alpha = ((0.82 * (1.0 - t) + 0.58 * t) * 255.0).round() as u8;
        let row = &mut buf[y * w * 4..(y + 1) * w * 4];
        for px in row.as_chunks_mut::<4>().0 {
            px[0] = 12;
            px[1] = 12;
            px[2] = 14;
            px[3] = alpha;
        }
    }

    let layout = compute_title_bar_layout(logical_w);

    // 2) 4 ボタン背景および SDF 幾何アイコン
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
            TitleBarButton::Minimize | TitleBarButton::ToggleFullscreen => {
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
            TitleBarButton::ToggleFullscreen => {
                draw_fullscreen_icon(buf, w, h, cx, cy, s, key.fullscreen, icon_color)
            }
            TitleBarButton::ToggleOntop => {
                draw_pin_icon(buf, w, h, cx, cy, s, key.ontop, icon_color)
            }
        }
    }

    // 3) タイトル文字列（幅 >= 200 px かつシステムフォント利用可能時）
    if layout.show_title && !key.title.is_empty() {
        if let (Some(title_rect), Ok(font)) = (layout.title_rect, shared_system_font()) {
            let font_size = (13.0 * scale as f32).clamp(10.0, 36.0);
            let max_w_px = (title_rect.width * scale) as f32;
            let text = truncate_title_with_ellipsis(&font, &key.title, font_size, max_w_px);
            if !text.is_empty() {
                draw_title_text(
                    buf,
                    w,
                    h,
                    &font,
                    &text,
                    font_size,
                    (title_rect.x * scale) as f32,
                    ((title_rect.x + title_rect.width) * scale) as f32,
                );
            }
        }
    }
}

/// ストレートアルファ RGBA バッファへ Porter-Duff `src over dst` で合成する。
#[inline]
fn blend_pixel_straight(buf: &mut [u8], width: usize, x: usize, y: usize, src: [f32; 4]) {
    let sa = src[3].clamp(0.0, 1.0);
    if sa <= 0.0001 {
        return;
    }
    let idx = (y * width + x) * 4;
    let dr = buf[idx] as f32 / 255.0;
    let dg = buf[idx + 1] as f32 / 255.0;
    let db = buf[idx + 2] as f32 / 255.0;
    let da = buf[idx + 3] as f32 / 255.0;

    let inv_sa = 1.0 - sa;
    let out_a = sa + da * inv_sa;
    if out_a <= 0.0001 {
        buf[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    let out_r = (src[0] * sa + dr * da * inv_sa) / out_a;
    let out_g = (src[1] * sa + dg * da * inv_sa) / out_a;
    let out_b = (src[2] * sa + db * da * inv_sa) / out_a;

    buf[idx] = (out_r.clamp(0.0, 1.0) * 255.0).round() as u8;
    buf[idx + 1] = (out_g.clamp(0.0, 1.0) * 255.0).round() as u8;
    buf[idx + 2] = (out_b.clamp(0.0, 1.0) * 255.0).round() as u8;
    buf[idx + 3] = (out_a.clamp(0.0, 1.0) * 255.0).round() as u8;
}

#[allow(clippy::too_many_arguments)]
fn draw_rounded_rect_sdf(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: f32,
    y0: f32,
    rw: f32,
    rh: f32,
    radius: f32,
    color: [f32; 4],
) {
    let cx = x0 + rw * 0.5;
    let cy = y0 + rh * 0.5;
    let hx = (rw * 0.5 - radius).max(0.0);
    let hy = (rh * 0.5 - radius).max(0.0);
    let min_x = (x0.floor() as isize - 1).max(0) as usize;
    let max_x = ((x0 + rw).ceil() as usize + 1).min(w);
    let min_y = (y0.floor() as isize - 1).max(0) as usize;
    let max_y = ((y0 + rh).ceil() as usize + 1).min(h);
    for py in min_y..max_y {
        let dy = (py as f32 + 0.5 - cy).abs() - hy;
        for px in min_x..max_x {
            let dx = (px as f32 + 0.5 - cx).abs() - hx;
            let dist = (dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0)) - radius;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel_straight(
                    buf,
                    w,
                    px,
                    py,
                    [color[0], color[1], color[2], color[3] * cov],
                );
            }
        }
    }
}

#[inline]
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let t = if denom > 1e-6 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * t).hypot(pay - bay * t)
}

#[allow(clippy::too_many_arguments)]
fn draw_segment_sdf(
    buf: &mut [u8],
    w: usize,
    h: usize,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    half_thickness: f32,
    color: [f32; 4],
) {
    let pad = half_thickness + 1.5;
    let min_x = (ax.min(bx) - pad).floor().max(0.0) as usize;
    let max_x = ((ax.max(bx) + pad).ceil() as usize).min(w);
    let min_y = (ay.min(by) - pad).floor().max(0.0) as usize;
    let max_y = ((ay.max(by) + pad).ceil() as usize).min(h);
    for py in min_y..max_y {
        for px in min_x..max_x {
            let dist =
                sd_segment(px as f32 + 0.5, py as f32 + 0.5, ax, ay, bx, by) - half_thickness;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel_straight(
                    buf,
                    w,
                    px,
                    py,
                    [color[0], color[1], color[2], color[3] * cov],
                );
            }
        }
    }
}

fn draw_close_icon(buf: &mut [u8], w: usize, h: usize, cx: f32, cy: f32, s: f32, color: [f32; 4]) {
    let half = (4.5 * s).round().max(3.0);
    let thick = (0.75 * s).max(0.65);
    let cx = cx.round();
    let cy = cy.round();
    draw_segment_sdf(
        buf,
        w,
        h,
        cx - half,
        cy - half,
        cx + half,
        cy + half,
        thick,
        color,
    );
    draw_segment_sdf(
        buf,
        w,
        h,
        cx + half,
        cy - half,
        cx - half,
        cy + half,
        thick,
        color,
    );
}

fn draw_minimize_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    color: [f32; 4],
) {
    let half = (4.5 * s).round().max(3.0);
    let thick = (0.75 * s).max(0.65);
    let cx = cx.round();
    let cy = (cy + 1.0 * s).round();
    draw_segment_sdf(buf, w, h, cx - half, cy, cx + half, cy, thick, color);
}

#[allow(clippy::too_many_arguments)]
fn draw_fullscreen_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    is_fullscreen: bool,
    color: [f32; 4],
) {
    let cx = cx.round();
    let cy = cy.round();
    let thick = (0.7 * s).max(0.6);
    if !is_fullscreen {
        // 四隅の展開ブラケット
        let outer = (5.0 * s).round().max(3.0);
        let arm = (3.0 * s).round().max(2.0);
        // 左上
        draw_segment_sdf(
            buf,
            w,
            h,
            cx - outer,
            cy - outer,
            cx - outer + arm,
            cy - outer,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            cx - outer,
            cy - outer,
            cx - outer,
            cy - outer + arm,
            thick,
            color,
        );
        // 右上
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + outer,
            cy - outer,
            cx + outer - arm,
            cy - outer,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + outer,
            cy - outer,
            cx + outer,
            cy - outer + arm,
            thick,
            color,
        );
        // 左下
        draw_segment_sdf(
            buf,
            w,
            h,
            cx - outer,
            cy + outer,
            cx - outer + arm,
            cy + outer,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            cx - outer,
            cy + outer,
            cx - outer,
            cy + outer - arm,
            thick,
            color,
        );
        // 右下
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + outer,
            cy + outer,
            cx + outer - arm,
            cy + outer,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + outer,
            cy + outer,
            cx + outer,
            cy + outer - arm,
            thick,
            color,
        );
    } else {
        // 内向き縮小ブラケット（フルスクリーン解除）
        let inner = (2.0 * s).round().max(1.0);
        let outer = (5.0 * s).round().max(3.0);
        // 左上コーナーが内側へ向く
        draw_segment_sdf(
            buf,
            w,
            h,
            cx - outer,
            cy - inner,
            cx - inner,
            cy - inner,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            cx - inner,
            cy - outer,
            cx - inner,
            cy - inner,
            thick,
            color,
        );
        // 右上
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + inner,
            cy - inner,
            cx + outer,
            cy - inner,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + inner,
            cy - outer,
            cx + inner,
            cy - inner,
            thick,
            color,
        );
        // 左下
        draw_segment_sdf(
            buf,
            w,
            h,
            cx - outer,
            cy + inner,
            cx - inner,
            cy + inner,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            cx - inner,
            cy + inner,
            cx - inner,
            cy + outer,
            thick,
            color,
        );
        // 右下
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + inner,
            cy + inner,
            cx + outer,
            cy + inner,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + inner,
            cy + inner,
            cx + inner,
            cy + outer,
            thick,
            color,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pin_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    pinned: bool,
    color: [f32; 4],
) {
    let cx = cx.round();
    let cy = cy.round();
    let thick = (0.75 * s).max(0.65);
    // 画鋲（上部の頭・中央の鍔・下向きの針）を幾何描画
    let top_y = (cy - 4.5 * s).round();
    let collar_y = (cy + 1.0 * s).round();
    let tip_y = (cy + 5.0 * s).round();
    let head_half = (2.5 * s).round().max(2.0);
    let collar_half = (4.0 * s).round().max(3.0);

    if pinned {
        // 点灯時は画鋲の胴体内部も塗りつぶす
        draw_rounded_rect_sdf(
            buf,
            w,
            h,
            cx - head_half,
            top_y,
            head_half * 2.0,
            collar_y - top_y,
            1.0 * s,
            color,
        );
    } else {
        draw_segment_sdf(
            buf,
            w,
            h,
            cx - head_half,
            top_y,
            cx + head_half,
            top_y,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            cx - head_half,
            top_y,
            cx - head_half,
            collar_y,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + head_half,
            top_y,
            cx + head_half,
            collar_y,
            thick,
            color,
        );
    }
    // 鍔の横棒
    draw_segment_sdf(
        buf,
        w,
        h,
        cx - collar_half,
        collar_y,
        cx + collar_half,
        collar_y,
        thick,
        color,
    );
    // 針
    draw_segment_sdf(buf, w, h, cx, collar_y, cx, tip_y, thick, color);
}

#[allow(clippy::too_many_arguments)]
fn draw_title_text(
    buf: &mut [u8],
    w: usize,
    h: usize,
    font: &Font,
    text: &str,
    font_size: f32,
    start_x: f32,
    clip_right_x: f32,
) {
    let line_metrics = font.horizontal_line_metrics(font_size);
    let (ascent, descent) = line_metrics
        .map(|m| (m.ascent, m.descent))
        .unwrap_or((font_size * 0.8, -font_size * 0.2));
    let text_height = (ascent - descent).max(font_size);
    let baseline = ((h as f32 - text_height) * 0.5 + ascent).round();

    let mut pen_x = start_x;
    for ch in text.chars() {
        let (metrics, bitmap) = font.rasterize(ch, font_size);
        let glyph_x = (pen_x + metrics.xmin as f32).round() as isize;
        let glyph_y = (baseline - metrics.height as f32 - metrics.ymin as f32).round() as isize;
        for gy in 0..metrics.height {
            let py = glyph_y + gy as isize;
            if py < 0 || py >= h as isize {
                continue;
            }
            for gx in 0..metrics.width {
                let px = glyph_x + gx as isize;
                if px < 0 || px >= w as isize || px as f32 >= clip_right_x {
                    continue;
                }
                let cov = bitmap[gy * metrics.width + gx] as f32 / 255.0;
                if cov > 0.0 {
                    blend_pixel_straight(
                        buf,
                        w,
                        px as usize,
                        py as usize,
                        [242.0 / 255.0, 242.0 / 255.0, 246.0 / 255.0, cov * 0.96],
                    );
                }
            }
        }
        pen_x += metrics.advance_width;
        if pen_x >= clip_right_x {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p11_hit_001_four_zones_and_non_overlapping_boundaries() {
        let size = (480.0, 270.0);

        // Zone 1: 上辺 6 px、左右下 8 px、四隅 14x14 px の L 字帯
        assert_eq!(
            hit_test_window((240.0, 0.0), size, true, false, false),
            HitZone::Resize(ResizeEdge::North)
        );
        assert_eq!(
            hit_test_window((240.0, 5.9), size, true, false, false),
            HitZone::Resize(ResizeEdge::North)
        );
        assert_eq!(
            hit_test_window((240.0, 262.0), size, true, false, false),
            HitZone::Resize(ResizeEdge::South)
        );
        assert_eq!(
            hit_test_window((7.9, 135.0), size, true, false, false),
            HitZone::Resize(ResizeEdge::West)
        );
        assert_eq!(
            hit_test_window((472.0, 135.0), size, true, false, false),
            HitZone::Resize(ResizeEdge::East)
        );
        assert_eq!(
            hit_test_window((13.9, 2.0), size, true, false, false),
            HitZone::Resize(ResizeEdge::NorthWest)
        );
        assert_eq!(
            hit_test_window((2.0, 13.9), size, true, false, false),
            HitZone::Resize(ResizeEdge::NorthWest)
        );
        assert_eq!(
            hit_test_window((466.0, 2.0), size, true, false, false),
            HitZone::Resize(ResizeEdge::NorthEast)
        );
        assert_eq!(
            hit_test_window((475.0, 13.9), size, true, false, false),
            HitZone::Resize(ResizeEdge::NorthEast)
        );
        assert_eq!(
            hit_test_window((13.0, 265.0), size, true, false, false),
            HitZone::Resize(ResizeEdge::SouthWest)
        );
        assert_eq!(
            hit_test_window((475.0, 256.0), size, true, false, false),
            HitZone::Resize(ResizeEdge::SouthEast)
        );

        // Zone 2: Close ボタン (x = 444..472, y = 6..30) の全四隅付近は Zone 1 と非重複
        let layout = compute_title_bar_layout(size.0);
        let close = layout
            .buttons
            .iter()
            .find(|b| b.button == TitleBarButton::Close)
            .expect("Close button");
        assert!((close.rect.x - 444.0).abs() < 1e-6);
        assert!((close.rect.y - 6.0).abs() < 1e-6);
        // Close の右上隅 (471.5, 6.5) でも Zone 1 NorthEast に奪われないこと
        assert_eq!(
            hit_test_window((471.5, 6.5), size, true, false, false),
            HitZone::TitleBarButton(TitleBarButton::Close)
        );
        // Close の右隣 (472.0, 10.0) は Zone 1 NorthEast になること
        assert_eq!(
            hit_test_window((472.0, 10.0), size, true, false, false),
            HitZone::Resize(ResizeEdge::NorthEast)
        );
        // Close の真上 (460.0, 5.9) は Zone 1 North になること
        assert_eq!(
            hit_test_window((460.0, 5.9), size, true, false, false),
            HitZone::Resize(ResizeEdge::North)
        );

        // 4 ボタンすべての中心がそれぞれのボタンへヒットすること
        for item in &layout.buttons {
            let cx = item.rect.x + item.rect.width * 0.5;
            let cy = item.rect.y + item.rect.height * 0.5;
            assert_eq!(
                hit_test_window((cx, cy), size, true, false, false),
                HitZone::TitleBarButton(item.button)
            );
        }

        // Zone 3: タイトルバー領域のボタン外 (y = 6..36) は TitleBarDrag
        assert_eq!(
            hit_test_window((100.0, 18.0), size, true, false, false),
            HitZone::TitleBarDrag
        );
        assert_eq!(
            hit_test_window((460.0, 32.0), size, true, false, false),
            HitZone::TitleBarDrag
        );

        // Zone 4: y >= 36 は VideoCanvas
        assert_eq!(
            hit_test_window((100.0, 36.0), size, true, false, false),
            HitZone::VideoCanvas
        );

        // オーバーレイ非表示時は Zone 2/3 が無効となり VideoCanvas へ落ちる
        assert_eq!(
            hit_test_window((458.0, 18.0), size, false, false, false),
            HitZone::VideoCanvas
        );
        assert_eq!(
            hit_test_window((100.0, 18.0), size, false, false, false),
            HitZone::VideoCanvas
        );

        // フルスクリーン・最大化時は Zone 1 リサイズが無効化される
        assert_eq!(
            hit_test_window((240.0, 2.0), size, true, true, false),
            HitZone::TitleBarDrag
        );
        assert_eq!(
            hit_test_window((2.0, 135.0), size, true, true, false),
            HitZone::VideoCanvas
        );
        assert_eq!(
            hit_test_window((475.0, 265.0), size, false, false, true),
            HitZone::VideoCanvas
        );

        // クライアント領域外の座標は Zone 1/2/3 に誤ヒットしないこと
        for out_pos in [
            (-1.0, -1.0),
            (-5.0, 18.0),
            (240.0, -2.0),
            (480.0, 18.0),
            (240.0, 270.0),
        ] {
            assert!(!is_pos_in_window(out_pos, size));
            assert_eq!(
                hit_test_window(out_pos, size, true, false, false),
                HitZone::VideoCanvas,
                "領域外座標 {out_pos:?} は Resize や TitleBar にヒットしないこと"
            );
        }
    }

    #[test]
    fn p11_ovl_001_width_fallback_ellipsis_and_cache_reuse() {
        // >= 200 px: タイトル + 4 ボタン
        let wide = compute_title_bar_layout(240.0);
        assert!(wide.show_title);
        assert!(wide.title_rect.is_some());
        assert_eq!(wide.buttons.len(), 4);
        assert_eq!(
            wide.buttons.iter().map(|b| b.button).collect::<Vec<_>>(),
            vec![
                TitleBarButton::ToggleOntop,
                TitleBarButton::Minimize,
                TitleBarButton::ToggleFullscreen,
                TitleBarButton::Close,
            ]
        );

        // 136..200 px (例: 160 px): タイトル非表示 + 4 ボタン維持
        let medium = compute_title_bar_layout(160.0);
        assert!(!medium.show_title);
        assert!(medium.title_rect.is_none());
        assert_eq!(medium.buttons.len(), 4);

        // < 136 px: 生存優先順 Close > ToggleOntop > ToggleFullscreen > Minimize
        let narrow_3 = compute_title_bar_layout(120.0);
        assert!(!narrow_3.show_title);
        assert_eq!(
            narrow_3
                .buttons
                .iter()
                .map(|b| b.button)
                .collect::<Vec<_>>(),
            vec![
                TitleBarButton::ToggleOntop,
                TitleBarButton::ToggleFullscreen,
                TitleBarButton::Close,
            ]
        );

        let narrow_2 = compute_title_bar_layout(90.0);
        assert_eq!(
            narrow_2
                .buttons
                .iter()
                .map(|b| b.button)
                .collect::<Vec<_>>(),
            vec![TitleBarButton::ToggleOntop, TitleBarButton::Close]
        );

        let narrow_1 = compute_title_bar_layout(50.0);
        assert_eq!(
            narrow_1
                .buttons
                .iter()
                .map(|b| b.button)
                .collect::<Vec<_>>(),
            vec![TitleBarButton::Close]
        );

        // タイトル省略（システムフォントが利用可能な環境で実測省略を確認）
        if let Ok(font) = shared_system_font() {
            let long_title = "Very Long Video Title For Truncation Verification 1234567890";
            let truncated = truncate_title_with_ellipsis(&font, long_title, 13.0, 60.0);
            assert!(
                truncated.ends_with('…'),
                "長いタイトルは末尾が … で省略されること: {truncated:?}"
            );
            assert!(truncated.len() < long_title.len());
            let exact = truncate_title_with_ellipsis(&font, "Hi", 13.0, 200.0);
            assert_eq!(exact, "Hi");
        }

        // TitleBarVisualKey 差分キャッシュ: 同一キーで再ラスタライズ 0 回
        let mut cache = TitleBarOverlayCache::new();
        let key = TitleBarVisualKey {
            surface_width: 480,
            bar_height_px: 36,
            scale_milli: 1000,
            title: "Sample Video Title".to_string(),
            ontop: true,
            fullscreen: false,
            hovered_button: None,
            pressed_button: None,
        };
        let first = cache.ensure_rendered(key.clone()).expect("first render");
        assert_eq!(first.width, 480);
        assert_eq!(first.height, 36);
        assert_eq!(first.rgba.len(), 480 * 36 * 4);
        let first_rev = first.revision;
        assert_eq!(cache.rasterize_count(), 1);

        // 同一キー再呼び出し: revision 不変・再ラスタライズ 0 回
        let second = cache.ensure_rendered(key.clone()).expect("cached render");
        assert_eq!(second.revision, first_rev);
        assert_eq!(cache.rasterize_count(), 1);

        // ホバー状態変化時のみ再ラスタライズ・revision 増加・Close ボタンが #D93025 で塗られる
        let mut hover_key = key;
        hover_key.hovered_button = Some(TitleBarButton::Close);
        let third = cache.ensure_rendered(hover_key).expect("hover render");
        assert!(third.revision > first_rev);

        // Close ボタン中心付近（背景領域、アイコン線外の左端寄り）が赤系 (#D93025) に近いこと
        let px_x = 447_usize;
        let px_y = 10_usize;
        let idx = (px_y * 480 + px_x) * 4;
        assert!(
            third.rgba[idx] > 180 && third.rgba[idx + 1] < 70 && third.rgba[idx + 2] < 60,
            "Close ホバー背景が赤系 (#D93025) になること: {:?}",
            &third.rgba[idx..idx + 4]
        );
        assert_eq!(cache.rasterize_count(), 2);
    }
}
