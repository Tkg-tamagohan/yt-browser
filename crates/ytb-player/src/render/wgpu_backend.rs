use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{mpsc, Mutex, OnceLock};

use crate::error::YtbError;
use crate::hdr::RenderTargetFormat;
use crate::model::{RgbaFrame, Yuv420Frame};

use super::{
    aspect_viewport, overlay_rect_ndc, plane_bytes_for_upload, OverlayQuad, RenderColorOptions,
    SurfaceDrawResult, MAX_OVERLAY_SLOTS,
};

fn render_target_format_to_wgpu(format: RenderTargetFormat) -> wgpu::TextureFormat {
    match format {
        RenderTargetFormat::Bgra8Unorm => wgpu::TextureFormat::Bgra8Unorm,
        RenderTargetFormat::Bgra8UnormSrgb => wgpu::TextureFormat::Bgra8UnormSrgb,
        RenderTargetFormat::Rgba8Unorm => wgpu::TextureFormat::Rgba8Unorm,
        RenderTargetFormat::Rgba8UnormSrgb => wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderTargetFormat::Rgb10a2Unorm => wgpu::TextureFormat::Rgb10a2Unorm,
        RenderTargetFormat::Rgba16Float => wgpu::TextureFormat::Rgba16Float,
    }
}

const SHADER: &str = r#"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

struct ColorParams {
    matrix_kind: u32,
    transfer_kind: u32,
    tone_mapping: u32,
    output_kind: u32,
    source_peak_nits: f32,
    target_peak_nits: f32,
    range_full: u32,
    bit_depth: u32,
    sample_scale: f32,
    plane_layout: u32,
    padding0: u32,
    padding1: u32,
};

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var u_tex: texture_2d<f32>;
@group(0) @binding(2) var v_tex: texture_2d<f32>;
@group(0) @binding(3) var plane_sampler: sampler;
@group(0) @binding(4) var<uniform> color_params: ColorParams;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var out: VertexOutput;
    let position = positions[index];
    out.position = vec4<f32>(position, 0.0, 1.0);
    out.uv = vec2<f32>((position.x + 1.0) * 0.5, (1.0 - position.y) * 0.5);
    return out;
}

fn pq_eotf_channel(encoded: f32) -> f32 {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let powered = pow(clamp(encoded, 0.0, 1.0), 1.0 / m2);
    return pow(max(powered - c1, 0.0) / max(c2 - c3 * powered, 0.0000001), 1.0 / m1);
}

fn pq_encode_channel(linear: f32) -> f32 {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let powered = pow(clamp(linear, 0.0, 1.0), m1);
    return pow((c1 + c2 * powered) / (1.0 + c3 * powered), m2);
}

fn hlg_inverse_channel(encoded: f32) -> f32 {
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;
    if encoded <= 0.5 {
        return encoded * encoded / 3.0;
    }
    return (exp((encoded - c) / a) + b) / 12.0;
}

fn hlg_oetf_channel(linear: f32) -> f32 {
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;
    if linear <= 1.0 / 12.0 {
        return sqrt(max(3.0 * linear, 0.0));
    }
    return a * log(max(12.0 * linear - b, 0.0000001)) + c;
}

fn bt2020_to_bt709(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        1.660491 * rgb.x - 0.587641 * rgb.y - 0.072850 * rgb.z,
        -0.124551 * rgb.x + 1.132900 * rgb.y - 0.008349 * rgb.z,
        -0.018151 * rgb.x - 0.100579 * rgb.y + 1.118730 * rgb.z,
    );
}

fn srgb_encode_channel(linear: f32) -> f32 {
    if linear <= 0.0031308 {
        return 12.92 * linear;
    }
    return 1.055 * pow(max(linear, 0.0), 1.0 / 2.4) - 0.055;
}

fn srgb_decode_channel(encoded: f32) -> f32 {
    let clamped = clamp(encoded, 0.0, 1.0);
    if clamped <= 0.04045 {
        return clamped / 12.92;
    }
    return pow((clamped + 0.055) / 1.055, 2.4);
}

fn hable_curve(x: f32) -> f32 {
    return ((x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14));
}

fn mobius_tone_channel(sig: f32, sig_peak: f32) -> f32 {
    if sig_peak <= 1.000001 {
        return sig;
    }
    let j = 0.3;
    let a = -j * j * (sig_peak - 1.0) / (j * j - 2.0 * j + sig_peak);
    let b = (j * j - 2.0 * j * sig_peak + sig_peak) / max(0.000001, sig_peak - 1.0);
    let scale = (b * b + 2.0 * b * j + j * j) / (b - a);
    if sig <= j {
        return sig;
    }
    return scale * (sig + a) / (sig + b);
}

fn reinhard_tone_channel(sig: f32, sig_peak: f32) -> f32 {
    let contrast = 0.5;
    let offset = (1.0 - contrast) / contrast;
    let scale = (sig_peak + offset) / max(sig_peak, 0.000001);
    return sig / max(sig + offset, 0.000001) * scale;
}

fn gamma_tone_channel(sig: f32, sig_peak: f32) -> f32 {
    let cutoff = 0.05;
    let gamma = 1.0 / 1.8;
    let scale = pow(cutoff / max(sig_peak, 0.000001), gamma) / cutoff;
    if sig <= cutoff {
        return scale * sig;
    }
    return pow(max(sig, 0.0) / max(sig_peak, 0.000001), gamma);
}

fn smoothstep_unit(edge0: f32, edge1: f32, value: f32) -> f32 {
    if edge0 == edge1 {
        return f32(value >= edge0);
    }
    let x = clamp((value - edge0) / (edge1 - edge0), 0.0, 1.0);
    return x * x * (3.0 - 2.0 * x);
}

fn spline_tone_channel(sig: f32, sig_peak: f32) -> f32 {
    // libplacebo / mpv の single-pivot hyperbolic spline を PQ 符号域で評価する。
    // ここでは黒レベル 0・静的メタデータのみを使い、scene average 不明時の既定 knee を使う。
    let output_peak_nits = 100.0;
    let input_peak_nits = max(sig_peak * output_peak_nits, output_peak_nits);
    let input_nits = clamp(sig, 0.0, sig_peak) * output_peak_nits;
    let input_max = pq_encode_channel(input_peak_nits / 10000.0);
    let output_max = pq_encode_channel(output_peak_nits / 10000.0);
    var x = pq_encode_channel(clamp(input_nits, 0.0, input_peak_nits) / 10000.0);

    let knee_min = 0.1;
    let knee_max = 0.8;
    var src_pivot = input_max * 0.4;
    src_pivot = clamp(src_pivot, input_max * knee_min, input_max * knee_max);
    let target_ratio = src_pivot / max(input_max, 0.0000001);
    let adapted = output_max * target_ratio;
    let dst_knee_min = output_max * knee_min;
    let dst_knee_max = output_max * knee_max;
    var adaptation = 0.3;
    adaptation = mix(1.0, adaptation, smoothstep_unit(0.0, dst_knee_min, src_pivot));
    var dst_pivot = mix(min(src_pivot, dst_knee_max), adapted, adaptation);
    dst_pivot = max(dst_pivot, dst_knee_min);

    var slope = dst_pivot / max(src_pivot, 0.0000001);
    let ratio = clamp(1.5 * (input_max / max(output_max, 0.0000001) - 1.0), 0.2, 1.2);
    slope = pow(slope, 0.5 * ratio);

    let in_min = -src_pivot;
    let in_max = input_max - src_pivot;
    let out_min = -dst_pivot;
    let out_max = output_max - dst_pivot;
    let linear = 0.9 * 0.15;
    var xu = 0.0;
    if slope * in_max > out_max {
        xu = linear * out_max / max(slope, 0.0000001);
    }
    let yu = slope * xu;
    let pk = (slope * in_min - out_min) / max(out_min * in_min, 0.0000001);
    let qk = (slope * (in_max - xu) - (out_max - yu))
        / max((out_max - yu) * (in_max - xu), 0.0000001);

    x = x - src_pivot;
    if x > xu {
        x = yu + slope * (x - xu) / (1.0 + qk * (x - xu));
    } else if x > 0.0 {
        x = x * slope;
    } else {
        x = slope * x / (1.0 + pk * x);
    }
    x = clamp(x + dst_pivot, 0.0, output_max);
    let output_nits = pq_eotf_channel(x) * 10000.0;
    return clamp(output_nits / output_peak_nits, 0.0, 1.0);
}

fn bt2446a_tone_channel(sig: f32, sig_peak: f32, dst_peak: f32) -> f32 {
    let output_peak_nits = max(dst_peak * 203.0, 1.0);
    let input_peak_nits = max(sig_peak * output_peak_nits, output_peak_nits);
    let input_nits = max(sig, 0.0) * output_peak_nits;
    let phdr = 1.0 + 32.0 * pow(input_peak_nits / 10000.0, 1.0 / 2.4);
    let psdr = 1.0 + 32.0 * pow(output_peak_nits / 10000.0, 1.0 / 2.4);
    let input_normalized = clamp(input_nits / input_peak_nits, 0.0, 1.0);
    var x = pow(input_normalized, 1.0 / 2.4);
    x = log(1.0 + (phdr - 1.0) * x) / log(phdr);
    if x <= 0.7399 {
        x = 1.0770 * x;
    } else if x < 0.9909 {
        x = (-1.1510 * x + 2.7811) * x - 0.6302;
    } else {
        x = 0.5 * x + 0.5;
    }
    x = (pow(psdr, x) - 1.0) / (psdr - 1.0);
    let white = pow(output_peak_nits, 1.0 / 2.4);
    let output_nits = pow(max(white * x, 0.0), 2.4);
    return clamp(output_nits / output_peak_nits, 0.0, 1.0);
}

fn bt2390_tone_channel(sig: f32, sig_peak: f32, dst_peak: f32) -> f32 {
    // BT.2390 の EETF。PQ 符号へ写してから、mpv と同じ区分的 Hermite spline を適用する。
    let encoded_sig = pq_encode_channel(sig * 203.0 / 10000.0);
    let encoded_peak = max(pq_encode_channel(sig_peak * 203.0 / 10000.0), 0.0000001);
    let scale = 1.0 / encoded_peak;
    let normalized_sig = encoded_sig * scale;
    let max_lum = pq_encode_channel(dst_peak * 203.0 / 10000.0) * scale;
    let ks = 1.5 * max_lum - 0.5;
    var mapped = normalized_sig;
    if normalized_sig >= ks {
        let tb = clamp((normalized_sig - ks) / max(1.0 - ks, 0.0000001), 0.0, 1.0);
        let tb2 = tb * tb;
        let tb3 = tb2 * tb;
        mapped = (2.0 * tb3 - 3.0 * tb2 + 1.0) * ks
            + (tb3 - 2.0 * tb2 + tb) * (1.0 - ks)
            + (-2.0 * tb3 + 3.0 * tb2) * max_lum;
    }
    let encoded_out = mapped * encoded_peak;
    let linear_ref = pq_eotf_channel(encoded_out) * (10000.0 / 203.0);
    return clamp(linear_ref / max(dst_peak, 0.0000001), 0.0, 1.0);
}

fn decode_yuv(y: f32, u: f32, v: f32) -> vec3<f32> {
    let quantum = exp2(f32(color_params.bit_depth - 8u));
    let max_code = exp2(f32(color_params.bit_depth)) - 1.0;
    let center = 128.0 * quantum / max_code;
    var yy = y;
    var uu = u - center;
    var vv = v - center;
    if color_params.range_full == 0u {
        let black = 16.0 * quantum / max_code;
        let y_scale = max_code / (219.0 * quantum);
        let uv_scale = max_code / (224.0 * quantum);
        yy = y_scale * (y - black);
        uu = uv_scale * (u - center);
        vv = uv_scale * (v - center);
    }
    if color_params.matrix_kind == 2u {
        return vec3<f32>(
            yy + 1.474600 * vv,
            yy - 0.164553 * uu - 0.571353 * vv,
            yy + 1.881400 * uu,
        );
    }
    if color_params.matrix_kind == 1u {
        return vec3<f32>(
            yy + 1.574800 * vv,
            yy - 0.187324 * uu - 0.468124 * vv,
            yy + 1.855600 * uu,
        );
    }
    // 正規化済み輝度と色差へ ITU-R BT.601 の標準係数を適用する。
    return vec3<f32>(
        yy + 1.402000 * vv,
        yy - 0.344136 * uu - 0.714136 * vv,
        yy + 1.772000 * uu,
    );
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let y = textureSample(y_tex, plane_sampler, input.uv).r * color_params.sample_scale;
    var u = 0.0;
    var v = 0.0;
    if color_params.plane_layout == 1u {
        let uv = textureSample(u_tex, plane_sampler, input.uv).rg * color_params.sample_scale;
        u = uv.x;
        v = uv.y;
    } else {
        u = textureSample(u_tex, plane_sampler, input.uv).r * color_params.sample_scale;
        v = textureSample(v_tex, plane_sampler, input.uv).r * color_params.sample_scale;
    }
    let encoded_rgb = decode_yuv(y, u, v);

    if color_params.transfer_kind == 0u {
        var sdr_rgb = clamp(encoded_rgb, vec3<f32>(0.0), vec3<f32>(1.0));
        if color_params.output_kind == 1u {
            sdr_rgb = vec3<f32>(
                srgb_decode_channel(sdr_rgb.x),
                srgb_decode_channel(sdr_rgb.y),
                srgb_decode_channel(sdr_rgb.z),
            );
        }
        return vec4<f32>(sdr_rgb, 1.0);
    }

    var linear_bt2020 = encoded_rgb;
    if color_params.transfer_kind == 1u {
        linear_bt2020 = vec3<f32>(
            pq_eotf_channel(encoded_rgb.x),
            pq_eotf_channel(encoded_rgb.y),
            pq_eotf_channel(encoded_rgb.z),
        );
    } else {
        linear_bt2020 = vec3<f32>(
            hlg_inverse_channel(encoded_rgb.x),
            hlg_inverse_channel(encoded_rgb.y),
            hlg_inverse_channel(encoded_rgb.z),
        );
    }

    let source_peak = max(color_params.source_peak_nits, 1.0);
    var reference_peak = 10000.0;
    if color_params.transfer_kind == 2u {
        reference_peak = 1000.0;
    }
    let normalized = linear_bt2020 * (reference_peak / source_peak);

    if color_params.output_kind == 2u {
        let hdr_linear = clamp(normalized * (source_peak / reference_peak), vec3<f32>(0.0), vec3<f32>(1.0));
        return vec4<f32>(
            pq_encode_channel(hdr_linear.x),
            pq_encode_channel(hdr_linear.y),
            pq_encode_channel(hdr_linear.z),
            1.0,
        );
    }
    if color_params.output_kind == 3u {
        let hdr_linear = clamp(normalized * (source_peak / reference_peak), vec3<f32>(0.0), vec3<f32>(1.0));
        return vec4<f32>(
            hlg_oetf_channel(hdr_linear.x),
            hlg_oetf_channel(hdr_linear.y),
            hlg_oetf_channel(hdr_linear.z),
            1.0,
        );
    }
    if color_params.output_kind == 4u {
        let scrgb = bt2020_to_bt709(linear_bt2020 * (reference_peak / 100.0));
        return vec4<f32>(clamp(scrgb, vec3<f32>(0.0), vec3<f32>(64.0)), 1.0);
    }

    let ref_units = linear_bt2020 * (reference_peak / 203.0);
    let sig_peak = max(source_peak / 203.0, 0.0000001);
    let dst_peak = max(color_params.target_peak_nits / 203.0, 0.0000001);
    var tone_mapped = vec3<f32>(0.0);
    let normalized_rgb = ref_units / vec3<f32>(dst_peak);
    let normalized_peak = max(sig_peak / dst_peak, 1.0);
    if color_params.tone_mapping == 0u {
        tone_mapped = clamp(normalized_rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    } else if color_params.tone_mapping == 1u {
        tone_mapped = vec3<f32>(
            mobius_tone_channel(normalized_rgb.x, normalized_peak),
            mobius_tone_channel(normalized_rgb.y, normalized_peak),
            mobius_tone_channel(normalized_rgb.z, normalized_peak),
        );
    } else if color_params.tone_mapping == 2u {
        tone_mapped = vec3<f32>(
            reinhard_tone_channel(normalized_rgb.x, normalized_peak),
            reinhard_tone_channel(normalized_rgb.y, normalized_peak),
            reinhard_tone_channel(normalized_rgb.z, normalized_peak),
        );
    } else if color_params.tone_mapping == 3u {
        let exposure = max(sig_peak / dst_peak, 1.0);
        tone_mapped = vec3<f32>(
            hable_curve(normalized_rgb.x) / hable_curve(exposure),
            hable_curve(normalized_rgb.y) / hable_curve(exposure),
            hable_curve(normalized_rgb.z) / hable_curve(exposure),
        );
    } else if color_params.tone_mapping == 4u {
        tone_mapped = vec3<f32>(
            gamma_tone_channel(normalized_rgb.x, normalized_peak),
            gamma_tone_channel(normalized_rgb.y, normalized_peak),
            gamma_tone_channel(normalized_rgb.z, normalized_peak),
        );
    } else if color_params.tone_mapping == 5u {
        tone_mapped = min(1.0 / normalized_peak, 1.0) * normalized_rgb;
    } else if color_params.tone_mapping == 6u {
        tone_mapped = vec3<f32>(
            spline_tone_channel(normalized_rgb.x, normalized_peak),
            spline_tone_channel(normalized_rgb.y, normalized_peak),
            spline_tone_channel(normalized_rgb.z, normalized_peak),
        );
    } else if color_params.tone_mapping == 7u {
        tone_mapped = vec3<f32>(
            bt2390_tone_channel(ref_units.x, sig_peak, dst_peak),
            bt2390_tone_channel(ref_units.y, sig_peak, dst_peak),
            bt2390_tone_channel(ref_units.z, sig_peak, dst_peak),
        );
    } else {
        tone_mapped = vec3<f32>(
            bt2446a_tone_channel(normalized_rgb.x, normalized_peak, dst_peak),
            bt2446a_tone_channel(normalized_rgb.y, normalized_peak, dst_peak),
            bt2446a_tone_channel(normalized_rgb.z, normalized_peak, dst_peak),
        );
    }
    tone_mapped = clamp(tone_mapped, vec3<f32>(0.0), vec3<f32>(1.0));
    let linear_bt709 = clamp(bt2020_to_bt709(tone_mapped), vec3<f32>(0.0), vec3<f32>(1.0));
    var output_rgb = vec3<f32>(
        clamp(srgb_encode_channel(linear_bt709.x), 0.0, 1.0),
        clamp(srgb_encode_channel(linear_bt709.y), 0.0, 1.0),
        clamp(srgb_encode_channel(linear_bt709.z), 0.0, 1.0),
    );
    if color_params.output_kind == 1u {
        output_rgb = vec3<f32>(
            srgb_decode_channel(output_rgb.x),
            srgb_decode_channel(output_rgb.y),
            srgb_decode_channel(output_rgb.z),
        );
    }
    return vec4<f32>(output_rgb, 1.0);
}
"#;

const OVERLAY_SHADER: &str = r#"
struct OverlayVertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

struct OverlayParams {
    rect_ndc: vec4<f32>,
    output_kind: u32,
    pad0: u32,
    pad1: u32,
    pad2: u32,
};

@group(0) @binding(0) var overlay_tex: texture_2d<f32>;
@group(0) @binding(1) var overlay_sampler: sampler;
@group(0) @binding(2) var<uniform> overlay_params: OverlayParams;

@vertex
fn vs_overlay_main(@builtin(vertex_index) index: u32) -> OverlayVertexOutput {
    let x_left = overlay_params.rect_ndc.x;
    let y_bottom = overlay_params.rect_ndc.y;
    let x_right = overlay_params.rect_ndc.z;
    let y_top = overlay_params.rect_ndc.w;
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(x_left, y_top),
        vec2<f32>(x_right, y_top),
        vec2<f32>(x_right, y_bottom),
        vec2<f32>(x_left, y_top),
        vec2<f32>(x_right, y_bottom),
        vec2<f32>(x_left, y_bottom),
    );
    var uvs = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    var out: OverlayVertexOutput;
    out.position = vec4<f32>(positions[index], 0.0, 1.0);
    out.uv = uvs[index];
    return out;
}

fn overlay_srgb_decode(encoded: f32) -> f32 {
    let clamped = clamp(encoded, 0.0, 1.0);
    if clamped <= 0.04045 {
        return clamped / 12.92;
    }
    return pow((clamped + 0.055) / 1.055, 2.4);
}

fn overlay_bt709_to_bt2020(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        0.627404 * rgb.x + 0.329283 * rgb.y + 0.043313 * rgb.z,
        0.069097 * rgb.x + 0.919541 * rgb.y + 0.011362 * rgb.z,
        0.016391 * rgb.x + 0.088013 * rgb.y + 0.895596 * rgb.z,
    );
}

fn overlay_pq_encode(linear_val: f32) -> f32 {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let powered = pow(clamp(linear_val, 0.0, 1.0), m1);
    return pow((c1 + c2 * powered) / (1.0 + c3 * powered), m2);
}

fn overlay_hlg_oetf(linear_val: f32) -> f32 {
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;
    if linear_val <= 1.0 / 12.0 {
        return sqrt(max(3.0 * linear_val, 0.0));
    }
    return a * log(max(12.0 * linear_val - b, 0.0000001)) + c;
}

@fragment
fn fs_overlay_main(input: OverlayVertexOutput) -> @location(0) vec4<f32> {
    let rgba = textureSample(overlay_tex, overlay_sampler, input.uv);
    let srgb = clamp(rgba.rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    if overlay_params.output_kind == 0u {
        return vec4<f32>(srgb, rgba.a);
    }
    let linear_bt709 = vec3<f32>(
        overlay_srgb_decode(srgb.x),
        overlay_srgb_decode(srgb.y),
        overlay_srgb_decode(srgb.z),
    );
    if overlay_params.output_kind == 1u {
        return vec4<f32>(linear_bt709, rgba.a);
    }
    if overlay_params.output_kind == 2u {
        let linear_bt2020 = clamp(overlay_bt709_to_bt2020(linear_bt709), vec3<f32>(0.0), vec3<f32>(1.0))
            * (203.0 / 10000.0);
        return vec4<f32>(
            overlay_pq_encode(linear_bt2020.x),
            overlay_pq_encode(linear_bt2020.y),
            overlay_pq_encode(linear_bt2020.z),
            rgba.a,
        );
    }
    if overlay_params.output_kind == 3u {
        let linear_bt2020 = clamp(overlay_bt709_to_bt2020(linear_bt709), vec3<f32>(0.0), vec3<f32>(1.0))
            * (203.0 / 1000.0);
        return vec4<f32>(
            overlay_hlg_oetf(linear_bt2020.x),
            overlay_hlg_oetf(linear_bt2020.y),
            overlay_hlg_oetf(linear_bt2020.z),
            rgba.a,
        );
    }
    let scrgb = linear_bt709 * (203.0 / 100.0);
    return vec4<f32>(clamp(scrgb, vec3<f32>(0.0), vec3<f32>(64.0)), rgba.a);
}
"#;

struct OverlayGpuResource {
    width: u32,
    height: u32,
    texture: wgpu::Texture,
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    uploaded_revision: u64,
    last_params: Option<[u32; 8]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PlaneResourceKey {
    width: u32,
    height: u32,
    texture_format: wgpu::TextureFormat,
    plane_layout: crate::model::Yuv420PlaneLayout,
}

struct PlaneResources {
    y_texture: wgpu::Texture,
    u_texture: wgpu::Texture,
    v_texture: Option<wgpu::Texture>,
    uniform_buffer: wgpu::Buffer,
    last_uniform_bytes: Option<[u8; 48]>,
    bind_group: wgpu::BindGroup,
    uploaded_frame_id: Option<u64>,
    texture_uploads: u64,
}

/// wgpu device/queue を再利用する YUV420P 描画器。
/// surface の有無に依存せず、オフスクリーン描画と surface 描画の双方へ使う。
pub struct GpuYuvRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    shader: wgpu::ShaderModule,
    bind_group_layout: wgpu::BindGroupLayout,
    overlay_shader: wgpu::ShaderModule,
    overlay_bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pipelines: Mutex<HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>>,
    overlay_pipelines: Mutex<HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>>,
    overlay_resources: Mutex<[Option<OverlayGpuResource>; MAX_OVERLAY_SLOTS]>,
    plane_resources: Mutex<HashMap<PlaneResourceKey, PlaneResources>>,
}

impl GpuYuvRenderer {
    /// ヘッドレス検証用の `wgpu::Instance` と `wgpu::Adapter` を生成する。
    fn create_headless_instance_and_adapter() -> Result<(wgpu::Instance, wgpu::Adapter), YtbError> {
        pollster::block_on(Self::create_headless_instance_and_adapter_async())
    }

    async fn create_headless_instance_and_adapter_async(
    ) -> Result<(wgpu::Instance, wgpu::Adapter), YtbError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let options = |force_fallback_adapter| wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::None,
            force_fallback_adapter,
            compatible_surface: None,
            apply_limit_buckets: false,
        };
        let adapter = match instance.request_adapter(&options(false)).await {
            Ok(adapter) => adapter,
            Err(first_error) => {
                instance
                    .request_adapter(&options(true))
                    .await
                    .map_err(|fallback_error| {
                        YtbError::Render(format!(
                        "wgpu adapter を取得できません: {first_error}; fallback: {fallback_error}"
                    ))
                    })?
            }
        };
        Ok((instance, adapter))
    }

    /// ヘッドレス用の `wgpu::Instance` と `wgpu::Adapter` をプロセス内で共有して返す。
    /// Mesa lavapipe で反復生成・破棄しないよう一度だけ初期化し、失敗時はキャッシュしない。
    fn shared_headless_instance_and_adapter(
    ) -> Result<&'static (wgpu::Instance, wgpu::Adapter), YtbError> {
        static SHARED: OnceLock<(wgpu::Instance, wgpu::Adapter)> = OnceLock::new();
        static INIT_LOCK: Mutex<()> = Mutex::new(());
        if let Some(cached) = SHARED.get() {
            return Ok(cached);
        }
        let _guard = crate::sync::lock_or_recover(&INIT_LOCK);
        if let Some(cached) = SHARED.get() {
            return Ok(cached);
        }
        let created = Self::create_headless_instance_and_adapter()?;
        let _ = SHARED.set(created);
        SHARED.get().ok_or_else(|| {
            YtbError::Render("共有 headless wgpu adapter を取得できません".to_string())
        })
    }

    /// 既存の `wgpu::Adapter` からヘッドレス描画器を作る（`wgpu::Device` は共有しない）。
    fn new_headless_from_adapter(adapter: &wgpu::Adapter) -> Result<Self, YtbError> {
        pollster::block_on(Self::from_adapter(adapter))
    }

    /// ヘッドレス検証用にプロセス内共有の instance/adapter から描画器を作る。
    /// 状態汚染を防ぐため、`wgpu::Device` と `wgpu::Queue` は呼び出しごとに新規作成する。
    pub fn new_headless() -> Result<Self, YtbError> {
        let (_instance, adapter) = Self::shared_headless_instance_and_adapter()?;
        Self::new_headless_from_adapter(adapter)
    }

    /// surface 互換の adapter で描画器を作り、surface capabilities を返す。
    pub fn new_for_surface(
        instance: &wgpu::Instance,
        surface: &wgpu::Surface<'_>,
    ) -> Result<(Self, wgpu::SurfaceCapabilities), YtbError> {
        pollster::block_on(Self::new_for_surface_async(instance, surface))
    }

    async fn new_for_surface_async(
        instance: &wgpu::Instance,
        surface: &wgpu::Surface<'_>,
    ) -> Result<(Self, wgpu::SurfaceCapabilities), YtbError> {
        let options = |force_fallback_adapter| wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::None,
            force_fallback_adapter,
            compatible_surface: Some(surface),
            apply_limit_buckets: false,
        };
        let adapter = match instance.request_adapter(&options(false)).await {
            Ok(adapter) => adapter,
            Err(first_error) => instance
                .request_adapter(&options(true))
                .await
                .map_err(|fallback_error| {
                    YtbError::Render(format!(
                        "surface 対応 wgpu adapter を取得できません: {first_error}; fallback: {fallback_error}"
                    ))
                })?,
        };
        let capabilities = surface.get_capabilities(&adapter);
        let renderer = Self::from_adapter(&adapter).await?;
        Ok((renderer, capabilities))
    }

    async fn from_adapter(adapter: &wgpu::Adapter) -> Result<Self, YtbError> {
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("ytb-player-video-device"),
                required_features: adapter.features() & wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                ..Default::default()
            })
            .await
            .map_err(|e| YtbError::Render(format!("wgpu device を取得できません: {e}")))?;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv420-bt601-shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv420-bind-group-layout"),
            entries: &[
                plane_layout_entry(0),
                plane_layout_entry(1),
                plane_layout_entry(2),
                sampler_layout_entry(3),
                uniform_layout_entry(4),
            ],
        });
        let overlay_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("titlebar-overlay-shader"),
            source: wgpu::ShaderSource::Wgsl(OVERLAY_SHADER.into()),
        });
        let overlay_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("titlebar-overlay-bind-group-layout"),
                entries: &[
                    plane_layout_entry(0),
                    sampler_layout_entry(1),
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None::<NonZeroU32>,
                    },
                ],
            });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("yuv420-linear-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        Ok(Self {
            device,
            queue,
            shader,
            bind_group_layout,
            overlay_shader,
            overlay_bind_group_layout,
            sampler,
            pipelines: Mutex::new(HashMap::new()),
            overlay_pipelines: Mutex::new(HashMap::new()),
            overlay_resources: Mutex::new([None, None, None]),
            plane_resources: Mutex::new(HashMap::new()),
        })
    }

    #[cfg(test)]
    pub(super) fn plane_cache_len(&self) -> usize {
        crate::sync::lock_or_recover(&self.plane_resources).len()
    }

    #[cfg(test)]
    pub(super) fn total_texture_uploads(&self) -> u64 {
        crate::sync::lock_or_recover(&self.plane_resources)
            .values()
            .map(|entry| entry.texture_uploads)
            .sum()
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// オフスクリーン RGBA8 テクスチャへ描画し、CPU readback する。
    pub fn render_offscreen(&self, frame: &Yuv420Frame) -> Result<RgbaFrame, YtbError> {
        self.render_offscreen_with_options(frame, &RenderColorOptions::default())
    }

    /// 色メタデータとトーンマッピング設定を使ってオフスクリーン描画する。
    pub fn render_offscreen_with_options(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
    ) -> Result<RgbaFrame, YtbError> {
        let (width, height, pixels) =
            self.render_offscreen_raw(frame, options, RenderTargetFormat::Rgba8Unorm)?;
        Ok(RgbaFrame {
            width,
            height,
            pixels,
        })
    }

    pub(super) fn render_offscreen_raw(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        format: RenderTargetFormat,
    ) -> Result<(u32, u32, Vec<u8>), YtbError> {
        self.render_offscreen_raw_viewport(frame, options, format, frame.width, frame.height, None)
    }

    pub(super) fn render_offscreen_raw_viewport(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        format: RenderTargetFormat,
        output_width: u32,
        output_height: u32,
        viewport: Option<(f32, f32, f32, f32)>,
    ) -> Result<(u32, u32, Vec<u8>), YtbError> {
        frame.validate()?;
        let format = render_target_format_to_wgpu(format);
        let bytes_per_pixel = match format {
            wgpu::TextureFormat::Rgba8Unorm => 4,
            wgpu::TextureFormat::Rgba16Float => 8,
            _ => {
                return Err(YtbError::InvalidInput(format!(
                    "offscreen readback は {format:?} に対応しません"
                )))
            }
        };
        let width = output_width;
        let height = output_height;
        let output_size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let output_texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("rgba-output"),
            size: output_size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let output_view = output_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.frame_resources(frame, options)?;
        let pipeline = self.pipeline_for_format(format)?;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("yuv420-render-encoder"),
            });
        encode_draw(
            &mut encoder,
            &output_view,
            &pipeline,
            &bind_group,
            "yuv420-offscreen-pass",
            viewport,
        );

        let bytes_per_row = width
            .checked_mul(bytes_per_pixel)
            .ok_or_else(|| YtbError::InvalidInput("RGBA 行バイト数が u32 に収まりません".into()))?;
        let padded_bytes_per_row_u64 = u64::from(bytes_per_row).div_ceil(256) * 256;
        let padded_bytes_per_row = u32::try_from(padded_bytes_per_row_u64)
            .map_err(|_| YtbError::InvalidInput("RGBA 行バイト数が大きすぎます".into()))?;
        let output_buffer_size = padded_bytes_per_row_u64
            .checked_mul(u64::from(height))
            .ok_or_else(|| YtbError::InvalidInput("RGBA 出力寸法が大きすぎます".into()))?;
        let output_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rgba-readback-buffer"),
            size: output_buffer_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &output_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &output_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            output_size,
        );
        self.queue.submit([encoder.finish()]);
        drop(bind_group);

        let slice = output_buffer.slice(..);
        let (sender, receiver) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| YtbError::Render(format!("wgpu poll に失敗しました: {e}")))?;
        receiver
            .recv()
            .map_err(|e| YtbError::Render(format!("map 通知を受信できません: {e}")))?
            .map_err(|e| YtbError::Render(format!("readback buffer を map できません: {e}")))?;

        let mapped = slice.get_mapped_range().map_err(|e| {
            YtbError::Render(format!("readback buffer の範囲を取得できません: {e}"))
        })?;
        let pixel_len_u64 = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|px| px.checked_mul(u64::from(bytes_per_pixel)))
            .ok_or_else(|| YtbError::InvalidInput("RGBA ピクセル数が大きすぎます".into()))?;
        let pixel_len = usize::try_from(pixel_len_u64)
            .map_err(|_| YtbError::InvalidInput("RGBA ピクセル数が usize に収まりません".into()))?;
        let mut pixels = Vec::with_capacity(pixel_len);
        for row in 0..height {
            let start =
                usize::try_from(u64::from(row) * padded_bytes_per_row_u64).map_err(|_| {
                    YtbError::InvalidInput("RGBA readback 位置が usize に収まりません".into())
                })?;
            let end = start + bytes_per_row as usize;
            pixels.extend_from_slice(&mapped[start..end]);
        }
        drop(mapped);
        output_buffer.unmap();

        Ok((width, height, pixels))
    }

    /// 現在の surface texture へ描画して present する。
    pub fn render_to_surface(
        &self,
        frame: &Yuv420Frame,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
    ) -> SurfaceDrawResult {
        self.render_to_surface_with_options(frame, surface, config, &RenderColorOptions::default())
    }

    /// 色メタデータとトーンマッピング設定を使って surface へ描画する。
    pub fn render_to_surface_with_options(
        &self,
        frame: &Yuv420Frame,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
        options: &RenderColorOptions,
    ) -> SurfaceDrawResult {
        self.render_to_surface_with_options_and_overlay(frame, surface, config, options, &[])
    }

    /// 色メタデータ・トーンマッピング設定と複数オーバーレイを同一 CommandEncoder で合成して surface へ描画する。
    pub fn render_to_surface_with_options_and_overlay(
        &self,
        frame: &Yuv420Frame,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
        options: &RenderColorOptions,
        overlays: &[OverlayQuad<'_>],
    ) -> SurfaceDrawResult {
        if let Err(error) = frame.validate() {
            return SurfaceDrawResult::Failed(error.to_string());
        }
        let surface_texture = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return SurfaceDrawResult::Skipped
            }
            wgpu::CurrentSurfaceTexture::Outdated => return SurfaceDrawResult::Outdated,
            wgpu::CurrentSurfaceTexture::Lost => return SurfaceDrawResult::Lost,
            wgpu::CurrentSurfaceTexture::Validation => {
                return SurfaceDrawResult::Failed(
                    "surface texture の取得で validation error".into(),
                )
            }
        };
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let result = self.frame_resources(frame, options).and_then(|bind_group| {
            let pipeline = self.pipeline_for_format(config.format)?;
            let overlay_draw = if !overlays.is_empty() {
                let ovl_pipeline = self.overlay_pipeline_for_format(config.format)?;
                let mut bind_groups = Vec::with_capacity(overlays.len());
                for &quad in overlays {
                    if quad.width == 0 || quad.height == 0 {
                        continue;
                    }
                    bind_groups.push(self.overlay_resources(
                        quad,
                        config.width,
                        config.height,
                        options.output_kind(),
                    )?);
                }
                if bind_groups.is_empty() {
                    None
                } else {
                    Some((ovl_pipeline, bind_groups))
                }
            } else {
                None
            };
            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("yuv420-surface-encoder"),
                });
            encode_draw(
                &mut encoder,
                &view,
                &pipeline,
                &bind_group,
                "yuv420-surface-pass",
                aspect_viewport(config.width, config.height, frame.display_aspect_ratio()),
            );
            if let Some((ovl_pipeline, ovl_bind_groups)) = overlay_draw.as_ref() {
                encode_overlays_draw(&mut encoder, &view, ovl_pipeline, ovl_bind_groups);
            }
            self.queue.submit([encoder.finish()]);
            drop(overlay_draw);
            drop(bind_group);
            Ok(())
        });
        match result {
            Ok(()) => {
                self.queue.present(surface_texture);
                SurfaceDrawResult::Presented
            }
            Err(error) => SurfaceDrawResult::Failed(error.to_string()),
        }
    }

    /// 現在の surface texture を黒でクリアして present する。
    pub fn clear_surface(&self, surface: &wgpu::Surface<'_>) -> SurfaceDrawResult {
        self.clear_surface_inner(surface, None)
    }

    /// 現在の surface texture を黒でクリアし、必要なら複数オーバーレイを合成して present する。
    pub fn clear_surface_with_overlay(
        &self,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
        overlays: &[OverlayQuad<'_>],
        output_kind: u32,
    ) -> SurfaceDrawResult {
        let overlay = (!overlays.is_empty()).then_some((config, overlays, output_kind));
        self.clear_surface_inner(surface, overlay)
    }

    fn clear_surface_inner(
        &self,
        surface: &wgpu::Surface<'_>,
        overlay: Option<(&wgpu::SurfaceConfiguration, &[OverlayQuad<'_>], u32)>,
    ) -> SurfaceDrawResult {
        let surface_texture = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return SurfaceDrawResult::Skipped
            }
            wgpu::CurrentSurfaceTexture::Outdated => return SurfaceDrawResult::Outdated,
            wgpu::CurrentSurfaceTexture::Lost => return SurfaceDrawResult::Lost,
            wgpu::CurrentSurfaceTexture::Validation => {
                return SurfaceDrawResult::Failed(
                    "surface texture の取得で validation error".into(),
                )
            }
        };
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let overlay_draw = match overlay {
            Some((config, quads, output_kind)) => {
                match self
                    .overlay_pipeline_for_format(config.format)
                    .and_then(|pipeline| {
                        let mut bind_groups = Vec::with_capacity(quads.len());
                        for &quad in quads {
                            if quad.width == 0 || quad.height == 0 {
                                continue;
                            }
                            bind_groups.push(self.overlay_resources(
                                quad,
                                config.width,
                                config.height,
                                output_kind,
                            )?);
                        }
                        Ok((!bind_groups.is_empty()).then_some((pipeline, bind_groups)))
                    }) {
                    Ok(pair) => pair,
                    Err(error) => return SurfaceDrawResult::Failed(error.to_string()),
                }
            }
            None => None,
        };
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("surface-clear-encoder"),
            });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("surface-clear-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        if let Some((ovl_pipeline, ovl_bind_groups)) = overlay_draw.as_ref() {
            encode_overlays_draw(&mut encoder, &view, ovl_pipeline, ovl_bind_groups);
        }
        self.queue.submit([encoder.finish()]);
        drop(overlay_draw);
        self.queue.present(surface_texture);
        SurfaceDrawResult::Presented
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_offscreen_with_overlay_for_test(
        &self,
        frame: Option<&Yuv420Frame>,
        options: &RenderColorOptions,
        format: RenderTargetFormat,
        output_width: u32,
        output_height: u32,
        overlays: &[OverlayQuad<'_>],
        overlay_output_kind: u32,
    ) -> Result<(u32, u32, Vec<u8>), YtbError> {
        if let Some(f) = frame {
            f.validate()?;
        }
        let format = render_target_format_to_wgpu(format);
        let bytes_per_pixel = match format {
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgb10a2Unorm => 4_u32,
            wgpu::TextureFormat::Rgba16Float => 8_u32,
            _ => {
                return Err(YtbError::InvalidInput(format!(
                    "overlay test readback は {format:?} に対応しません"
                )))
            }
        };
        let output_size = wgpu::Extent3d {
            width: output_width,
            height: output_height,
            depth_or_array_layers: 1,
        };
        let output_texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("overlay-test-output"),
            size: output_size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let output_view = output_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("overlay-test-encoder"),
            });
        let frame_bind_group = if let Some(f) = frame {
            let bg = self.frame_resources(f, options)?;
            let pipeline = self.pipeline_for_format(format)?;
            encode_draw(
                &mut encoder,
                &output_view,
                &pipeline,
                &bg,
                "overlay-test-frame-pass",
                None,
            );
            Some(bg)
        } else {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("overlay-test-clear-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &output_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            None
        };
        let overlay_draw = if !overlays.is_empty() {
            let pipeline = self.overlay_pipeline_for_format(format)?;
            let mut bind_groups = Vec::with_capacity(overlays.len());
            for &quad in overlays {
                if quad.width == 0 || quad.height == 0 {
                    continue;
                }
                bind_groups.push(self.overlay_resources(
                    quad,
                    output_width,
                    output_height,
                    overlay_output_kind,
                )?);
            }
            if bind_groups.is_empty() {
                None
            } else {
                encode_overlays_draw(&mut encoder, &output_view, &pipeline, &bind_groups);
                Some((pipeline, bind_groups))
            }
        } else {
            None
        };

        let bytes_per_row = output_width
            .checked_mul(bytes_per_pixel)
            .ok_or_else(|| YtbError::InvalidInput("RGBA 行バイト数が u32 に収まりません".into()))?;
        let padded_bytes_per_row_u64 = u64::from(bytes_per_row).div_ceil(256) * 256;
        let padded_bytes_per_row = u32::try_from(padded_bytes_per_row_u64)
            .map_err(|_| YtbError::InvalidInput("RGBA 行バイト数が大きすぎます".into()))?;
        let output_buffer_size = padded_bytes_per_row_u64
            .checked_mul(u64::from(output_height))
            .ok_or_else(|| YtbError::InvalidInput("RGBA 出力寸法が大きすぎます".into()))?;
        let output_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("overlay-test-readback"),
            size: output_buffer_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &output_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &output_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(output_height),
                },
            },
            output_size,
        );
        self.queue.submit([encoder.finish()]);
        drop(overlay_draw);
        drop(frame_bind_group);

        let slice = output_buffer.slice(..);
        let (sender, receiver) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| YtbError::Render(format!("wgpu poll に失敗しました: {e}")))?;
        receiver
            .recv()
            .map_err(|e| YtbError::Render(format!("map 通知を受信できません: {e}")))?
            .map_err(|e| YtbError::Render(format!("readback buffer を map できません: {e}")))?;

        let mapped = slice.get_mapped_range().map_err(|e| {
            YtbError::Render(format!("readback buffer の範囲を取得できません: {e}"))
        })?;
        let pixel_len = output_width as usize * output_height as usize * bytes_per_pixel as usize;
        let mut pixels = Vec::with_capacity(pixel_len);
        for row in 0..output_height {
            let start =
                usize::try_from(u64::from(row) * padded_bytes_per_row_u64).map_err(|_| {
                    YtbError::InvalidInput("RGBA readback 位置が usize に収まりません".into())
                })?;
            let end = start + bytes_per_row as usize;
            pixels.extend_from_slice(&mapped[start..end]);
        }
        drop(mapped);
        output_buffer.unmap();
        Ok((output_width, output_height, pixels))
    }

    fn overlay_resources(
        &self,
        quad: OverlayQuad<'_>,
        target_width: u32,
        target_height: u32,
        output_kind: u32,
    ) -> Result<wgpu::BindGroup, YtbError> {
        if quad.width == 0 || quad.height == 0 || target_width == 0 || target_height == 0 {
            return Err(YtbError::InvalidInput("オーバーレイ寸法が 0 です".into()));
        }
        let expected_bytes = quad.width as usize * quad.height as usize * 4;
        if quad.rgba.len() < expected_bytes {
            return Err(YtbError::InvalidInput(
                "オーバーレイ RGBA バッファ長が不足しています".into(),
            ));
        }
        let mut slots = crate::sync::lock_or_recover(&self.overlay_resources);
        let slot = &mut slots[quad.slot as usize];
        let res = match slot.as_mut() {
            Some(res) if res.width == quad.width && res.height == quad.height => res,
            _ => {
                let texture = create_plane_texture(
                    &self.device,
                    "overlay-quad-tex",
                    quad.width,
                    quad.height,
                    wgpu::TextureFormat::Rgba8Unorm,
                );
                let uniform_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("overlay-quad-uniform"),
                    size: 32,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("overlay-quad-bind-group"),
                    layout: &self.overlay_bind_group_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: uniform_buffer.as_entire_binding(),
                        },
                    ],
                });
                slot.insert(OverlayGpuResource {
                    width: quad.width,
                    height: quad.height,
                    texture,
                    uniform_buffer,
                    bind_group,
                    uploaded_revision: 0,
                    last_params: None,
                })
            }
        };
        let rect_ndc = overlay_rect_ndc(
            quad.x,
            quad.y,
            quad.width,
            quad.height,
            target_width,
            target_height,
        );
        let params = [
            rect_ndc[0].to_bits(),
            rect_ndc[1].to_bits(),
            rect_ndc[2].to_bits(),
            rect_ndc[3].to_bits(),
            output_kind,
            0,
            0,
            0,
        ];
        if res.last_params != Some(params) {
            let mut bytes = [0_u8; 32];
            for (idx, word) in params.iter().enumerate() {
                bytes[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_ne_bytes());
            }
            self.queue.write_buffer(&res.uniform_buffer, 0, &bytes);
            res.last_params = Some(params);
        }
        if res.uploaded_revision != quad.revision || quad.revision == 0 {
            write_plane(
                &self.queue,
                &res.texture,
                quad.rgba,
                quad.width,
                quad.height,
                4,
            );
            res.uploaded_revision = quad.revision;
        }
        Ok(res.bind_group.clone())
    }

    fn overlay_pipeline_for_format(
        &self,
        format: wgpu::TextureFormat,
    ) -> Result<wgpu::RenderPipeline, YtbError> {
        if let Some(pipeline) = crate::sync::lock_or_recover(&self.overlay_pipelines)
            .get(&format)
            .cloned()
        {
            return Ok(pipeline);
        }
        let pipeline_layout = self
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("titlebar-overlay-pipeline-layout"),
                bind_group_layouts: &[Some(&self.overlay_bind_group_layout)],
                immediate_size: 0,
            });
        let color_target = Some(wgpu::ColorTargetState {
            format,
            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
            write_mask: wgpu::ColorWrites::ALL,
        });
        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("titlebar-overlay-render-pipeline"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &self.overlay_shader,
                    entry_point: Some("vs_overlay_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.overlay_shader,
                    entry_point: Some("fs_overlay_main"),
                    compilation_options: Default::default(),
                    targets: &[color_target],
                }),
                multiview_mask: None,
                cache: None,
            });
        crate::sync::lock_or_recover(&self.overlay_pipelines).insert(format, pipeline.clone());
        Ok(pipeline)
    }

    #[allow(clippy::map_entry)]
    fn frame_resources(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
    ) -> Result<wgpu::BindGroup, YtbError> {
        let chroma_width = frame.chroma_width();
        let chroma_height = frame.chroma_height();
        let supports_16bit = self
            .device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM);
        let use_16bit = frame.bit_depth > 8 && supports_16bit;
        let (y_format, uv_format) = if use_16bit {
            (
                wgpu::TextureFormat::R16Unorm,
                match frame.plane_layout {
                    crate::model::Yuv420PlaneLayout::Planar3 => wgpu::TextureFormat::R16Unorm,
                    crate::model::Yuv420PlaneLayout::SemiPlanar2 => wgpu::TextureFormat::Rg16Unorm,
                },
            )
        } else {
            (
                wgpu::TextureFormat::R8Unorm,
                match frame.plane_layout {
                    crate::model::Yuv420PlaneLayout::Planar3 => wgpu::TextureFormat::R8Unorm,
                    crate::model::Yuv420PlaneLayout::SemiPlanar2 => wgpu::TextureFormat::Rg8Unorm,
                },
            )
        };
        let key = PlaneResourceKey {
            width: frame.width,
            height: frame.height,
            texture_format: y_format,
            plane_layout: frame.plane_layout,
        };
        let mut caches = crate::sync::lock_or_recover(&self.plane_resources);
        if !caches.contains_key(&key) {
            // 同時に描画するフレーム仕様は原則 1 種類なので、過去解像度の GPU リソースを溜めない。
            caches.clear();
        }
        let resources = match caches.entry(key) {
            std::collections::hash_map::Entry::Occupied(occupied) => occupied.into_mut(),
            std::collections::hash_map::Entry::Vacant(vacant) => {
                let y_texture =
                    create_plane_texture(&self.device, "y", frame.width, frame.height, y_format);
                let u_texture =
                    create_plane_texture(&self.device, "u", chroma_width, chroma_height, uv_format);
                let (v_texture, v_view) =
                    if frame.plane_layout == crate::model::Yuv420PlaneLayout::SemiPlanar2 {
                        (
                            None,
                            u_texture.create_view(&wgpu::TextureViewDescriptor::default()),
                        )
                    } else {
                        let v_tex = create_plane_texture(
                            &self.device,
                            "v",
                            chroma_width,
                            chroma_height,
                            uv_format,
                        );
                        let v_view = v_tex.create_view(&wgpu::TextureViewDescriptor::default());
                        (Some(v_tex), v_view)
                    };
                let uniform_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("color-conversion-uniform"),
                    size: 48,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let y_view = y_texture.create_view(&wgpu::TextureViewDescriptor::default());
                let u_view = u_texture.create_view(&wgpu::TextureViewDescriptor::default());
                let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("yuv420-bind-group"),
                    layout: &self.bind_group_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&y_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(&u_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::TextureView(&v_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: uniform_buffer.as_entire_binding(),
                        },
                    ],
                });
                vacant.insert(PlaneResources {
                    y_texture,
                    u_texture,
                    v_texture,
                    uniform_buffer,
                    last_uniform_bytes: None,
                    bind_group,
                    uploaded_frame_id: None,
                    texture_uploads: 0,
                })
            }
        };
        let effective_bit_depth = if use_16bit { frame.bit_depth } else { 8 };
        let sample_scale = if use_16bit { frame.sample_scale() } else { 1.0 };
        let uniform_bytes =
            options.uniform_bytes(effective_bit_depth, sample_scale, frame.plane_layout);
        if resources.last_uniform_bytes != Some(uniform_bytes) {
            self.queue
                .write_buffer(&resources.uniform_buffer, 0, &uniform_bytes);
            resources.last_uniform_bytes = Some(uniform_bytes);
        }
        let should_upload = if frame.frame_id == 0 {
            true
        } else {
            resources.uploaded_frame_id != Some(frame.frame_id)
        };
        if should_upload {
            let bytes_per_sample = if use_16bit { 2 } else { 1 };
            write_plane(
                &self.queue,
                &resources.y_texture,
                &plane_bytes_for_upload(
                    &frame.y,
                    frame.bit_depth,
                    frame.high_bit_upper_aligned,
                    use_16bit,
                ),
                frame.width,
                frame.height,
                bytes_per_sample,
            );
            match frame.plane_layout {
                crate::model::Yuv420PlaneLayout::Planar3 => {
                    write_plane(
                        &self.queue,
                        &resources.u_texture,
                        &plane_bytes_for_upload(
                            &frame.u,
                            frame.bit_depth,
                            frame.high_bit_upper_aligned,
                            use_16bit,
                        ),
                        chroma_width,
                        chroma_height,
                        bytes_per_sample,
                    );
                    if let Some(v_texture) = resources.v_texture.as_ref() {
                        write_plane(
                            &self.queue,
                            v_texture,
                            &plane_bytes_for_upload(
                                &frame.v,
                                frame.bit_depth,
                                frame.high_bit_upper_aligned,
                                use_16bit,
                            ),
                            chroma_width,
                            chroma_height,
                            bytes_per_sample,
                        );
                    }
                }
                crate::model::Yuv420PlaneLayout::SemiPlanar2 => {
                    write_plane(
                        &self.queue,
                        &resources.u_texture,
                        &plane_bytes_for_upload(
                            &frame.uv,
                            frame.bit_depth,
                            frame.high_bit_upper_aligned,
                            use_16bit,
                        ),
                        chroma_width,
                        chroma_height,
                        bytes_per_sample * 2,
                    );
                }
            }
            resources.uploaded_frame_id = (frame.frame_id != 0).then_some(frame.frame_id);
            resources.texture_uploads += 1;
        }
        Ok(resources.bind_group.clone())
    }

    fn pipeline_for_format(
        &self,
        format: wgpu::TextureFormat,
    ) -> Result<wgpu::RenderPipeline, YtbError> {
        if let Some(pipeline) = crate::sync::lock_or_recover(&self.pipelines).get(&format) {
            return Ok(pipeline.clone());
        }
        let pipeline_layout = self
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("yuv420-pipeline-layout"),
                bind_group_layouts: &[Some(&self.bind_group_layout)],
                immediate_size: 0,
            });
        let color_target = Some(wgpu::ColorTargetState {
            format,
            blend: None,
            write_mask: wgpu::ColorWrites::ALL,
        });
        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("yuv420-render-pipeline"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[color_target],
                }),
                multiview_mask: None,
                cache: None,
            });
        crate::sync::lock_or_recover(&self.pipelines).insert(format, pipeline.clone());
        Ok(pipeline)
    }
}

fn encode_draw(
    encoder: &mut wgpu::CommandEncoder,
    output_view: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    bind_group: &wgpu::BindGroup,
    label: &'static str,
    viewport: Option<(f32, f32, f32, f32)>,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: output_view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind_group, &[]);
    if let Some((x, y, width, height)) = viewport {
        pass.set_viewport(x, y, width, height, 0.0, 1.0);
    }
    pass.draw(0..3, 0..1);
}

fn encode_overlays_draw(
    encoder: &mut wgpu::CommandEncoder,
    output_view: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    bind_groups: &[wgpu::BindGroup],
) {
    if bind_groups.is_empty() {
        return;
    }
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("overlay-quads-pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: output_view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.set_pipeline(pipeline);
    for bind_group in bind_groups {
        pass.set_bind_group(0, bind_group, &[]);
        pass.draw(0..6, 0..1);
    }
}

fn create_plane_texture(
    device: &wgpu::Device,
    label: &str,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn write_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    data: &[u8],
    width: u32,
    height: u32,
    bytes_per_sample: u32,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * bytes_per_sample),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

fn plane_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None::<NonZeroU32>,
    }
}

fn sampler_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None::<NonZeroU32>,
    }
}

fn uniform_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None::<NonZeroU32>,
    }
}
