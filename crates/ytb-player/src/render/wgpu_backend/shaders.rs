use crate::hdr::RenderTargetFormat;

pub(super) fn render_target_format_to_wgpu(format: RenderTargetFormat) -> wgpu::TextureFormat {
    match format {
        RenderTargetFormat::Bgra8Unorm => wgpu::TextureFormat::Bgra8Unorm,
        RenderTargetFormat::Bgra8UnormSrgb => wgpu::TextureFormat::Bgra8UnormSrgb,
        RenderTargetFormat::Rgba8Unorm => wgpu::TextureFormat::Rgba8Unorm,
        RenderTargetFormat::Rgba8UnormSrgb => wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderTargetFormat::Rgb10a2Unorm => wgpu::TextureFormat::Rgb10a2Unorm,
        RenderTargetFormat::Rgba16Float => wgpu::TextureFormat::Rgba16Float,
    }
}

pub(super) const SHADER: &str = r#"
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

pub(super) const OVERLAY_SHADER: &str = r#"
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
