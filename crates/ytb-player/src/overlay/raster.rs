//! オーバーレイ用の RGBA8 ソフトウェア描画プリミティブ（SDF 矩形・円・線分・三角形・アイコン・テキスト）。

use fontdue::Font;

/// テキストの水平配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TextAlign {
    Left,
    Center,
    Right,
}

/// `fontdue` の実測幅で文字列幅（px）を計測する。
pub fn measure_text_width(font: &Font, text: &str, font_size: f32) -> f32 {
    text.chars()
        .map(|ch| font.metrics(ch, font_size).advance_width)
        .sum()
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
    let full_width = measure_text_width(font, &single_line, font_size);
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

/// ストレートアルファ RGBA バッファへ Porter-Duff `src over dst` で合成する。
#[inline]
pub(super) fn blend_pixel_straight(
    buf: &mut [u8],
    width: usize,
    x: usize,
    y: usize,
    src: [f32; 4],
) {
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
pub(super) fn draw_rounded_rect_sdf(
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
    if rw <= 0.0 || rh <= 0.0 {
        return;
    }
    let radius = radius.min(rw * 0.5).min(rh * 0.5).max(0.0);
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

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_circle_sdf(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    radius: f32,
    color: [f32; 4],
) {
    if radius <= 0.0 {
        return;
    }
    let min_x = ((cx - radius - 1.5).floor() as isize).max(0) as usize;
    let max_x = ((cx + radius + 1.5).ceil() as usize).min(w);
    let min_y = ((cy - radius - 1.5).floor() as isize).max(0) as usize;
    let max_y = ((cy + radius + 1.5).ceil() as usize).min(h);
    for py in min_y..max_y {
        let dy = py as f32 + 0.5 - cy;
        for px in min_x..max_x {
            let dx = px as f32 + 0.5 - cx;
            let dist = dx.hypot(dy) - radius;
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
pub(super) fn draw_segment_sdf(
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

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_filled_triangle_sdf(
    buf: &mut [u8],
    w: usize,
    h: usize,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    color: [f32; 4],
) {
    let min_x = (p0.0.min(p1.0).min(p2.0) - 1.5).floor().max(0.0) as usize;
    let max_x = ((p0.0.max(p1.0).max(p2.0) + 1.5).ceil() as usize).min(w);
    let min_y = (p0.1.min(p1.1).min(p2.1) - 1.5).floor().max(0.0) as usize;
    let max_y = ((p0.1.max(p1.1).max(p2.1) + 1.5).ceil() as usize).min(h);

    let cross = |a: (f32, f32), b: (f32, f32), c: (f32, f32)| -> f32 {
        (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
    };
    let winding = cross(p0, p1, p2);
    if winding.abs() <= 1e-6 {
        return;
    }
    let sign = if winding > 0.0 { 1.0 } else { -1.0 };

    for py in min_y..max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..max_x {
            let fx = px as f32 + 0.5;
            let p = (fx, fy);
            let inside = cross(p0, p1, p) * sign >= 0.0
                && cross(p1, p2, p) * sign >= 0.0
                && cross(p2, p0, p) * sign >= 0.0;
            let edge_dist = sd_segment(fx, fy, p0.0, p0.1, p1.0, p1.1)
                .min(sd_segment(fx, fy, p1.0, p1.1, p2.0, p2.1))
                .min(sd_segment(fx, fy, p2.0, p2.1, p0.0, p0.1));
            let signed_dist = if inside { -edge_dist } else { edge_dist };
            let cov = (0.5 - signed_dist).clamp(0.0, 1.0);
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

pub(super) fn draw_close_icon(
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

pub(super) fn draw_minimize_icon(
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
pub(super) fn draw_fullscreen_icon(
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
        let outer = (5.0 * s).round().max(3.0);
        let arm = (3.0 * s).round().max(2.0);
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
        let inner = (2.0 * s).round().max(1.0);
        let outer = (5.0 * s).round().max(3.0);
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
pub(super) fn draw_pin_icon(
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
    let top_y = (cy - 4.5 * s).round();
    let collar_y = (cy + 1.0 * s).round();
    let tip_y = (cy + 5.0 * s).round();
    let head_half = (2.5 * s).round().max(2.0);
    let collar_half = (4.0 * s).round().max(3.0);

    if pinned {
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
    draw_segment_sdf(buf, w, h, cx, collar_y, cx, tip_y, thick, color);
}

pub(super) fn draw_play_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    color: [f32; 4],
) {
    let left_x = cx - 3.5 * s;
    let right_x = cx + 5.0 * s;
    let half_h = 5.5 * s;
    draw_filled_triangle_sdf(
        buf,
        w,
        h,
        (left_x, cy - half_h),
        (right_x, cy),
        (left_x, cy + half_h),
        color,
    );
}

pub(super) fn draw_pause_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    color: [f32; 4],
) {
    let bar_w = (2.6 * s).max(2.0);
    let bar_h = (10.5 * s).max(7.0);
    let gap = (2.6 * s).max(2.0);
    let y0 = cy - bar_h * 0.5;
    let r = (0.8 * s).max(0.5);
    draw_rounded_rect_sdf(
        buf,
        w,
        h,
        cx - gap * 0.5 - bar_w,
        y0,
        bar_w,
        bar_h,
        r,
        color,
    );
    draw_rounded_rect_sdf(buf, w, h, cx + gap * 0.5, y0, bar_w, bar_h, r, color);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_volume_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    muted: bool,
    volume_percent: u16,
    color: [f32; 4],
) {
    // スピーカー本体（左四角 + 台形コーン）
    let body_x = cx - 6.0 * s;
    let body_w = (2.6 * s).max(2.0);
    let body_h = (4.6 * s).max(3.0);
    draw_rounded_rect_sdf(
        buf,
        w,
        h,
        body_x,
        cy - body_h * 0.5,
        body_w,
        body_h,
        0.5 * s,
        color,
    );
    let cone_x0 = body_x + body_w * 0.6;
    let cone_x1 = cx + 0.5 * s;
    draw_filled_triangle_sdf(
        buf,
        w,
        h,
        (cone_x0, cy),
        (cone_x1, cy - 5.0 * s),
        (cone_x1, cy + 5.0 * s),
        color,
    );

    let thick = (0.75 * s).max(0.65);
    if muted || volume_percent == 0 {
        let sx = cx + 2.5 * s;
        let half = 2.6 * s;
        let slash_color = if muted {
            [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.96]
        } else {
            color
        };
        draw_segment_sdf(
            buf,
            w,
            h,
            sx,
            cy - half,
            sx + half * 2.0,
            cy + half,
            thick,
            slash_color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            sx + half * 2.0,
            cy - half,
            sx,
            cy + half,
            thick,
            slash_color,
        );
    } else {
        // 音波（中・大）
        let w1_x = cx + 3.0 * s;
        draw_segment_sdf(
            buf,
            w,
            h,
            w1_x,
            cy - 2.4 * s,
            w1_x + 0.8 * s,
            cy,
            thick,
            color,
        );
        draw_segment_sdf(
            buf,
            w,
            h,
            w1_x + 0.8 * s,
            cy,
            w1_x,
            cy + 2.4 * s,
            thick,
            color,
        );
        if volume_percent > 50 {
            let w2_x = cx + 5.2 * s;
            draw_segment_sdf(
                buf,
                w,
                h,
                w2_x,
                cy - 4.2 * s,
                w2_x + 1.2 * s,
                cy,
                thick,
                color,
            );
            draw_segment_sdf(
                buf,
                w,
                h,
                w2_x + 1.2 * s,
                cy,
                w2_x,
                cy + 4.2 * s,
                thick,
                color,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_subtitle_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    active: bool,
    color: [f32; 4],
) {
    // 字幕カード枠（角丸矩形の輪郭）+ 内部 2 行のキャプション線
    // draw_segment_sdf の太さ引数は半径（half_thickness）のため既存アイコンと同等の 0.65*s を使う。
    let box_w = (15.0 * s).max(11.0);
    let box_h = (11.0 * s).max(8.0);
    let x0 = cx - box_w * 0.5;
    let y0 = cy - box_h * 0.5 - if active { 1.0 * s } else { 0.0 };
    let thick = (0.65 * s).max(0.55);
    let x1 = x0 + box_w;
    let y1 = y0 + box_h;

    draw_segment_sdf(buf, w, h, x0, y0, x1, y0, thick, color);
    draw_segment_sdf(buf, w, h, x1, y0, x1, y1, thick, color);
    draw_segment_sdf(buf, w, h, x1, y1, x0, y1, thick, color);
    draw_segment_sdf(buf, w, h, x0, y1, x0, y0, thick, color);

    // 内部のキャプション表現（上段長め・下段 2 分割、枠内余白と分割間隙を確保）
    let line_t = (0.65 * s).max(0.55);
    let pad = 2.6 * s;
    let row1_y = y0 + box_h * 0.36;
    let row2_y = y0 + box_h * 0.68;
    draw_segment_sdf(buf, w, h, x0 + pad, row1_y, x1 - pad, row1_y, line_t, color);
    draw_segment_sdf(
        buf,
        w,
        h,
        x0 + pad,
        row2_y,
        cx - 1.1 * s,
        row2_y,
        line_t,
        color,
    );
    draw_segment_sdf(
        buf,
        w,
        h,
        cx + 1.3 * s,
        row2_y,
        x1 - pad,
        row2_y,
        line_t,
        color,
    );

    if active {
        // 字幕有効時の下部アクセントバー（YouTube CC インジケータ相当）
        let bar_w = (12.0 * s).max(8.0);
        let bar_h = (2.0 * s).max(1.5);
        draw_rounded_rect_sdf(
            buf,
            w,
            h,
            cx - bar_w * 0.5,
            y1 + 2.0 * s,
            bar_w,
            bar_h,
            bar_h * 0.5,
            [239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.98],
        );
    }
}

pub(super) fn draw_checkmark_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    color: [f32; 4],
) {
    let thick = (0.85 * s).max(0.7);
    let ax = cx - 4.0 * s;
    let ay = cy + 0.2 * s;
    let bx = cx - 1.2 * s;
    let by = cy + 3.0 * s;
    let dx = cx + 4.2 * s;
    let dy = cy - 3.0 * s;
    draw_segment_sdf(buf, w, h, ax, ay, bx, by, thick, color);
    draw_segment_sdf(buf, w, h, bx, by, dx, dy, thick, color);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_text_in_box(
    buf: &mut [u8],
    w: usize,
    h: usize,
    font: &Font,
    text: &str,
    font_size: f32,
    box_x: f32,
    box_y: f32,
    box_w: f32,
    box_h: f32,
    align: TextAlign,
    color: [f32; 4],
) {
    if text.is_empty() || box_w <= 0.0 || box_h <= 0.0 {
        return;
    }
    let line_metrics = font.horizontal_line_metrics(font_size);
    let (ascent, descent) = line_metrics
        .map(|m| (m.ascent, m.descent))
        .unwrap_or((font_size * 0.8, -font_size * 0.2));
    let text_height = (ascent - descent).max(font_size);
    let baseline = (box_y + (box_h - text_height) * 0.5 + ascent).round();

    let text_w = measure_text_width(font, text, font_size);
    let start_x = match align {
        TextAlign::Left => box_x,
        TextAlign::Center => box_x + ((box_w - text_w) * 0.5).max(0.0),
        TextAlign::Right => box_x + (box_w - text_w).max(0.0),
    };
    let clip_right_x = box_x + box_w;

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
                if px < 0 || px >= w as isize || (px as f32) < box_x || px as f32 >= clip_right_x {
                    continue;
                }
                let cov = bitmap[gy * metrics.width + gx] as f32 / 255.0;
                if cov > 0.0 {
                    blend_pixel_straight(
                        buf,
                        w,
                        px as usize,
                        py as usize,
                        [color[0], color[1], color[2], color[3] * cov],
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
