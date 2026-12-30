//! オーバーレイ用の RGBA8 ソフトウェア描画プリミティブ（SDF 矩形・円・線分・三角形・アイコン・テキスト）。

use fontdue::Font;

use crate::subtitle::rasterize_shared_glyph;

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

const INV_255: f32 = 1.0 / 255.0;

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

    // 高速分岐 1: 不透明ソース（src_a ≈ 1.0）は背景読出し・除算なしで直接上書き
    if sa >= 1.0 - 1e-6 {
        buf[idx] = (src[0].clamp(0.0, 1.0) * 255.0).round() as u8;
        buf[idx + 1] = (src[1].clamp(0.0, 1.0) * 255.0).round() as u8;
        buf[idx + 2] = (src[2].clamp(0.0, 1.0) * 255.0).round() as u8;
        buf[idx + 3] = 255;
        return;
    }

    let da_u8 = buf[idx + 3];
    // 高速分岐 2: 透明背景（dst_a == 0）は src をそのまま書き込み
    if da_u8 == 0 {
        buf[idx] = (src[0].clamp(0.0, 1.0) * 255.0).round() as u8;
        buf[idx + 1] = (src[1].clamp(0.0, 1.0) * 255.0).round() as u8;
        buf[idx + 2] = (src[2].clamp(0.0, 1.0) * 255.0).round() as u8;
        buf[idx + 3] = (sa * 255.0).round() as u8;
        return;
    }

    let inv_sa = 1.0 - sa;
    // 高速分岐 3: 不透明背景（dst_a == 255）は out_a == 1.0 のため除算不要
    if da_u8 == 255 {
        let sa_255 = sa * 255.0;
        buf[idx] = (src[0] * sa_255 + buf[idx] as f32 * inv_sa)
            .clamp(0.0, 255.0)
            .round() as u8;
        buf[idx + 1] = (src[1] * sa_255 + buf[idx + 1] as f32 * inv_sa)
            .clamp(0.0, 255.0)
            .round() as u8;
        buf[idx + 2] = (src[2] * sa_255 + buf[idx + 2] as f32 * inv_sa)
            .clamp(0.0, 255.0)
            .round() as u8;
        buf[idx + 3] = 255;
        return;
    }

    // 一般経路: 逆数 1 回のみ計算し 3 チャネルで共有
    let da = da_u8 as f32 * INV_255;
    let da_inv_sa = da * inv_sa;
    let out_a = sa + da_inv_sa;
    if out_a <= 0.0001 {
        buf[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    let inv_out_a = 1.0 / out_a;
    let w_src_255 = sa * inv_out_a * 255.0;
    let w_dst = da_inv_sa * inv_out_a;

    buf[idx] = (src[0] * w_src_255 + buf[idx] as f32 * w_dst)
        .clamp(0.0, 255.0)
        .round() as u8;
    buf[idx + 1] = (src[1] * w_src_255 + buf[idx + 1] as f32 * w_dst)
        .clamp(0.0, 255.0)
        .round() as u8;
    buf[idx + 2] = (src[2] * w_src_255 + buf[idx + 2] as f32 * w_dst)
        .clamp(0.0, 255.0)
        .round() as u8;
    buf[idx + 3] = (out_a.clamp(0.0, 1.0) * 255.0).round() as u8;
}

/// 同一色の水平スパン `x0..x1` を Porter-Duff `src over dst` で一括合成する。
#[inline]
fn blend_span_solid(buf: &mut [u8], width: usize, y: usize, x0: usize, x1: usize, src: [f32; 4]) {
    if x0 >= x1 {
        return;
    }
    let sa = src[3].clamp(0.0, 1.0);
    if sa <= 0.0001 {
        return;
    }
    let row_start = (y * width + x0) * 4;
    let row_end = (y * width + x1) * 4;
    let span = &mut buf[row_start..row_end];

    let sr_u8 = (src[0].clamp(0.0, 1.0) * 255.0).round() as u8;
    let sg_u8 = (src[1].clamp(0.0, 1.0) * 255.0).round() as u8;
    let sb_u8 = (src[2].clamp(0.0, 1.0) * 255.0).round() as u8;

    // 不透明ソースは背景を読まずにそのまま塗り潰す
    if sa >= 1.0 - 1e-6 {
        let solid = [sr_u8, sg_u8, sb_u8, 255];
        for px in span.as_chunks_mut::<4>().0 {
            *px = solid;
        }
        return;
    }

    let sa_u8 = (sa * 255.0).round() as u8;
    let inv_sa = 1.0 - sa;
    let sr_sa_255 = src[0] * sa * 255.0;
    let sg_sa_255 = src[1] * sa * 255.0;
    let sb_sa_255 = src[2] * sa * 255.0;

    // 同一行では背景アルファが連続一致することが多いため除算係数を直前値でキャッシュする
    let mut cached_da_u8: u8 = 0;
    let mut cached_sr = 0.0_f32;
    let mut cached_sg = 0.0_f32;
    let mut cached_sb = 0.0_f32;
    let mut cached_w_dst = 0.0_f32;
    let mut cached_out_a_u8: u8 = sa_u8;

    for px in span.as_chunks_mut::<4>().0 {
        let da_u8 = px[3];
        if da_u8 == 0 {
            px[0] = sr_u8;
            px[1] = sg_u8;
            px[2] = sb_u8;
            px[3] = sa_u8;
        } else if da_u8 == 255 {
            px[0] = (sr_sa_255 + px[0] as f32 * inv_sa)
                .clamp(0.0, 255.0)
                .round() as u8;
            px[1] = (sg_sa_255 + px[1] as f32 * inv_sa)
                .clamp(0.0, 255.0)
                .round() as u8;
            px[2] = (sb_sa_255 + px[2] as f32 * inv_sa)
                .clamp(0.0, 255.0)
                .round() as u8;
            px[3] = 255;
        } else {
            if da_u8 != cached_da_u8 {
                let da = da_u8 as f32 * INV_255;
                let da_inv_sa = da * inv_sa;
                let out_a = sa + da_inv_sa;
                let inv_out_a = 1.0 / out_a;
                let w_src_255 = sa * inv_out_a * 255.0;
                cached_da_u8 = da_u8;
                cached_sr = src[0] * w_src_255;
                cached_sg = src[1] * w_src_255;
                cached_sb = src[2] * w_src_255;
                cached_w_dst = da_inv_sa * inv_out_a;
                cached_out_a_u8 = (out_a.clamp(0.0, 1.0) * 255.0).round() as u8;
            }
            px[0] = (cached_sr + px[0] as f32 * cached_w_dst)
                .clamp(0.0, 255.0)
                .round() as u8;
            px[1] = (cached_sg + px[1] as f32 * cached_w_dst)
                .clamp(0.0, 255.0)
                .round() as u8;
            px[2] = (cached_sb + px[2] as f32 * cached_w_dst)
                .clamp(0.0, 255.0)
                .round() as u8;
            px[3] = cached_out_a_u8;
        }
    }
}

/// 画素中心 `px + 0.5` が `[cx - half_width, cx + half_width]` に収まる整数範囲 `[start, end)` を返す。
#[inline]
fn span_bounds_around_center(
    cx: f32,
    half_width: f32,
    min_x: usize,
    max_x: usize,
) -> (usize, usize) {
    if half_width < 0.0 || min_x >= max_x {
        return (min_x, min_x);
    }
    let start_f = (cx - half_width - 0.5).ceil();
    let start = if start_f <= min_x as f32 {
        min_x
    } else if start_f >= max_x as f32 {
        return (max_x, max_x);
    } else {
        start_f as usize
    };
    let end_incl_f = (cx + half_width - 0.5).floor();
    let end = if end_incl_f < min_x as f32 {
        min_x
    } else if end_incl_f + 1.0 >= max_x as f32 {
        max_x
    } else {
        (end_incl_f as usize + 1).min(max_x)
    };
    (start, end.max(start))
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
    if rw <= 0.0 || rh <= 0.0 || color[3] <= 0.0001 {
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
    if min_x >= max_x || min_y >= max_y {
        return;
    }

    let r_out = radius + 0.5;
    let r_in = radius - 0.5;
    let r_out_sq = r_out * r_out;
    let r_in_sq = if r_in > 0.0 { r_in * r_in } else { -1.0 };

    for py in min_y..max_y {
        let dy = (py as f32 + 0.5 - cy).abs() - hy;
        if dy >= r_out {
            continue;
        }

        if dy <= 0.0 {
            // 直線胴体行: hypot/sqrt 不要。完全内接スパンを一括塗りし左右端のみ AA 計算
            let (row_min_x, row_max_x) =
                span_bounds_around_center(cx, hx + r_out + 1e-4, min_x, max_x);
            if row_min_x >= row_max_x {
                continue;
            }
            if dy <= r_in {
                let half_in = hx + r_in - 1e-4;
                if half_in >= 0.0 {
                    let (inner_x0, inner_x1) =
                        span_bounds_around_center(cx, half_in, row_min_x, row_max_x);
                    if inner_x0 < inner_x1 {
                        blend_span_solid(buf, w, py, inner_x0, inner_x1, color);
                    }
                    for px in (row_min_x..inner_x0).chain(inner_x1..row_max_x) {
                        let dx = (px as f32 + 0.5 - cx).abs() - hx;
                        let dist = if dx > 0.0 {
                            dx - radius
                        } else {
                            dx.max(dy) - radius
                        };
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
                    continue;
                }
            }
            for px in row_min_x..row_max_x {
                let dx = (px as f32 + 0.5 - cx).abs() - hx;
                let dist = if dx > 0.0 {
                    dx - radius
                } else {
                    dx.max(dy) - radius
                };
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
        } else {
            // 上下角丸帯: 外接幅で横を絞り、内接スパンまたは水平平坦辺スパンを一括合成
            let dy_sq = dy * dy;
            let outer_dx = (r_out_sq - dy_sq).max(0.0).sqrt();
            let (row_min_x, row_max_x) =
                span_bounds_around_center(cx, hx + outer_dx + 1e-4, min_x, max_x);
            if row_min_x >= row_max_x {
                continue;
            }
            if r_in > 0.0 && dy < r_in {
                let inner_dx = (r_in_sq - dy_sq).max(0.0).sqrt();
                let half_in = hx + inner_dx - 1e-4;
                let (inner_x0, inner_x1) =
                    span_bounds_around_center(cx, half_in, row_min_x, row_max_x);
                if inner_x0 < inner_x1 {
                    blend_span_solid(buf, w, py, inner_x0, inner_x1, color);
                }
                for px in (row_min_x..inner_x0).chain(inner_x1..row_max_x) {
                    let dx = (px as f32 + 0.5 - cx).abs() - hx;
                    let dist = if dx > 0.0 {
                        (dx * dx + dy_sq).sqrt() - radius
                    } else {
                        dy - radius
                    };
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
            } else {
                // 上下 AA 境界行: 中央の平坦スパン（dx <= 0）は同一カバレッジで一括合成
                let flat_cov = (0.5 - (dy - radius)).clamp(0.0, 1.0);
                let (flat_x0, flat_x1) =
                    span_bounds_around_center(cx, hx - 1e-4, row_min_x, row_max_x);
                if flat_cov > 0.0 && flat_x0 < flat_x1 {
                    blend_span_solid(
                        buf,
                        w,
                        py,
                        flat_x0,
                        flat_x1,
                        [color[0], color[1], color[2], color[3] * flat_cov],
                    );
                }
                for px in (row_min_x..flat_x0).chain(flat_x1..row_max_x) {
                    let dx = (px as f32 + 0.5 - cx).abs() - hx;
                    let dist = if dx > 0.0 {
                        (dx * dx + dy_sq).sqrt() - radius
                    } else {
                        dy - radius
                    };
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
    if radius <= 0.0 || color[3] <= 0.0001 {
        return;
    }
    let min_x = ((cx - radius - 1.5).floor() as isize).max(0) as usize;
    let max_x = ((cx + radius + 1.5).ceil() as usize).min(w);
    let min_y = ((cy - radius - 1.5).floor() as isize).max(0) as usize;
    let max_y = ((cy + radius + 1.5).ceil() as usize).min(h);
    if min_x >= max_x || min_y >= max_y {
        return;
    }

    let r_out = radius + 0.5;
    let r_out_sq = r_out * r_out;
    let r_in = radius - 0.5;
    let r_in_sq = if r_in > 0.0 { r_in * r_in } else { -1.0 };

    for py in min_y..max_y {
        let dy = py as f32 + 0.5 - cy;
        let dy_sq = dy * dy;
        if dy_sq >= r_out_sq {
            continue;
        }
        let half_out = (r_out_sq - dy_sq).sqrt() + 1e-4;
        let (row_min_x, row_max_x) = span_bounds_around_center(cx, half_out, min_x, max_x);
        if row_min_x >= row_max_x {
            continue;
        }

        if r_in > 0.0 && dy_sq < r_in_sq {
            let half_in = (r_in_sq - dy_sq).sqrt() - 1e-4;
            if half_in > 0.0 {
                let (inner_x0, inner_x1) =
                    span_bounds_around_center(cx, half_in, row_min_x, row_max_x);
                if inner_x0 < inner_x1 {
                    blend_span_solid(buf, w, py, inner_x0, inner_x1, color);
                }
                for px in (row_min_x..inner_x0).chain(inner_x1..row_max_x) {
                    let dx = px as f32 + 0.5 - cx;
                    let dist = (dx * dx + dy_sq).sqrt() - radius;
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
                continue;
            }
        }

        for px in row_min_x..row_max_x {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx * dx + dy_sq).sqrt() - radius;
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

/// 設定ボタン用の歯車アイコン（中空リング + 8 歯）を SDF 線分で描画する。
/// `draw_segment_sdf` の太さ引数は半径（half_thickness）のため `0.65 * s..=0.85 * s` 帯を守る。
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_gear_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    color: [f32; 4],
) {
    let ring_r = 4.3 * s;
    let ring_thick = (0.75 * s).max(0.6);
    let segs = 12;
    for i in 0..segs {
        let a0 = (i as f32) * std::f32::consts::TAU / (segs as f32);
        let a1 = ((i + 1) as f32) * std::f32::consts::TAU / (segs as f32);
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + ring_r * a0.cos(),
            cy + ring_r * a0.sin(),
            cx + ring_r * a1.cos(),
            cy + ring_r * a1.sin(),
            ring_thick,
            color,
        );
    }
    let tooth_r0 = 4.6 * s;
    let tooth_r1 = 6.5 * s;
    let tooth_thick = (0.8 * s).max(0.65);
    for i in 0..8 {
        let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
        let cos = angle.cos();
        let sin = angle.sin();
        draw_segment_sdf(
            buf,
            w,
            h,
            cx + tooth_r0 * cos,
            cy + tooth_r0 * sin,
            cx + tooth_r1 * cos,
            cy + tooth_r1 * sin,
            tooth_thick,
            color,
        );
    }
}

/// 階層メニューの遷移矢印（`<` / `>`）を描画する。
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_chevron_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    is_left: bool,
    color: [f32; 4],
) {
    let dx = 2.4 * s;
    let dy = 3.5 * s;
    let thick = (0.7 * s).max(0.55);
    let (tip_x, end_x) = if is_left {
        (cx - dx * 0.5, cx + dx * 0.5)
    } else {
        (cx + dx * 0.5, cx - dx * 0.5)
    };
    draw_segment_sdf(buf, w, h, end_x, cy - dy, tip_x, cy, thick, color);
    draw_segment_sdf(buf, w, h, tip_x, cy, end_x, cy + dy, thick, color);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_camera_icon(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    color: [f32; 4],
) {
    // カメラ本体輪郭 + 上部台形ファインダー突起 + 中央レンズ。
    // draw_segment_sdf の太さ引数は半径（half_thickness）のため既存アイコンと同等の 0.7 * s（最小 0.6）を使う。
    let cx = cx.round();
    let cy = cy.round();
    let thick = (0.7 * s).max(0.6);

    let body_w = (14.0 * s).max(10.0);
    let body_h = (9.5 * s).max(7.0);
    let x0 = cx - body_w * 0.5;
    let x1 = cx + body_w * 0.5;
    let y0 = cy - body_h * 0.5 + 1.0 * s;
    let y1 = y0 + body_h;

    draw_segment_sdf(buf, w, h, x0, y1, x1, y1, thick, color);
    draw_segment_sdf(buf, w, h, x0, y0, x0, y1, thick, color);
    draw_segment_sdf(buf, w, h, x1, y0, x1, y1, thick, color);

    let hump_w_top = (4.6 * s).max(3.0);
    let hump_w_base = (7.2 * s).max(5.0);
    let hump_y = y0 - (2.2 * s).max(1.5);
    let bl = cx - hump_w_base * 0.5;
    let br = cx + hump_w_base * 0.5;
    let tl = cx - hump_w_top * 0.5;
    let tr = cx + hump_w_top * 0.5;

    draw_segment_sdf(buf, w, h, x0, y0, bl, y0, thick, color);
    draw_segment_sdf(buf, w, h, bl, y0, tl, hump_y, thick, color);
    draw_segment_sdf(buf, w, h, tl, hump_y, tr, hump_y, thick, color);
    draw_segment_sdf(buf, w, h, tr, hump_y, br, y0, thick, color);
    draw_segment_sdf(buf, w, h, br, y0, x1, y0, thick, color);

    let lens_cy = (y0 + y1) * 0.5;
    draw_circle_sdf(buf, w, h, cx, lens_cy, (2.2 * s).max(1.5), color);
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

    let clip_left_px = box_x.ceil().max(0.0) as isize;
    let clip_right_px = (clip_right_x.ceil() as isize).min(w as isize);

    let mut pen_x = start_x;
    for ch in text.chars() {
        let glyph = rasterize_shared_glyph(font, ch, font_size);
        let metrics = glyph.metrics;
        let bitmap = &glyph.bitmap;
        let glyph_x = (pen_x + metrics.xmin as f32).round() as isize;
        let glyph_y = (baseline - metrics.height as f32 - metrics.ymin as f32).round() as isize;
        if metrics.width > 0 && metrics.height > 0 {
            let gy_start = (-glyph_y).max(0) as usize;
            let gy_end = (h as isize - glyph_y).clamp(0, metrics.height as isize) as usize;
            let gx_start = (clip_left_px - glyph_x).max(0) as usize;
            let gx_end = (clip_right_px - glyph_x).clamp(0, metrics.width as isize) as usize;
            for gy in gy_start..gy_end {
                let py = (glyph_y + gy as isize) as usize;
                let row_offset = gy * metrics.width;
                for gx in gx_start..gx_end {
                    let cov_u8 = bitmap[row_offset + gx];
                    if cov_u8 == 0 {
                        continue;
                    }
                    let px = (glyph_x + gx as isize) as usize;
                    let cov = cov_u8 as f32 * INV_255;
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
        pen_x += metrics.advance_width;
        if pen_x >= clip_right_x {
            break;
        }
    }
}
