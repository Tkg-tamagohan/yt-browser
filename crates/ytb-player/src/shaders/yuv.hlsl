// YUV420 (Planar3 / SemiPlanar2 / Texture2DArray) 色変換・HDR トーンマッピング 9 方式・
// HDR ピーク輝度計測用 Compute Shader (D3D11 SM 5.0)。
// build.rs の D3DCompile でビルド時に DXBC (*.cso) へ事前コンパイルして埋め込む。

cbuffer ColorParams : register(b0) {
    uint matrix_kind;
    uint transfer_kind;
    uint tone_mapping;
    uint output_kind;
    float source_peak_nits;
    float target_peak_nits;
    uint range_full;
    uint bit_depth;
    float sample_scale;
    uint plane_layout;
    float uv_max_x;
    float uv_max_y;
};

cbuffer ArraySliceParams : register(b1) {
    uint array_slice;
    uint src_width;
    uint src_height;
    float peak_sample_scale;
};

cbuffer OverlayParams : register(b2) {
    float4 overlay_rect_ndc; // (x_left, y_bottom, x_right, y_top)
    uint overlay_output_kind;
    uint overlay_pad0;
    uint overlay_pad1;
    uint overlay_pad2;
};

Texture2D<float4> y_tex : register(t0);
Texture2D<float4> u_tex : register(t1);
Texture2D<float4> v_tex : register(t2);

Texture2DArray<float4> y_tex_array : register(t0);
Texture2DArray<float4> uv_tex_array : register(t1);

Texture2D<float4> overlay_tex : register(t0);

SamplerState plane_sampler : register(s0);

struct VertexOutput {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

VertexOutput vs_main(uint vertex_index : SV_VertexID) {
    // D3D11 既定の時計回り前面カリングでも確実に通過するフルスクリーン三角形。
    static const float2 positions[3] = {
        float2(-1.0, -1.0),
        float2(-1.0, 3.0),
        float2(3.0, -1.0),
    };
    VertexOutput output;
    float2 pos = positions[vertex_index];
    output.position = float4(pos, 0.0, 1.0);
    output.uv = float2((pos.x + 1.0) * 0.5, (1.0 - pos.y) * 0.5);
    return output;
}

float pq_eotf_channel(float encoded) {
    const float m1 = 0.1593017578125;
    const float m2 = 78.84375;
    const float c1 = 0.8359375;
    const float c2 = 18.8515625;
    const float c3 = 18.6875;
    float powered = pow(saturate(encoded), 1.0 / m2);
    return pow(max(powered - c1, 0.0) / max(c2 - c3 * powered, 0.0000001), 1.0 / m1);
}

float pq_encode_channel(float linear_val) {
    const float m1 = 0.1593017578125;
    const float m2 = 78.84375;
    const float c1 = 0.8359375;
    const float c2 = 18.8515625;
    const float c3 = 18.6875;
    float powered = pow(saturate(linear_val), m1);
    return pow((c1 + c2 * powered) / (1.0 + c3 * powered), m2);
}

float hlg_inverse_channel(float encoded) {
    const float a = 0.17883277;
    const float b = 0.28466892;
    const float c = 0.55991073;
    if (encoded <= 0.5) {
        return encoded * encoded / 3.0;
    }
    return (exp((encoded - c) / a) + b) / 12.0;
}

float hlg_oetf_channel(float linear_val) {
    const float a = 0.17883277;
    const float b = 0.28466892;
    const float c = 0.55991073;
    if (linear_val <= 1.0 / 12.0) {
        return sqrt(max(3.0 * linear_val, 0.0));
    }
    return a * log(max(12.0 * linear_val - b, 0.0000001)) + c;
}

float3 bt2020_to_bt709(float3 rgb) {
    return float3(
        1.660491 * rgb.x - 0.587641 * rgb.y - 0.072850 * rgb.z,
        -0.124551 * rgb.x + 1.132900 * rgb.y - 0.008349 * rgb.z,
        -0.018151 * rgb.x - 0.100579 * rgb.y + 1.118730 * rgb.z
    );
}

float srgb_encode_channel(float linear_val) {
    if (linear_val <= 0.0031308) {
        return 12.92 * linear_val;
    }
    return 1.055 * pow(max(linear_val, 0.0), 1.0 / 2.4) - 0.055;
}

float srgb_decode_channel(float encoded) {
    float clamped = saturate(encoded);
    if (clamped <= 0.04045) {
        return clamped / 12.92;
    }
    return pow((clamped + 0.055) / 1.055, 2.4);
}

float hable_curve(float x) {
    return (x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14);
}

float mobius_tone_channel(float sig, float sig_peak) {
    if (sig_peak <= 1.000001) {
        return sig;
    }
    const float j = 0.3;
    float a = -j * j * (sig_peak - 1.0) / (j * j - 2.0 * j + sig_peak);
    float b = (j * j - 2.0 * j * sig_peak + sig_peak) / max(0.000001, sig_peak - 1.0);
    float scale = (b * b + 2.0 * b * j + j * j) / (b - a);
    if (sig <= j) {
        return sig;
    }
    return scale * (sig + a) / (sig + b);
}

float reinhard_tone_channel(float sig, float sig_peak) {
    const float contrast = 0.5;
    const float offset = (1.0 - contrast) / contrast;
    float scale = (sig_peak + offset) / max(sig_peak, 0.000001);
    return sig / max(sig + offset, 0.000001) * scale;
}

float gamma_tone_channel(float sig, float sig_peak) {
    const float cutoff = 0.05;
    const float gamma = 1.0 / 1.8;
    float scale = pow(cutoff / max(sig_peak, 0.000001), gamma) / cutoff;
    if (sig <= cutoff) {
        return scale * sig;
    }
    return pow(max(sig, 0.0) / max(sig_peak, 0.000001), gamma);
}

float smoothstep_unit(float edge0, float edge1, float value) {
    if (edge0 == edge1) {
        return (value >= edge0) ? 1.0 : 0.0;
    }
    float x = saturate((value - edge0) / (edge1 - edge0));
    return x * x * (3.0 - 2.0 * x);
}

float spline_tone_channel(float sig, float sig_peak) {
    const float output_peak_nits = 100.0;
    float input_peak_nits = max(sig_peak * output_peak_nits, output_peak_nits);
    float input_nits = clamp(sig, 0.0, sig_peak) * output_peak_nits;
    float input_max = pq_encode_channel(input_peak_nits / 10000.0);
    float output_max = pq_encode_channel(output_peak_nits / 10000.0);
    float x = pq_encode_channel(clamp(input_nits, 0.0, input_peak_nits) / 10000.0);

    const float knee_min = 0.1;
    const float knee_max = 0.8;
    float src_pivot = clamp(input_max * 0.4, input_max * knee_min, input_max * knee_max);
    float target_ratio = src_pivot / max(input_max, 0.0000001);
    float adapted = output_max * target_ratio;
    float dst_knee_min = output_max * knee_min;
    float dst_knee_max = output_max * knee_max;
    float adaptation = lerp(1.0, 0.3, smoothstep_unit(0.0, dst_knee_min, src_pivot));
    float dst_pivot = max(lerp(min(src_pivot, dst_knee_max), adapted, adaptation), dst_knee_min);

    float slope = dst_pivot / max(src_pivot, 0.0000001);
    float ratio = clamp(1.5 * (input_max / max(output_max, 0.0000001) - 1.0), 0.2, 1.2);
    slope = pow(slope, 0.5 * ratio);

    float in_min = -src_pivot;
    float in_max = input_max - src_pivot;
    float out_min = -dst_pivot;
    float out_max = output_max - dst_pivot;
    const float linear_seg = 0.9 * 0.15;
    float xu = 0.0;
    if (slope * in_max > out_max) {
        xu = linear_seg * out_max / max(slope, 0.0000001);
    }
    float yu = slope * xu;
    float pk = (slope * in_min - out_min) / max(out_min * in_min, 0.0000001);
    float qk = (slope * (in_max - xu) - (out_max - yu))
        / max((out_max - yu) * (in_max - xu), 0.0000001);

    x = x - src_pivot;
    if (x > xu) {
        x = yu + slope * (x - xu) / (1.0 + qk * (x - xu));
    } else if (x > 0.0) {
        x = x * slope;
    } else {
        x = slope * x / (1.0 + pk * x);
    }
    x = clamp(x + dst_pivot, 0.0, output_max);
    float output_nits = pq_eotf_channel(x) * 10000.0;
    return saturate(output_nits / output_peak_nits);
}

float bt2446a_tone_channel(float sig, float sig_peak, float dst_peak) {
    float output_peak_nits = max(dst_peak * 203.0, 1.0);
    float input_peak_nits = max(sig_peak * output_peak_nits, output_peak_nits);
    float input_nits = max(sig, 0.0) * output_peak_nits;
    float phdr = 1.0 + 32.0 * pow(input_peak_nits / 10000.0, 1.0 / 2.4);
    float psdr = 1.0 + 32.0 * pow(output_peak_nits / 10000.0, 1.0 / 2.4);
    float input_normalized = saturate(input_nits / input_peak_nits);
    float x = pow(input_normalized, 1.0 / 2.4);
    x = log(1.0 + (phdr - 1.0) * x) / log(phdr);
    if (x <= 0.7399) {
        x = 1.0770 * x;
    } else if (x < 0.9909) {
        x = (-1.1510 * x + 2.7811) * x - 0.6302;
    } else {
        x = 0.5 * x + 0.5;
    }
    x = (pow(psdr, x) - 1.0) / (psdr - 1.0);
    float white = pow(output_peak_nits, 1.0 / 2.4);
    float output_nits = pow(max(white * x, 0.0), 2.4);
    return saturate(output_nits / output_peak_nits);
}

float bt2390_tone_channel(float sig, float sig_peak, float dst_peak) {
    float encoded_sig = pq_encode_channel(sig * 203.0 / 10000.0);
    float encoded_peak = max(pq_encode_channel(sig_peak * 203.0 / 10000.0), 0.0000001);
    float scale = 1.0 / encoded_peak;
    float normalized_sig = encoded_sig * scale;
    float max_lum = pq_encode_channel(dst_peak * 203.0 / 10000.0) * scale;
    float ks = 1.5 * max_lum - 0.5;
    float mapped = normalized_sig;
    if (normalized_sig >= ks) {
        float tb = saturate((normalized_sig - ks) / max(1.0 - ks, 0.0000001));
        float tb2 = tb * tb;
        float tb3 = tb2 * tb;
        mapped = (2.0 * tb3 - 3.0 * tb2 + 1.0) * ks
            + (tb3 - 2.0 * tb2 + tb) * (1.0 - ks)
            + (-2.0 * tb3 + 3.0 * tb2) * max_lum;
    }
    float encoded_out = mapped * encoded_peak;
    float linear_ref = pq_eotf_channel(encoded_out) * (10000.0 / 203.0);
    return saturate(linear_ref / max(dst_peak, 0.0000001));
}

float3 decode_yuv(float y, float u, float v) {
    float quantum = exp2((float)(bit_depth - 8u));
    float max_code = exp2((float)bit_depth) - 1.0;
    float center = 128.0 * quantum / max_code;
    float yy = y;
    float uu = u - center;
    float vv = v - center;
    if (range_full == 0u) {
        float black = 16.0 * quantum / max_code;
        float y_scale = max_code / (219.0 * quantum);
        float uv_scale = max_code / (224.0 * quantum);
        yy = y_scale * (y - black);
        uu = uv_scale * (u - center);
        vv = uv_scale * (v - center);
    }
    if (matrix_kind == 2u) {
        return float3(
            yy + 1.474600 * vv,
            yy - 0.164553 * uu - 0.571353 * vv,
            yy + 1.881400 * uu
        );
    }
    if (matrix_kind == 1u) {
        return float3(
            yy + 1.574800 * vv,
            yy - 0.187324 * uu - 0.468124 * vv,
            yy + 1.855600 * uu
        );
    }
    return float3(
        yy + 1.402000 * vv,
        yy - 0.344136 * uu - 0.714136 * vv,
        yy + 1.772000 * uu
    );
}

float4 shade_yuv(float y, float u, float v) {
    float3 encoded_rgb = decode_yuv(y, u, v);

    if (transfer_kind == 0u) {
        float3 sdr_rgb = saturate(encoded_rgb);
        if (output_kind == 1u) {
            sdr_rgb = float3(
                srgb_decode_channel(sdr_rgb.x),
                srgb_decode_channel(sdr_rgb.y),
                srgb_decode_channel(sdr_rgb.z)
            );
        }
        return float4(sdr_rgb, 1.0);
    }

    float3 linear_bt2020 = encoded_rgb;
    if (transfer_kind == 1u) {
        linear_bt2020 = float3(
            pq_eotf_channel(encoded_rgb.x),
            pq_eotf_channel(encoded_rgb.y),
            pq_eotf_channel(encoded_rgb.z)
        );
    } else {
        linear_bt2020 = float3(
            hlg_inverse_channel(encoded_rgb.x),
            hlg_inverse_channel(encoded_rgb.y),
            hlg_inverse_channel(encoded_rgb.z)
        );
    }

    float source_peak = max(source_peak_nits, 1.0);
    float reference_peak = (transfer_kind == 2u) ? 1000.0 : 10000.0;
    float3 normalized = linear_bt2020 * (reference_peak / source_peak);

    if (output_kind == 2u) {
        float3 hdr_linear = saturate(normalized * (source_peak / reference_peak));
        return float4(
            pq_encode_channel(hdr_linear.x),
            pq_encode_channel(hdr_linear.y),
            pq_encode_channel(hdr_linear.z),
            1.0
        );
    }
    if (output_kind == 3u) {
        float3 hdr_linear = saturate(normalized * (source_peak / reference_peak));
        return float4(
            hlg_oetf_channel(hdr_linear.x),
            hlg_oetf_channel(hdr_linear.y),
            hlg_oetf_channel(hdr_linear.z),
            1.0
        );
    }
    if (output_kind == 4u) {
        float3 scrgb = bt2020_to_bt709(linear_bt2020 * (reference_peak / 100.0));
        return float4(clamp(scrgb, float3(0.0, 0.0, 0.0), float3(64.0, 64.0, 64.0)), 1.0);
    }

    float3 ref_units = linear_bt2020 * (reference_peak / 203.0);
    float sig_peak = max(source_peak / 203.0, 0.0000001);
    float dst_peak = max(target_peak_nits / 203.0, 0.0000001);
    float3 tone_mapped = float3(0.0, 0.0, 0.0);
    float3 normalized_rgb = ref_units / dst_peak;
    float normalized_peak = max(sig_peak / dst_peak, 1.0);

    if (tone_mapping == 0u) {
        tone_mapped = saturate(normalized_rgb);
    } else if (tone_mapping == 1u) {
        tone_mapped = float3(
            mobius_tone_channel(normalized_rgb.x, normalized_peak),
            mobius_tone_channel(normalized_rgb.y, normalized_peak),
            mobius_tone_channel(normalized_rgb.z, normalized_peak)
        );
    } else if (tone_mapping == 2u) {
        tone_mapped = float3(
            reinhard_tone_channel(normalized_rgb.x, normalized_peak),
            reinhard_tone_channel(normalized_rgb.y, normalized_peak),
            reinhard_tone_channel(normalized_rgb.z, normalized_peak)
        );
    } else if (tone_mapping == 3u) {
        float exposure = max(sig_peak / dst_peak, 1.0);
        tone_mapped = float3(
            hable_curve(normalized_rgb.x) / hable_curve(exposure),
            hable_curve(normalized_rgb.y) / hable_curve(exposure),
            hable_curve(normalized_rgb.z) / hable_curve(exposure)
        );
    } else if (tone_mapping == 4u) {
        tone_mapped = float3(
            gamma_tone_channel(normalized_rgb.x, normalized_peak),
            gamma_tone_channel(normalized_rgb.y, normalized_peak),
            gamma_tone_channel(normalized_rgb.z, normalized_peak)
        );
    } else if (tone_mapping == 5u) {
        tone_mapped = min(1.0 / normalized_peak, 1.0) * normalized_rgb;
    } else if (tone_mapping == 6u) {
        tone_mapped = float3(
            spline_tone_channel(normalized_rgb.x, normalized_peak),
            spline_tone_channel(normalized_rgb.y, normalized_peak),
            spline_tone_channel(normalized_rgb.z, normalized_peak)
        );
    } else if (tone_mapping == 7u) {
        tone_mapped = float3(
            bt2390_tone_channel(ref_units.x, sig_peak, dst_peak),
            bt2390_tone_channel(ref_units.y, sig_peak, dst_peak),
            bt2390_tone_channel(ref_units.z, sig_peak, dst_peak)
        );
    } else {
        tone_mapped = float3(
            bt2446a_tone_channel(normalized_rgb.x, normalized_peak, dst_peak),
            bt2446a_tone_channel(normalized_rgb.y, normalized_peak, dst_peak),
            bt2446a_tone_channel(normalized_rgb.z, normalized_peak, dst_peak)
        );
    }

    tone_mapped = saturate(tone_mapped);
    float3 linear_bt709 = saturate(bt2020_to_bt709(tone_mapped));
    float3 output_rgb = float3(
        saturate(srgb_encode_channel(linear_bt709.x)),
        saturate(srgb_encode_channel(linear_bt709.y)),
        saturate(srgb_encode_channel(linear_bt709.z))
    );
    if (output_kind == 1u) {
        output_rgb = float3(
            srgb_decode_channel(output_rgb.x),
            srgb_decode_channel(output_rgb.y),
            srgb_decode_channel(output_rgb.z)
        );
    }
    return float4(output_rgb, 1.0);
}

float2 clamped_uv_for_dims(float2 uv, float2 tex_dims, float half_texel_mult) {
    float2 max_uv = float2(
        (uv_max_x > 0.0) ? uv_max_x : 1.0,
        (uv_max_y > 0.0) ? uv_max_y : 1.0
    );
    float2 scaled = uv * max_uv;
    float2 margin = (0.5 * half_texel_mult) / max(tex_dims, float2(1.0, 1.0));
    float2 limit = float2(
        (max_uv.x < 0.99999) ? max(max_uv.x - margin.x, 0.0) : 1.0,
        (max_uv.y < 0.99999) ? max(max_uv.y - margin.y, 0.0) : 1.0
    );
    return min(scaled, limit);
}

float4 ps_main(VertexOutput input) : SV_Target {
    uint tw = 1u, th = 1u;
    y_tex.GetDimensions(tw, th);
    float2 y_uv = clamped_uv_for_dims(input.uv, float2((float)tw, (float)th), 1.0);
    float2 c_uv = clamped_uv_for_dims(input.uv, float2((float)tw, (float)th), 2.0);
    float y = y_tex.Sample(plane_sampler, y_uv).r * sample_scale;
    float u = 0.0;
    float v = 0.0;
    if (plane_layout == 1u) {
        float2 chroma = u_tex.Sample(plane_sampler, c_uv).rg * sample_scale;
        u = chroma.x;
        v = chroma.y;
    } else {
        u = u_tex.Sample(plane_sampler, c_uv).r * sample_scale;
        v = v_tex.Sample(plane_sampler, c_uv).r * sample_scale;
    }
    return shade_yuv(y, u, v);
}

float4 ps_main_array(VertexOutput input) : SV_Target {
    uint tw = 1u, th = 1u, elems = 1u;
    y_tex_array.GetDimensions(tw, th, elems);
    float2 y_uv = clamped_uv_for_dims(input.uv, float2((float)tw, (float)th), 1.0);
    float2 c_uv = clamped_uv_for_dims(input.uv, float2((float)tw, (float)th), 2.0);
    float y = y_tex_array.Sample(plane_sampler, float3(y_uv, (float)array_slice)).r * sample_scale;
    float2 chroma = uv_tex_array.Sample(plane_sampler, float3(c_uv, (float)array_slice)).rg * sample_scale;
    return shade_yuv(y, chroma.x, chroma.y);
}

// HDR 実測ピーク輝度 (hdr-compute-peak=yes) 用 Compute Shader。
// 4x4 ストライドで可視 Y 平面を走査し、groupshared でスレッドグループ内 256 スレッドを
// 集約してからグローバル InterlockedMax を 1 回だけ発行する。
RWByteAddressBuffer peak_output : register(u0);
groupshared uint s_peak_max;

[numthreads(16, 16, 1)]
void cs_peak_main(uint3 tid : SV_DispatchThreadID, uint gidx : SV_GroupIndex) {
    if (gidx == 0u) {
        s_peak_max = 0u;
    }
    GroupMemoryBarrierWithGroupSync();
    uint x = tid.x * 4u;
    uint y = tid.y * 4u;
    if (x < src_width && y < src_height) {
        float luma = y_tex.Load(int3((int)x, (int)y, 0)).r * peak_sample_scale;
        uint quantized = (uint)(saturate(luma) * 65535.0 + 0.5);
        uint ignored;
        InterlockedMax(s_peak_max, quantized, ignored);
    }
    GroupMemoryBarrierWithGroupSync();
    if (gidx == 0u && s_peak_max > 0u) {
        uint ignored;
        peak_output.InterlockedMax(0, s_peak_max, ignored);
    }
}

[numthreads(16, 16, 1)]
void cs_peak_array_main(uint3 tid : SV_DispatchThreadID, uint gidx : SV_GroupIndex) {
    if (gidx == 0u) {
        s_peak_max = 0u;
    }
    GroupMemoryBarrierWithGroupSync();
    uint x = tid.x * 4u;
    uint y = tid.y * 4u;
    if (x < src_width && y < src_height) {
        float luma = y_tex_array.Load(int4((int)x, (int)y, (int)array_slice, 0)).r * peak_sample_scale;
        uint quantized = (uint)(saturate(luma) * 65535.0 + 0.5);
        uint ignored;
        InterlockedMax(s_peak_max, quantized, ignored);
    }
    GroupMemoryBarrierWithGroupSync();
    if (gidx == 0u && s_peak_max > 0u) {
        uint ignored;
        peak_output.InterlockedMax(0, s_peak_max, ignored);
    }
}

float3 bt709_to_bt2020(float3 rgb) {
    return float3(
        0.627404 * rgb.x + 0.329283 * rgb.y + 0.043313 * rgb.z,
        0.069097 * rgb.x + 0.919541 * rgb.y + 0.011362 * rgb.z,
        0.016391 * rgb.x + 0.088013 * rgb.y + 0.895596 * rgb.z
    );
}

VertexOutput vs_overlay_main(uint vertex_index : SV_VertexID) {
    float x_left = overlay_rect_ndc.x;
    float y_bottom = overlay_rect_ndc.y;
    float x_right = overlay_rect_ndc.z;
    float y_top = overlay_rect_ndc.w;
    float2 positions[6] = {
        float2(x_left, y_top),
        float2(x_right, y_top),
        float2(x_right, y_bottom),
        float2(x_left, y_top),
        float2(x_right, y_bottom),
        float2(x_left, y_bottom),
    };
    float2 uvs[6] = {
        float2(0.0, 0.0),
        float2(1.0, 0.0),
        float2(1.0, 1.0),
        float2(0.0, 0.0),
        float2(1.0, 1.0),
        float2(0.0, 1.0),
    };
    VertexOutput output;
    output.position = float4(positions[vertex_index], 0.0, 1.0);
    output.uv = uvs[vertex_index];
    return output;
}

float4 ps_overlay_main(VertexOutput input) : SV_Target {
    float4 rgba = overlay_tex.Sample(plane_sampler, input.uv);
    float3 srgb = saturate(rgba.rgb);
    if (overlay_output_kind == 0u) {
        return float4(srgb, rgba.a);
    }
    float3 linear_bt709 = float3(
        srgb_decode_channel(srgb.x),
        srgb_decode_channel(srgb.y),
        srgb_decode_channel(srgb.z)
    );
    if (overlay_output_kind == 1u) {
        return float4(linear_bt709, rgba.a);
    }
    if (overlay_output_kind == 2u) {
        float3 linear_bt2020 = saturate(bt709_to_bt2020(linear_bt709)) * (203.0 / 10000.0);
        return float4(
            pq_encode_channel(linear_bt2020.x),
            pq_encode_channel(linear_bt2020.y),
            pq_encode_channel(linear_bt2020.z),
            rgba.a
        );
    }
    if (overlay_output_kind == 3u) {
        float3 linear_bt2020 = saturate(bt709_to_bt2020(linear_bt709)) * (203.0 / 1000.0);
        return float4(
            hlg_oetf_channel(linear_bt2020.x),
            hlg_oetf_channel(linear_bt2020.y),
            hlg_oetf_channel(linear_bt2020.z),
            rgba.a
        );
    }
    // output_kind == 4u: ExtendedSrgbLinear (yuv.hlsl の scRGB 基準 1.0 = 100 nits -> UI 基準白 203 nits = 2.03)
    float3 scrgb = linear_bt709 * (203.0 / 100.0);
    return float4(clamp(scrgb, float3(0.0, 0.0, 0.0), float3(64.0, 64.0, 64.0)), rgba.a);
}
