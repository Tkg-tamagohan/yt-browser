//! 描画・HDR・HW デコード・D3D11 ゼロコピーの結合テストスイート。

mod common;

use std::sync::Mutex;

// Linux CI (Mesa llvmpipe) では同一プロセス内で複数スレッドが wgpu/Vulkan インスタンスを
// 並行生成・破棄すると SIGSEGV を起こすことがあるため、ヘッドレス GPU テストを直列化する。
pub(crate) static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

/// ヘッドレス GPU テスト用描画器を作成する。
/// 非 Windows では `wgpu_backend` 側で `Instance` / `Adapter` をプロセス内共有し、
/// テスト間の状態汚染を防ぐため `Device` は呼び出しごとに新規作成する。
pub(crate) fn shared_headless_renderer(
) -> Result<ytb_player::render::GpuYuvRenderer, ytb_player::error::YtbError> {
    ytb_player::render::GpuYuvRenderer::new_headless()
}

#[path = "it_render_hdr_gpu/hdr.rs"]
mod hdr;
#[path = "it_render_hdr_gpu/hwdecode.rs"]
mod hwdecode;
#[path = "it_render_hdr_gpu/pipeline.rs"]
mod pipeline;
#[path = "it_render_hdr_gpu/zero_copy.rs"]
mod zero_copy;

/// W2A-5 (`PLAYER-OPT-05`) 黄金値回帰テスト。
/// 既存 `yuv.hlsl` の厳密な `f64` リファレンス実装と GPU オフスクリーン描画結果を比較し、
/// 全 9 トーンマッピング方式・BT.601/709/2020・Limited/Full・8/10bit・恒等短絡（PQ→PQ / HLG→HLG / sRGB）の
/// 差分が RGBA8 で `<= ±1/255`、Float16 で `<= 1e-4` 以内であることを検証する。
mod golden_tone_mapping_and_color {
    use super::GPU_TEST_LOCK;
    use ytb_player::hdr::{
        HdrTransfer, ToneMapping, VideoColorMetadata, VideoColorRange, YuvColorSpace,
    };
    use ytb_player::model::Yuv420Frame;
    use ytb_player::render::RenderColorOptions;

    fn pq_eotf(encoded: f64) -> f64 {
        const M1: f64 = 0.1593017578125;
        const M2: f64 = 78.84375;
        const C1: f64 = 0.8359375;
        const C2: f64 = 18.8515625;
        const C3: f64 = 18.6875;
        let powered = encoded.clamp(0.0, 1.0).powf(1.0 / M2);
        ((powered - C1).max(0.0) / (C2 - C3 * powered).max(1e-7)).powf(1.0 / M1)
    }

    fn pq_encode(linear_val: f64) -> f64 {
        const M1: f64 = 0.1593017578125;
        const M2: f64 = 78.84375;
        const C1: f64 = 0.8359375;
        const C2: f64 = 18.8515625;
        const C3: f64 = 18.6875;
        let powered = linear_val.clamp(0.0, 1.0).powf(M1);
        ((C1 + C2 * powered) / (1.0 + C3 * powered)).powf(M2)
    }

    fn hlg_inverse(encoded: f64) -> f64 {
        const A: f64 = 0.17883277;
        const B: f64 = 0.28466892;
        const C: f64 = 0.55991073;
        if encoded <= 0.5 {
            encoded * encoded / 3.0
        } else {
            (((encoded - C) / A).exp() + B) / 12.0
        }
    }

    #[cfg(windows)]
    fn hlg_oetf(linear_val: f64) -> f64 {
        const A: f64 = 0.17883277;
        const B: f64 = 0.28466892;
        const C: f64 = 0.55991073;
        if linear_val <= 1.0 / 12.0 {
            (3.0 * linear_val).max(0.0).sqrt()
        } else {
            A * (12.0 * linear_val - B).max(1e-7).ln() + C
        }
    }

    fn bt2020_to_bt709(rgb: [f64; 3]) -> [f64; 3] {
        [
            1.660491 * rgb[0] - 0.587641 * rgb[1] - 0.072850 * rgb[2],
            -0.124551 * rgb[0] + 1.132900 * rgb[1] - 0.008349 * rgb[2],
            -0.018151 * rgb[0] - 0.100579 * rgb[1] + 1.118730 * rgb[2],
        ]
    }

    fn srgb_encode(linear_val: f64) -> f64 {
        if linear_val <= 0.0031308 {
            12.92 * linear_val
        } else {
            1.055 * linear_val.max(0.0).powf(1.0 / 2.4) - 0.055
        }
    }

    fn srgb_decode(encoded: f64) -> f64 {
        let clamped = encoded.clamp(0.0, 1.0);
        if clamped <= 0.04045 {
            clamped / 12.92
        } else {
            ((clamped + 0.055) / 1.055).powf(2.4)
        }
    }

    fn hable_curve(x: f64) -> f64 {
        (x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14)
    }

    fn smoothstep_unit(edge0: f64, edge1: f64, value: f64) -> f64 {
        if edge0 == edge1 {
            return if value >= edge0 { 1.0 } else { 0.0 };
        }
        let x = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
        x * x * (3.0 - 2.0 * x)
    }

    fn lerp(a: f64, b: f64, t: f64) -> f64 {
        a + (b - a) * t
    }

    fn reference_decode_yuv(
        y: f64,
        u: f64,
        v: f64,
        bit_depth: u8,
        range: VideoColorRange,
        color_space: YuvColorSpace,
    ) -> [f64; 3] {
        let quantum = 2.0_f64.powi(i32::from(bit_depth) - 8);
        let max_code = 2.0_f64.powi(i32::from(bit_depth)) - 1.0;
        let center = 128.0 * quantum / max_code;
        let (yy, uu, vv) = match range {
            VideoColorRange::Full => (y, u - center, v - center),
            VideoColorRange::Limited => {
                let black = 16.0 * quantum / max_code;
                let y_scale = max_code / (219.0 * quantum);
                let uv_scale = max_code / (224.0 * quantum);
                (
                    y_scale * (y - black),
                    uv_scale * (u - center),
                    uv_scale * (v - center),
                )
            }
        };
        match color_space {
            YuvColorSpace::Bt2020 => [
                yy + 1.474600 * vv,
                yy - 0.164553 * uu - 0.571353 * vv,
                yy + 1.881400 * uu,
            ],
            YuvColorSpace::Bt709 => [
                yy + 1.574800 * vv,
                yy - 0.187324 * uu - 0.468124 * vv,
                yy + 1.855600 * uu,
            ],
            YuvColorSpace::Bt601 => [
                yy + 1.402000 * vv,
                yy - 0.344136 * uu - 0.714136 * vv,
                yy + 1.772000 * uu,
            ],
        }
    }

    fn reference_tone_map_channel(
        tm: ToneMapping,
        normalized_sig: f64,
        ref_unit_sig: f64,
        normalized_peak: f64,
        sig_peak: f64,
        dst_peak: f64,
    ) -> f64 {
        match tm {
            ToneMapping::Clip => normalized_sig.clamp(0.0, 1.0),
            ToneMapping::Mobius => {
                if normalized_peak <= 1.000001 {
                    return normalized_sig;
                }
                let j = 0.3;
                let a = -j * j * (normalized_peak - 1.0) / (j * j - 2.0 * j + normalized_peak);
                let b = (j * j - 2.0 * j * normalized_peak + normalized_peak)
                    / (normalized_peak - 1.0).max(1e-6);
                let scale = (b * b + 2.0 * b * j + j * j) / (b - a);
                if normalized_sig <= j {
                    normalized_sig
                } else {
                    scale * (normalized_sig + a) / (normalized_sig + b)
                }
            }
            ToneMapping::Reinhard => {
                let offset = 1.0;
                let scale = (normalized_peak + offset) / normalized_peak.max(1e-6);
                normalized_sig / (normalized_sig + offset).max(1e-6) * scale
            }
            ToneMapping::Hable => hable_curve(normalized_sig) / hable_curve(normalized_peak),
            ToneMapping::Gamma => {
                let cutoff = 0.05;
                let gamma = 1.0 / 1.8;
                let scale = (cutoff / normalized_peak.max(1e-6)).powf(gamma) / cutoff;
                if normalized_sig <= cutoff {
                    scale * normalized_sig
                } else {
                    (normalized_sig.max(0.0) / normalized_peak.max(1e-6)).powf(gamma)
                }
            }
            ToneMapping::Linear => (1.0 / normalized_peak).min(1.0) * normalized_sig,
            ToneMapping::Spline => {
                let output_peak_nits = 100.0;
                let input_peak_nits = (normalized_peak * output_peak_nits).max(output_peak_nits);
                let input_nits = normalized_sig.clamp(0.0, normalized_peak) * output_peak_nits;
                let input_max = pq_encode(input_peak_nits / 10000.0);
                let output_max = pq_encode(output_peak_nits / 10000.0);
                let mut x = pq_encode(input_nits.clamp(0.0, input_peak_nits) / 10000.0);

                let src_pivot = (input_max * 0.4).clamp(input_max * 0.1, input_max * 0.8);
                let adapted = output_max * (src_pivot / input_max.max(1e-7));
                let dst_knee_min = output_max * 0.1;
                let dst_knee_max = output_max * 0.8;
                let adaptation = lerp(1.0, 0.3, smoothstep_unit(0.0, dst_knee_min, src_pivot));
                let dst_pivot =
                    lerp(src_pivot.min(dst_knee_max), adapted, adaptation).max(dst_knee_min);

                let mut slope = dst_pivot / src_pivot.max(1e-7);
                let ratio = (1.5 * (input_max / output_max.max(1e-7) - 1.0)).clamp(0.2, 1.2);
                slope = slope.powf(0.5 * ratio);

                let in_min = -src_pivot;
                let in_max = input_max - src_pivot;
                let out_min = -dst_pivot;
                let out_max = output_max - dst_pivot;
                let xu = if slope * in_max > out_max {
                    (0.9 * 0.15) * out_max / slope.max(1e-7)
                } else {
                    0.0
                };
                let yu = slope * xu;
                let pk = (slope * in_min - out_min) / (out_min * in_min).max(1e-7);
                let qk = (slope * (in_max - xu) - (out_max - yu))
                    / ((out_max - yu) * (in_max - xu)).max(1e-7);

                x -= src_pivot;
                if x > xu {
                    x = yu + slope * (x - xu) / (1.0 + qk * (x - xu));
                } else if x > 0.0 {
                    x *= slope;
                } else {
                    x = slope * x / (1.0 + pk * x);
                }
                x = (x + dst_pivot).clamp(0.0, output_max);
                let output_nits = pq_eotf(x) * 10000.0;
                (output_nits / output_peak_nits).clamp(0.0, 1.0)
            }
            ToneMapping::Bt2390 => {
                let encoded_sig = pq_encode(ref_unit_sig * 203.0 / 10000.0);
                let encoded_peak = pq_encode(sig_peak * 203.0 / 10000.0).max(1e-7);
                let scale = 1.0 / encoded_peak;
                let normalized_sig = encoded_sig * scale;
                let max_lum = pq_encode(dst_peak * 203.0 / 10000.0) * scale;
                let ks = 1.5 * max_lum - 0.5;
                let mapped = if normalized_sig >= ks {
                    let tb = ((normalized_sig - ks) / (1.0 - ks).max(1e-7)).clamp(0.0, 1.0);
                    let tb2 = tb * tb;
                    let tb3 = tb2 * tb;
                    (2.0 * tb3 - 3.0 * tb2 + 1.0) * ks
                        + (tb3 - 2.0 * tb2 + tb) * (1.0 - ks)
                        + (-2.0 * tb3 + 3.0 * tb2) * max_lum
                } else {
                    normalized_sig
                };
                let encoded_out = mapped * encoded_peak;
                let linear_ref = pq_eotf(encoded_out) * (10000.0 / 203.0);
                (linear_ref / dst_peak.max(1e-7)).clamp(0.0, 1.0)
            }
            ToneMapping::Bt2446a => {
                let output_peak_nits = (dst_peak * 203.0).max(1.0);
                let input_peak_nits = (normalized_peak * output_peak_nits).max(output_peak_nits);
                let input_nits = normalized_sig.max(0.0) * output_peak_nits;
                let phdr = 1.0 + 32.0 * (input_peak_nits / 10000.0).powf(1.0 / 2.4);
                let psdr = 1.0 + 32.0 * (output_peak_nits / 10000.0).powf(1.0 / 2.4);
                let input_normalized = (input_nits / input_peak_nits).clamp(0.0, 1.0);
                let mut x = input_normalized.powf(1.0 / 2.4);
                x = (1.0 + (phdr - 1.0) * x).ln() / phdr.ln();
                if x <= 0.7399 {
                    x *= 1.0770;
                } else if x < 0.9909 {
                    x = (-1.1510 * x + 2.7811) * x - 0.6302;
                } else {
                    x = 0.5 * x + 0.5;
                }
                x = (psdr.powf(x) - 1.0) / (psdr - 1.0);
                let white = output_peak_nits.powf(1.0 / 2.4);
                let output_nits = (white * x).max(0.0).powf(2.4);
                (output_nits / output_peak_nits).clamp(0.0, 1.0)
            }
        }
    }

    fn reference_shade_yuv(
        y: f64,
        u: f64,
        v: f64,
        bit_depth: u8,
        options: &RenderColorOptions,
    ) -> [f64; 3] {
        let encoded_rgb = reference_decode_yuv(
            y,
            u,
            v,
            bit_depth,
            options.metadata.range,
            options.metadata.color_space,
        );
        if options.metadata.transfer == HdrTransfer::Sdr {
            let mut rgb = encoded_rgb.map(|c| c.clamp(0.0, 1.0));
            if options.surface_output.is_none() && options.sdr_output_is_srgb {
                rgb = rgb.map(srgb_decode);
            }
            return rgb;
        }
        #[cfg(windows)]
        if let Some(surface_out) = options.surface_output {
            use ytb_player::hdr::HdrSurfaceOutput;
            if (options.metadata.transfer == HdrTransfer::Pq && surface_out == HdrSurfaceOutput::Pq)
                || (options.metadata.transfer == HdrTransfer::Hlg
                    && surface_out == HdrSurfaceOutput::Hlg)
            {
                return encoded_rgb.map(|c| c.clamp(0.0, 1.0));
            }
            let linear_bt2020 = match options.metadata.transfer {
                HdrTransfer::Pq => encoded_rgb.map(pq_eotf),
                HdrTransfer::Hlg => encoded_rgb.map(hlg_inverse),
                HdrTransfer::Sdr => unreachable!(),
            };
            let reference_peak = if options.metadata.transfer == HdrTransfer::Hlg {
                1000.0
            } else {
                10000.0
            };
            return match surface_out {
                HdrSurfaceOutput::Pq => linear_bt2020.map(|c| pq_encode(c.clamp(0.0, 1.0))),
                HdrSurfaceOutput::Hlg => linear_bt2020.map(|c| hlg_oetf(c.clamp(0.0, 1.0))),
                HdrSurfaceOutput::ExtendedSrgbLinear => {
                    bt2020_to_bt709(linear_bt2020.map(|c| c * (reference_peak / 100.0)))
                        .map(|c| c.clamp(0.0, 64.0))
                }
            };
        }

        let linear_bt2020 = match options.metadata.transfer {
            HdrTransfer::Pq => encoded_rgb.map(pq_eotf),
            HdrTransfer::Hlg => encoded_rgb.map(hlg_inverse),
            HdrTransfer::Sdr => unreachable!(),
        };
        let source_peak = options
            .measured_peak_nits
            .filter(|v| options.hdr_compute_peak && v.is_finite() && *v > 0.0)
            .or_else(|| options.metadata.metadata_peak_nits())
            .unwrap_or(1000.0)
            .max(1.0);
        let reference_peak = if options.metadata.transfer == HdrTransfer::Hlg {
            1000.0
        } else {
            10000.0
        };
        let ref_units = linear_bt2020.map(|c| c * (reference_peak / 203.0));
        let sig_peak = (source_peak / 203.0).max(1e-7);
        let dst_peak = (100.0 / 203.0_f64).max(1e-7);
        let normalized_rgb = ref_units.map(|c| c / dst_peak);
        let normalized_peak = (sig_peak / dst_peak).max(1.0);

        let tone_mapped = [0, 1, 2].map(|i| {
            reference_tone_map_channel(
                options.tone_mapping,
                normalized_rgb[i],
                ref_units[i],
                normalized_peak,
                sig_peak,
                dst_peak,
            )
            .clamp(0.0, 1.0)
        });
        let linear_bt709 = bt2020_to_bt709(tone_mapped).map(|c| c.clamp(0.0, 1.0));
        if options.sdr_output_is_srgb {
            linear_bt709
        } else {
            linear_bt709.map(|c| srgb_encode(c).clamp(0.0, 1.0))
        }
    }

    fn make_solid_frame_8bit(y: u8, u: u8, v: u8, semi_planar: bool) -> Yuv420Frame {
        if semi_planar {
            Yuv420Frame::new_semi_planar(2, 2, 8, 1, 1, false, vec![y; 4], vec![u, v])
        } else {
            Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![y; 4], vec![u], vec![v])
        }
    }

    fn make_solid_frame_10bit(
        y10: u16,
        u10: u16,
        v10: u16,
        upper_aligned: bool,
        semi_planar: bool,
    ) -> Yuv420Frame {
        let encode = |v: u16| -> [u8; 2] {
            let shifted = if upper_aligned { v << 6 } else { v };
            shifted.to_le_bytes()
        };
        let y_bytes = encode(y10).repeat(4);
        let u_bytes = encode(u10).to_vec();
        let v_bytes = encode(v10).to_vec();
        if semi_planar {
            Yuv420Frame::new_semi_planar(
                2,
                2,
                10,
                1,
                1,
                upper_aligned,
                y_bytes,
                [u_bytes, v_bytes].concat(),
            )
        } else {
            Yuv420Frame::new_planar(2, 2, 10, 1, 1, upper_aligned, y_bytes, u_bytes, v_bytes)
        }
    }

    fn normalized_sample_for_frame(
        code: u16,
        bit_depth: u8,
        upper_aligned: bool,
        sample_scale: f32,
    ) -> f64 {
        if bit_depth == 8 {
            f64::from(code) / 255.0
        } else {
            let stored = if upper_aligned { code << 6 } else { code };
            (f64::from(stored) / 65535.0) * f64::from(sample_scale)
        }
    }

    fn assert_rgba8_within_1_lsb(actual: &[u8], expected_rgb: [f64; 3], label: &str) {
        for (ch, expected) in expected_rgb.into_iter().enumerate() {
            let expected_u8 = (expected.clamp(0.0, 1.0) * 255.0).round() as i32;
            let got = i32::from(actual[ch]);
            let diff = (got - expected_u8).abs();
            assert!(
                diff <= 1,
                "{label} ch={ch}: got={got}, expected={expected_u8} ({expected:.6}), diff={diff} > 1/255"
            );
        }
        assert_eq!(actual[3], 255, "{label}: alpha must be 255");
    }

    #[test]
    fn w2a_5_golden_all_9_tone_mappers_pq_and_hlg_8bit_and_10bit_within_1_lsb() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = crate::shared_headless_renderer().unwrap();

        let samples_8bit = [
            (48_u8, 128_u8, 128_u8),
            (128, 128, 128),
            (180, 105, 165),
            (215, 150, 95),
            (235, 128, 128),
        ];
        let samples_10bit = [
            (220_u16, 512_u16, 512_u16),
            (512, 512, 512),
            (720, 420, 660),
            (880, 512, 512),
        ];

        for transfer in [HdrTransfer::Pq, HdrTransfer::Hlg] {
            for tm in ToneMapping::ALL {
                for peak in [100.0_f64, 1000.0, 4000.0] {
                    for sdr_output_is_srgb in [false, true] {
                        let options = RenderColorOptions {
                            metadata: VideoColorMetadata {
                                color_space: YuvColorSpace::Bt2020,
                                range: VideoColorRange::Limited,
                                transfer,
                                bt2020_primaries: true,
                                ..VideoColorMetadata::default()
                            },
                            tone_mapping: tm,
                            hdr_compute_peak: true,
                            measured_peak_nits: Some(peak),
                            surface_output: None,
                            sdr_output_is_srgb,
                        };

                        for &(y, u, v) in &samples_8bit {
                            let frame = make_solid_frame_8bit(y, u, v, false);
                            let rendered = renderer
                                .render_offscreen_with_options(&frame, &options)
                                .unwrap();
                            let expected = reference_shade_yuv(
                                f64::from(y) / 255.0,
                                f64::from(u) / 255.0,
                                f64::from(v) / 255.0,
                                8,
                                &options,
                            );
                            assert_rgba8_within_1_lsb(
                                &rendered.pixels[0..4],
                                expected,
                                &format!(
                                    "8bit {transfer:?}/{tm:?}/peak={peak}/srgb={sdr_output_is_srgb}/yuv=({y},{u},{v})"
                                ),
                            );
                        }

                        for &(y10, u10, v10) in &samples_10bit {
                            for (upper_aligned, semi_planar) in [(false, false), (true, true)] {
                                let frame = make_solid_frame_10bit(
                                    y10,
                                    u10,
                                    v10,
                                    upper_aligned,
                                    semi_planar,
                                );
                                let rendered = renderer
                                    .render_offscreen_with_options(&frame, &options)
                                    .unwrap();
                                let ss = frame.sample_scale();
                                let expected = reference_shade_yuv(
                                    normalized_sample_for_frame(y10, 10, upper_aligned, ss),
                                    normalized_sample_for_frame(u10, 10, upper_aligned, ss),
                                    normalized_sample_for_frame(v10, 10, upper_aligned, ss),
                                    10,
                                    &options,
                                );
                                assert_rgba8_within_1_lsb(
                                    &rendered.pixels[0..4],
                                    expected,
                                    &format!(
                                        "10bit(upper={upper_aligned},semi={semi_planar}) {transfer:?}/{tm:?}/peak={peak}/srgb={sdr_output_is_srgb}/yuv=({y10},{u10},{v10})"
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn w2a_5_golden_sdr_matrices_ranges_and_bit_depths_within_1_lsb() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = crate::shared_headless_renderer().unwrap();

        let samples_8bit = [
            (16_u8, 128_u8, 128_u8),
            (81, 90, 240),
            (145, 54, 34),
            (180, 180, 90),
            (235, 128, 128),
        ];
        let samples_10bit = [
            (64_u16, 512_u16, 512_u16),
            (324, 360, 960),
            (580, 216, 136),
            (940, 512, 512),
        ];

        for color_space in [
            YuvColorSpace::Bt601,
            YuvColorSpace::Bt709,
            YuvColorSpace::Bt2020,
        ] {
            for range in [VideoColorRange::Limited, VideoColorRange::Full] {
                for sdr_output_is_srgb in [false, true] {
                    let options = RenderColorOptions {
                        metadata: VideoColorMetadata {
                            color_space,
                            range,
                            transfer: HdrTransfer::Sdr,
                            ..VideoColorMetadata::default()
                        },
                        sdr_output_is_srgb,
                        ..RenderColorOptions::default()
                    };

                    for &(y, u, v) in &samples_8bit {
                        for semi_planar in [false, true] {
                            let frame = make_solid_frame_8bit(y, u, v, semi_planar);
                            let rendered = renderer
                                .render_offscreen_with_options(&frame, &options)
                                .unwrap();
                            let expected = reference_shade_yuv(
                                f64::from(y) / 255.0,
                                f64::from(u) / 255.0,
                                f64::from(v) / 255.0,
                                8,
                                &options,
                            );
                            assert_rgba8_within_1_lsb(
                                &rendered.pixels[0..4],
                                expected,
                                &format!(
                                    "SDR 8bit(semi={semi_planar}) {color_space:?}/{range:?}/srgb={sdr_output_is_srgb}/yuv=({y},{u},{v})"
                                ),
                            );
                        }
                    }

                    for &(y10, u10, v10) in &samples_10bit {
                        for (upper_aligned, semi_planar) in [(false, false), (true, true)] {
                            let frame =
                                make_solid_frame_10bit(y10, u10, v10, upper_aligned, semi_planar);
                            let rendered = renderer
                                .render_offscreen_with_options(&frame, &options)
                                .unwrap();
                            let ss = frame.sample_scale();
                            let expected = reference_shade_yuv(
                                normalized_sample_for_frame(y10, 10, upper_aligned, ss),
                                normalized_sample_for_frame(u10, 10, upper_aligned, ss),
                                normalized_sample_for_frame(v10, 10, upper_aligned, ss),
                                10,
                                &options,
                            );
                            assert_rgba8_within_1_lsb(
                                &rendered.pixels[0..4],
                                expected,
                                &format!(
                                    "SDR 10bit(upper={upper_aligned},semi={semi_planar}) {color_space:?}/{range:?}/srgb={sdr_output_is_srgb}/yuv=({y10},{u10},{v10})"
                                ),
                            );
                        }
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    fn half_to_f32(bytes: &[u8]) -> f32 {
        let bits = u16::from_ne_bytes([bytes[0], bytes[1]]);
        let sign = if bits & 0x8000 != 0 { -1.0_f32 } else { 1.0 };
        let exponent = (bits >> 10) & 0x1f;
        let fraction = bits & 0x3ff;
        if exponent == 0 {
            return sign * f32::from(fraction) * 2.0_f32.powi(-24);
        }
        if exponent == 0x1f {
            return if fraction == 0 {
                sign * f32::INFINITY
            } else {
                f32::NAN
            };
        }
        sign * (1.0 + f32::from(fraction) / 1024.0) * 2.0_f32.powi(i32::from(exponent) - 15)
    }

    #[cfg(windows)]
    fn f32_to_half_rtz_f32(value: f32) -> f32 {
        let bits = value.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
        let frac = bits & 0x7fffff;
        let h: u16 = if exp <= 0 {
            if exp < -10 {
                sign
            } else {
                let mant = (frac | 0x800000) >> (1 - exp);
                sign | ((mant >> 13) as u16)
            }
        } else if exp >= 0x1f {
            sign | 0x7bff
        } else {
            sign | ((exp as u16) << 10) | ((frac >> 13) as u16)
        };
        half_to_f32(&h.to_ne_bytes())
    }

    #[cfg(windows)]
    fn f32_to_half_rne_f32(value: f32) -> f32 {
        let bits = value.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
        let frac = bits & 0x7fffff;
        let h: u16 = if exp <= 0 {
            if exp < -10 {
                sign
            } else {
                let mant = (frac | 0x800000) >> (1 - exp);
                let round_bit = 1_u32 << 12;
                let rounded = (mant + round_bit - 1 + ((mant >> 13) & 1)) >> 13;
                sign | (rounded as u16)
            }
        } else if exp >= 0x1f {
            sign | 0x7c00
        } else {
            let round_bit = 1_u32 << 12;
            let rounded = frac + round_bit - 1 + ((frac >> 13) & 1);
            if rounded >= 0x800000 {
                sign | (((exp + 1) as u16) << 10)
            } else {
                sign | ((exp as u16) << 10) | ((rounded >> 13) as u16)
            }
        };
        half_to_f32(&h.to_ne_bytes())
    }

    #[cfg(windows)]
    fn assert_rgba16f_within_1e4(actual: &[u8], expected_rgb: [f64; 3], label: &str) {
        // D3D11 仕様（Section 3.2.3.2）は R16G16B16A16_FLOAT 書き出し時の f32→f16 変換に
        // RTZ（ゼロ方向丸め）と RNE（最近接偶数丸め）の双方を許容するため、
        // 量子化前誤差 `<= 1e-4` の許容区間 `[min_f16(ref - 1e-4), max_f16(ref + 1e-4)]` で検証する。
        const TOL: f64 = 1e-4;
        for (ch, expected) in expected_rgb.into_iter().enumerate() {
            let got = half_to_f32(&actual[ch * 2..ch * 2 + 2]);
            let lo_src = (expected - TOL).max(0.0) as f32;
            let hi_src = (expected + TOL).max(0.0) as f32;
            let lo = f32_to_half_rtz_f32(lo_src).min(f32_to_half_rne_f32(lo_src));
            let hi = f32_to_half_rtz_f32(hi_src).max(f32_to_half_rne_f32(hi_src));
            assert!(
                got >= lo && got <= hi,
                "{label} ch={ch}: got={got:.6}, expected_f64={expected:.6}, allowed_f16=[{lo:.6}, {hi:.6}]"
            );
        }
        let alpha = half_to_f32(&actual[6..8]);
        assert!(
            (alpha - 1.0).abs() <= 1e-4,
            "{label}: alpha={alpha} must be 1.0"
        );
    }

    #[cfg(windows)]
    #[test]
    fn w2a_5_golden_float16_passthrough_identity_and_all_9_tone_mappers_within_1e4() {
        use ytb_player::hdr::{HdrSurfaceOutput, RenderTargetFormat};

        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = crate::shared_headless_renderer().unwrap();

        let p010_samples = [
            (220_u16, 512_u16, 512_u16),
            (512, 512, 512),
            (720, 420, 660),
            // 負の色成分を含む色域外 YUV で HLG→HLG / PQ→PQ の saturate(encoded_rgb) を検証
            (180, 900, 900),
            (880, 512, 512),
        ];

        // 1) HDR パススルー（PQ→PQ・HLG→HLG 恒等短絡、PQ↔HLG、PQ/HLG→scRGB）
        for transfer in [HdrTransfer::Pq, HdrTransfer::Hlg] {
            for surface_output in [
                HdrSurfaceOutput::Pq,
                HdrSurfaceOutput::Hlg,
                HdrSurfaceOutput::ExtendedSrgbLinear,
            ] {
                let options = RenderColorOptions {
                    metadata: VideoColorMetadata {
                        color_space: YuvColorSpace::Bt2020,
                        range: VideoColorRange::Limited,
                        transfer,
                        bt2020_primaries: true,
                        ..VideoColorMetadata::default()
                    },
                    hdr_compute_peak: true,
                    measured_peak_nits: Some(1000.0),
                    surface_output: Some(surface_output),
                    ..RenderColorOptions::default()
                };
                for &(y10, u10, v10) in &p010_samples {
                    let frame = make_solid_frame_10bit(y10, u10, v10, true, true);
                    let (_, _, pixels) = renderer
                        .render_offscreen_with_format(
                            &frame,
                            &options,
                            RenderTargetFormat::Rgba16Float,
                        )
                        .unwrap();
                    let ss = frame.sample_scale();
                    let expected = reference_shade_yuv(
                        normalized_sample_for_frame(y10, 10, true, ss),
                        normalized_sample_for_frame(u10, 10, true, ss),
                        normalized_sample_for_frame(v10, 10, true, ss),
                        10,
                        &options,
                    );
                    assert_rgba16f_within_1e4(
                        &pixels[0..8],
                        expected,
                        &format!(
                            "Float16 passthrough {transfer:?}->{surface_output:?} yuv=({y10},{u10},{v10})"
                        ),
                    );
                }
            }
        }

        // 2) 全 9 トーンマッピング方式 × PQ/HLG × sRGB 恒等短絡（false/true）を Float16 で検証
        for transfer in [HdrTransfer::Pq, HdrTransfer::Hlg] {
            for tm in ToneMapping::ALL {
                for peak in [100.0_f64, 1000.0, 4000.0] {
                    for sdr_output_is_srgb in [false, true] {
                        let options = RenderColorOptions {
                            metadata: VideoColorMetadata {
                                color_space: YuvColorSpace::Bt2020,
                                range: VideoColorRange::Limited,
                                transfer,
                                bt2020_primaries: true,
                                ..VideoColorMetadata::default()
                            },
                            tone_mapping: tm,
                            hdr_compute_peak: true,
                            measured_peak_nits: Some(peak),
                            surface_output: None,
                            sdr_output_is_srgb,
                        };
                        for &(y10, u10, v10) in &[
                            (220_u16, 512_u16, 512_u16),
                            (512, 512, 512),
                            (720, 420, 660),
                            (880, 512, 512),
                        ] {
                            let frame = make_solid_frame_10bit(y10, u10, v10, true, true);
                            let (_, _, pixels) = renderer
                                .render_offscreen_with_format(
                                    &frame,
                                    &options,
                                    RenderTargetFormat::Rgba16Float,
                                )
                                .unwrap();
                            let ss = frame.sample_scale();
                            let expected = reference_shade_yuv(
                                normalized_sample_for_frame(y10, 10, true, ss),
                                normalized_sample_for_frame(u10, 10, true, ss),
                                normalized_sample_for_frame(v10, 10, true, ss),
                                10,
                                &options,
                            );
                            assert_rgba16f_within_1e4(
                                &pixels[0..8],
                                expected,
                                &format!(
                                    "Float16 tm {transfer:?}/{tm:?}/peak={peak}/srgb={sdr_output_is_srgb} yuv=({y10},{u10},{v10})"
                                ),
                            );
                        }
                    }
                }
            }
        }
    }
}
