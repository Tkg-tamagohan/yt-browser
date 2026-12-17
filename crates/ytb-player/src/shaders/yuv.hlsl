// YUV420 (Planar3 / SemiPlanar2 / Texture2DArray) 色変換・HDR トーンマッピング 9 方式・
// HDR ピーク輝度計測用 Compute Shader (D3D11 SM 5.0)。
// build.rs の D3DCompile でビルド時に DXBC (*.cso) へ事前コンパイルして埋め込む。

cbuffer ColorParams : register(b0) {
    uint4 flags;              // (transfer_kind, tone_mapping, output_kind, plane_layout)
    float4 yuv_quant;         // (y_mul, y_add, uv_mul, uv_add)
    float4 yuv_matrix;        // (r_v, g_u, g_v, b_u)
    float4 uv_bounds;         // (uv_max_x, uv_max_y, y_uv_limit_x, y_uv_limit_y)
    float4 uv_chroma_and_hdr; // (c_uv_limit_x, c_uv_limit_y, hdr_norm_scale, scrgb_scale)
    float4 tm0;
    float4 tm1;
    float4 tm2;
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

float mobius_tone_channel(float sig) {
    // tm0 = (a, b, scale, j_or_bypass_threshold)
    if (sig <= tm0.w) {
        return sig;
    }
    return tm0.z * (sig + tm0.x) / (sig + tm0.y);
}

float reinhard_tone_channel(float sig) {
    // tm0 = (offset, scale, 0, 0)
    return sig / max(sig + tm0.x, 0.000001) * tm0.y;
}

float gamma_tone_channel(float sig) {
    // tm0 = (scale, inv_peak, cutoff, gamma)
    if (sig <= tm0.z) {
        return tm0.x * sig;
    }
    return pow(max(sig, 0.0) * tm0.y, tm0.w);
}

float spline_tone_channel(float sig) {
    // tm0 = (src_pivot, dst_pivot, output_max, slope)
    // tm1 = (xu, yu, pk, qk)
    // tm2 = (normalized_peak, output_peak_nits / 10000, 10000 / output_peak_nits, input_peak_nits / 10000)
    float input_norm = clamp(clamp(sig, 0.0, tm2.x) * tm2.y, 0.0, tm2.w);
    float x = pq_encode_channel(input_norm) - tm0.x;
    if (x > tm1.x) {
        float dx = x - tm1.x;
        x = tm1.y + tm0.w * dx / (1.0 + tm1.w * dx);
    } else if (x > 0.0) {
        x = x * tm0.w;
    } else {
        x = tm0.w * x / (1.0 + tm1.z * x);
    }
    x = clamp(x + tm0.y, 0.0, tm0.z);
    return saturate(pq_eotf_channel(x) * tm2.z);
}

float bt2446a_tone_channel(float sig) {
    // tm0 = (in_norm_scale, phdr - 1, 1 / ln(phdr), psdr)
    // tm1 = (1 / (psdr - 1), 0, 0, 0)
    float input_normalized = saturate(max(sig, 0.0) * tm0.x);
    float x = pow(input_normalized, 1.0 / 2.4);
    x = log(1.0 + tm0.y * x) * tm0.z;
    if (x <= 0.7399) {
        x = 1.0770 * x;
    } else if (x < 0.9909) {
        x = (-1.1510 * x + 2.7811) * x - 0.6302;
    } else {
        x = 0.5 * x + 0.5;
    }
    x = (pow(tm0.w, x) - 1.0) * tm1.x;
    return saturate(pow(max(x, 0.0), 2.4));
}

float bt2390_tone_channel(float linear_val) {
    // tm0 = (encoded_peak, scale, max_lum, ks)
    // tm1 = (1 - ks, 1 / max(1 - ks, 1e-7), out_scale, reference_peak / 10000)
    float encoded_sig = pq_encode_channel(linear_val * tm1.w);
    float normalized_sig = encoded_sig * tm0.y;
    float mapped = normalized_sig;
    if (normalized_sig >= tm0.w) {
        float tb = saturate((normalized_sig - tm0.w) * tm1.y);
        float tb2 = tb * tb;
        float tb3 = tb2 * tb;
        mapped = (2.0 * tb3 - 3.0 * tb2 + 1.0) * tm0.w
            + (tb3 - 2.0 * tb2 + tb) * tm1.x
            + (-2.0 * tb3 + 3.0 * tb2) * tm0.z;
    }
    float encoded_out = mapped * tm0.x;
    return saturate(pq_eotf_channel(encoded_out) * tm1.z);
}

float3 decode_yuv(float y, float u, float v) {
    float yy = y * yuv_quant.x + yuv_quant.y;
    float uu = u * yuv_quant.z + yuv_quant.w;
    float vv = v * yuv_quant.z + yuv_quant.w;
    return float3(
        yy + yuv_matrix.x * vv,
        yy + yuv_matrix.y * uu + yuv_matrix.z * vv,
        yy + yuv_matrix.w * uu
    );
}

float3 sample_yuv_2d(float2 uv) {
    float2 scaled_uv = uv * uv_bounds.xy;
    float2 y_uv = min(scaled_uv, uv_bounds.zw);
    float2 c_uv = min(scaled_uv, uv_chroma_and_hdr.xy);
    float y = y_tex.Sample(plane_sampler, y_uv).r;
    float u = 0.0;
    float v = 0.0;
    [branch]
    if (flags.w == 1u) {
        float2 chroma = u_tex.Sample(plane_sampler, c_uv).rg;
        u = chroma.x;
        v = chroma.y;
    } else {
        u = u_tex.Sample(plane_sampler, c_uv).r;
        v = v_tex.Sample(plane_sampler, c_uv).r;
    }
    return float3(y, u, v);
}

float3 sample_yuv_array(float2 uv) {
    float2 scaled_uv = uv * uv_bounds.xy;
    float2 y_uv = min(scaled_uv, uv_bounds.zw);
    float2 c_uv = min(scaled_uv, uv_chroma_and_hdr.xy);
    float slice = (float)array_slice;
    float y = y_tex_array.Sample(plane_sampler, float3(y_uv, slice)).r;
    float2 chroma = uv_tex_array.Sample(plane_sampler, float3(c_uv, slice)).rg;
    return float3(y, chroma.x, chroma.y);
}

float4 shade_sdr(float3 yuv) {
    float3 sdr_rgb = saturate(decode_yuv(yuv.x, yuv.y, yuv.z));
    [branch]
    if (flags.z == 1u) {
        sdr_rgb = float3(
            srgb_decode_channel(sdr_rgb.x),
            srgb_decode_channel(sdr_rgb.y),
            srgb_decode_channel(sdr_rgb.z)
        );
    }
    return float4(sdr_rgb, 1.0);
}

float4 shade_hdr_passthrough(float3 yuv) {
    float3 encoded_rgb = decode_yuv(yuv.x, yuv.y, yuv.z);
    // PQ→PQ および HLG→HLG の恒等往復を短絡する。
    [branch]
    if ((flags.x == 1u && flags.z == 2u) || (flags.x == 2u && flags.z == 3u)) {
        return float4(saturate(encoded_rgb), 1.0);
    }

    float3 linear_bt2020;
    [branch]
    if (flags.x == 1u) {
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

    [branch]
    if (flags.z == 2u) {
        float3 hdr_linear = saturate(linear_bt2020);
        return float4(
            pq_encode_channel(hdr_linear.x),
            pq_encode_channel(hdr_linear.y),
            pq_encode_channel(hdr_linear.z),
            1.0
        );
    }
    [branch]
    if (flags.z == 3u) {
        float3 hdr_linear = saturate(linear_bt2020);
        return float4(
            hlg_oetf_channel(hdr_linear.x),
            hlg_oetf_channel(hdr_linear.y),
            hlg_oetf_channel(hdr_linear.z),
            1.0
        );
    }
    float3 scrgb = bt2020_to_bt709(linear_bt2020 * uv_chroma_and_hdr.w);
    return float4(clamp(scrgb, float3(0.0, 0.0, 0.0), float3(64.0, 64.0, 64.0)), 1.0);
}

float4 shade_hdr_tonemap(float3 yuv) {
    float3 encoded_rgb = decode_yuv(yuv.x, yuv.y, yuv.z);
    float3 linear_bt2020;
    [branch]
    if (flags.x == 1u) {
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

    float3 normalized_rgb = linear_bt2020 * uv_chroma_and_hdr.z;
    float3 tone_mapped = float3(0.0, 0.0, 0.0);

    [branch]
    if (flags.y == 0u) {
        tone_mapped = saturate(normalized_rgb);
    } else if (flags.y == 1u) {
        tone_mapped = float3(
            mobius_tone_channel(normalized_rgb.x),
            mobius_tone_channel(normalized_rgb.y),
            mobius_tone_channel(normalized_rgb.z)
        );
    } else if (flags.y == 2u) {
        tone_mapped = float3(
            reinhard_tone_channel(normalized_rgb.x),
            reinhard_tone_channel(normalized_rgb.y),
            reinhard_tone_channel(normalized_rgb.z)
        );
    } else if (flags.y == 3u) {
        tone_mapped = float3(
            hable_curve(normalized_rgb.x) * tm0.x,
            hable_curve(normalized_rgb.y) * tm0.x,
            hable_curve(normalized_rgb.z) * tm0.x
        );
    } else if (flags.y == 4u) {
        tone_mapped = float3(
            gamma_tone_channel(normalized_rgb.x),
            gamma_tone_channel(normalized_rgb.y),
            gamma_tone_channel(normalized_rgb.z)
        );
    } else if (flags.y == 5u) {
        tone_mapped = tm0.x * normalized_rgb;
    } else if (flags.y == 6u) {
        tone_mapped = float3(
            spline_tone_channel(normalized_rgb.x),
            spline_tone_channel(normalized_rgb.y),
            spline_tone_channel(normalized_rgb.z)
        );
    } else if (flags.y == 7u) {
        tone_mapped = float3(
            bt2390_tone_channel(linear_bt2020.x),
            bt2390_tone_channel(linear_bt2020.y),
            bt2390_tone_channel(linear_bt2020.z)
        );
    } else {
        tone_mapped = float3(
            bt2446a_tone_channel(normalized_rgb.x),
            bt2446a_tone_channel(normalized_rgb.y),
            bt2446a_tone_channel(normalized_rgb.z)
        );
    }

    tone_mapped = saturate(tone_mapped);
    float3 linear_bt709 = saturate(bt2020_to_bt709(tone_mapped));
    // sRGB レンダーターゲット（output_kind == 1）は線形値をそのまま返す（encode→decode 恒等往復を短絡）。
    [branch]
    if (flags.z == 1u) {
        return float4(linear_bt709, 1.0);
    }
    float3 output_rgb = float3(
        saturate(srgb_encode_channel(linear_bt709.x)),
        saturate(srgb_encode_channel(linear_bt709.y)),
        saturate(srgb_encode_channel(linear_bt709.z))
    );
    return float4(output_rgb, 1.0);
}

float4 ps_sdr(VertexOutput input) : SV_Target {
    return shade_sdr(sample_yuv_2d(input.uv));
}

float4 ps_sdr_array(VertexOutput input) : SV_Target {
    return shade_sdr(sample_yuv_array(input.uv));
}

float4 ps_hdr_passthrough(VertexOutput input) : SV_Target {
    return shade_hdr_passthrough(sample_yuv_2d(input.uv));
}

float4 ps_hdr_passthrough_array(VertexOutput input) : SV_Target {
    return shade_hdr_passthrough(sample_yuv_array(input.uv));
}

float4 ps_hdr_tonemap(VertexOutput input) : SV_Target {
    return shade_hdr_tonemap(sample_yuv_2d(input.uv));
}

float4 ps_hdr_tonemap_array(VertexOutput input) : SV_Target {
    return shade_hdr_tonemap(sample_yuv_array(input.uv));
}

// HDR 実測ピーク輝度 (hdr-compute-peak=yes) 用 Compute Shader。
// 4x4 ストライドで可視 Y 平面を走査し、groupshared 配列の並列木リダクション（全 8 段バリア維持）で
// スレッドグループ内 256 スレッドを集約してからグローバル InterlockedMax を 1 回だけ発行する。
RWByteAddressBuffer peak_output : register(u0);
groupshared uint s_max[256];

[numthreads(16, 16, 1)]
void cs_peak_main(uint3 tid : SV_DispatchThreadID, uint gidx : SV_GroupIndex) {
    uint x = tid.x * 4u;
    uint y = tid.y * 4u;
    // 範囲外スレッドも 0u で明示初期化し、リダクション時の未初期化参照を防ぐ。
    uint quantized = 0u;
    if (x < src_width && y < src_height) {
        float luma = y_tex.Load(int3((int)x, (int)y, 0)).r * peak_sample_scale;
        quantized = (uint)(saturate(luma) * 65535.0 + 0.5);
    }
    s_max[gidx] = quantized;
    GroupMemoryBarrierWithGroupSync();
    // Intel/AMD Wave64 および WARP でのデータ競合を防ぐため、全 8 段 (128..1) すべてで同期を維持する。
    [unroll]
    for (uint s = 128u; s > 0u; s >>= 1u) {
        if (gidx < s) {
            s_max[gidx] = max(s_max[gidx], s_max[gidx + s]);
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (gidx == 0u && s_max[0] > 0u) {
        uint ignored;
        peak_output.InterlockedMax(0, s_max[0], ignored);
    }
}

[numthreads(16, 16, 1)]
void cs_peak_array_main(uint3 tid : SV_DispatchThreadID, uint gidx : SV_GroupIndex) {
    uint x = tid.x * 4u;
    uint y = tid.y * 4u;
    // 範囲外スレッドも 0u で明示初期化し、リダクション時の未初期化参照を防ぐ。
    uint quantized = 0u;
    if (x < src_width && y < src_height) {
        float luma = y_tex_array.Load(int4((int)x, (int)y, (int)array_slice, 0)).r * peak_sample_scale;
        quantized = (uint)(saturate(luma) * 65535.0 + 0.5);
    }
    s_max[gidx] = quantized;
    GroupMemoryBarrierWithGroupSync();
    // Intel/AMD Wave64 および WARP でのデータ競合を防ぐため、全 8 段 (128..1) すべてで同期を維持する。
    [unroll]
    for (uint s = 128u; s > 0u; s >>= 1u) {
        if (gidx < s) {
            s_max[gidx] = max(s_max[gidx], s_max[gidx + s]);
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (gidx == 0u && s_max[0] > 0u) {
        uint ignored;
        peak_output.InterlockedMax(0, s_max[0], ignored);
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
