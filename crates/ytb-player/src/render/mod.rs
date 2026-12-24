use std::borrow::Cow;

use crate::error::YtbError;
use crate::hdr::{
    HdrSurfaceOutput, RenderTargetFormat, SurfaceColorSpaceKind, ToneMapping, VideoColorMetadata,
};
use crate::model::{RgbaFrame, Yuv420Frame, Yuv420PlaneLayout};

/// スワップチェーン末尾へ合成するオーバーレイの GPU キャッシュスロット識別子。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum OverlaySlot {
    TopBar = 0,
    BottomBar = 1,
    Popover = 2,
}

/// オーバーレイスロットの最大数。
pub const MAX_OVERLAY_SLOTS: usize = 3;

/// スワップチェーン末尾へ合成する任意矩形オーバーレイ入力。
#[derive(Debug, Clone, Copy)]
pub struct OverlayQuad<'a> {
    pub slot: OverlaySlot,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
    pub revision: u64,
}

/// 物理ピクセル座標 `(x, y, width, height)` をターゲット寸法に対する NDC `(x_left, y_bottom, x_right, y_top)` へ変換する。
pub(crate) fn overlay_rect_ndc(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    target_width: u32,
    target_height: u32,
) -> [f32; 4] {
    let tw = target_width as f32;
    let th = target_height as f32;
    let x_left = (2.0 * x as f32 / tw) - 1.0;
    let x_right = (2.0 * (x as f32 + width as f32) / tw) - 1.0;
    let y_top = 1.0 - (2.0 * y as f32 / th);
    let y_bottom = 1.0 - (2.0 * (y as f32 + height as f32) / th);
    [x_left, y_bottom, x_right, y_top]
}

/// サーフェスのレンダーターゲット形式と色空間からオーバーレイシェーダの `output_kind` (0..=4) を返す。
pub fn surface_output_kind(format: RenderTargetFormat, color_space: SurfaceColorSpaceKind) -> u32 {
    match color_space {
        SurfaceColorSpaceKind::Bt2100Pq => HdrSurfaceOutput::Pq.shader_kind(),
        SurfaceColorSpaceKind::Bt2100Hlg => HdrSurfaceOutput::Hlg.shader_kind(),
        SurfaceColorSpaceKind::ExtendedSrgbLinear => {
            HdrSurfaceOutput::ExtendedSrgbLinear.shader_kind()
        }
        SurfaceColorSpaceKind::Srgb => u32::from(matches!(
            format,
            RenderTargetFormat::Bgra8UnormSrgb | RenderTargetFormat::Rgba8UnormSrgb
        )),
    }
}

#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
pub use d3d11::{
    AsyncPeakMeasurement, D3d11DeviceProvider, D3d11SharedDeviceContext, D3d11WindowSurface,
    D3d11ZeroCopyFrame, D3d11ZeroCopyRing, D3d12CrossApiContext, D3d12DirectReadback,
    D3d12MappedPlanes, D3d12ReadbackFormat, D3d12ReadbackSource, D3d12ZeroCopyRing,
    DirectArraySrvs, GpuYuvRenderer, ReentrantDeviceLock, D3D12_FENCE_WAIT_TIMEOUT_MS,
};

#[cfg(not(windows))]
mod wgpu_backend;
#[cfg(not(windows))]
pub use wgpu_backend::GpuYuvRenderer;

/// D3D11 専用色変換コンスタントバッファのバイト長（16 バイトアライン × 8 スロット）。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const D3D11_COLOR_PARAMS_SIZE: usize = 128;

/// D3D11 ピクセルシェーダ専用コンスタントバッファ（128 バイト、16 バイトアライン）。
/// `wgpu_backend.rs` 向けの既存 48 バイト `RenderColorOptions::uniform_bytes` とは独立させる。
#[cfg_attr(not(windows), allow(dead_code))]
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct D3d11ColorParams {
    /// `[transfer_kind, tone_mapping, output_kind, plane_layout]`
    pub flags: [u32; 4],
    /// `[y_mul, y_add, uv_mul, uv_add]`（`sample_scale`・量子化レンジ・ビット深度を事前合成）
    pub yuv_quant: [f32; 4],
    /// `[r_v, g_u, g_v, b_u]`（BT.601 / BT.709 / BT.2020 YUV→RGB 行列係数）
    pub yuv_matrix: [f32; 4],
    /// `[uv_max_x, uv_max_y, y_uv_limit_x, y_uv_limit_y]`
    pub uv_bounds: [f32; 4],
    /// `[c_uv_limit_x, c_uv_limit_y, hdr_norm_scale, scrgb_scale]`
    pub uv_chroma_and_hdr: [f32; 4],
    /// トーンマッピング方式別の事前計算定数グループ 0
    pub tm0: [f32; 4],
    /// トーンマッピング方式別の事前計算定数グループ 1
    pub tm1: [f32; 4],
    /// トーンマッピング方式別の事前計算定数グループ 2
    pub tm2: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<D3d11ColorParams>() == D3D11_COLOR_PARAMS_SIZE);
const _: () = assert!(std::mem::align_of::<D3d11ColorParams>() == 16);

#[cfg_attr(not(windows), allow(dead_code))]
impl D3d11ColorParams {
    pub(crate) fn to_bytes(self) -> [u8; D3D11_COLOR_PARAMS_SIZE] {
        let mut out = [0_u8; D3D11_COLOR_PARAMS_SIZE];
        for (i, v) in self.flags.into_iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&v.to_ne_bytes());
        }
        let float_groups = [
            self.yuv_quant,
            self.yuv_matrix,
            self.uv_bounds,
            self.uv_chroma_and_hdr,
            self.tm0,
            self.tm1,
            self.tm2,
        ];
        for (group_idx, group) in float_groups.into_iter().enumerate() {
            let base = 16 + group_idx * 16;
            for (i, v) in group.into_iter().enumerate() {
                let off = base + i * 4;
                out[off..off + 4].copy_from_slice(&v.to_ne_bytes());
            }
        }
        out
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn pq_encode_channel_f64(linear_val: f64) -> f64 {
    const M1: f64 = 0.1593017578125;
    const M2: f64 = 78.84375;
    const C1: f64 = 0.8359375;
    const C2: f64 = 18.8515625;
    const C3: f64 = 18.6875;
    let powered = linear_val.clamp(0.0, 1.0).powf(M1);
    ((C1 + C2 * powered) / (1.0 + C3 * powered)).powf(M2)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn smoothstep_unit_f64(edge0: f64, edge1: f64, value: f64) -> f64 {
    if edge0 == edge1 {
        return if value >= edge0 { 1.0 } else { 0.0 };
    }
    let x = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn lerp_f64(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

/// 1 フレームの色変換設定。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderColorOptions {
    pub metadata: VideoColorMetadata,
    pub tone_mapping: ToneMapping,
    pub hdr_compute_peak: bool,
    pub measured_peak_nits: Option<f64>,
    pub surface_output: Option<HdrSurfaceOutput>,
    pub sdr_output_is_srgb: bool,
}

impl Default for RenderColorOptions {
    fn default() -> Self {
        Self {
            metadata: VideoColorMetadata::default(),
            tone_mapping: ToneMapping::Clip,
            hdr_compute_peak: false,
            measured_peak_nits: None,
            surface_output: None,
            sdr_output_is_srgb: false,
        }
    }
}

impl RenderColorOptions {
    pub(crate) fn source_peak_nits(&self) -> f64 {
        let measured = self
            .measured_peak_nits
            .filter(|value| self.hdr_compute_peak && value.is_finite() && *value > 0.0);
        measured
            .or_else(|| self.metadata.metadata_peak_nits())
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(1000.0)
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn uniform_bytes(
        &self,
        bit_depth: u8,
        sample_scale: f32,
        plane_layout: Yuv420PlaneLayout,
    ) -> [u8; 48] {
        self.uniform_bytes_with_uv_max(bit_depth, sample_scale, plane_layout, 1.0, 1.0)
    }

    pub(crate) fn output_kind(&self) -> u32 {
        self.surface_output.map_or_else(
            || u32::from(self.sdr_output_is_srgb),
            HdrSurfaceOutput::shader_kind,
        )
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn uniform_bytes_with_uv_max(
        &self,
        bit_depth: u8,
        sample_scale: f32,
        plane_layout: Yuv420PlaneLayout,
        uv_max_x: f32,
        uv_max_y: f32,
    ) -> [u8; 48] {
        let mut out = [0_u8; 48];
        for (offset, value) in [
            self.metadata.matrix_kind(),
            self.metadata.transfer_kind(),
            self.tone_mapping.shader_kind(),
            self.output_kind(),
        ]
        .into_iter()
        .enumerate()
        {
            out[offset * 4..offset * 4 + 4].copy_from_slice(&value.to_ne_bytes());
        }
        out[16..20].copy_from_slice(&(self.source_peak_nits() as f32).to_ne_bytes());
        out[20..24].copy_from_slice(&100.0_f32.to_ne_bytes());
        out[24..28].copy_from_slice(
            &(u32::from(self.metadata.range == crate::hdr::VideoColorRange::Full)).to_ne_bytes(),
        );
        out[28..32].copy_from_slice(&(u32::from(bit_depth)).to_ne_bytes());
        out[32..36].copy_from_slice(&sample_scale.to_ne_bytes());
        out[36..40].copy_from_slice(
            &match plane_layout {
                Yuv420PlaneLayout::Planar3 => 0_u32,
                Yuv420PlaneLayout::SemiPlanar2 => 1_u32,
            }
            .to_ne_bytes(),
        );
        out[40..44].copy_from_slice(&uv_max_x.to_ne_bytes());
        out[44..48].copy_from_slice(&uv_max_y.to_ne_bytes());
        out
    }

    /// D3D11 ピクセルシェーダ向けに事前計算した 128 バイトコンスタントバッファ構造体を生成する。
    ///
    /// - 量子化スケール/オフセット（`sample_scale` 込）と YUV→RGB 行列係数を事前計算して毎ピクセルの `exp2`・除算・分岐を排除する。
    /// - 実テクスチャ寸法（D3D11VA はパディング込 `gpu.tex_width`/`gpu.tex_height`、CPU 経路は `frame.width`/`frame.height`）基準で
    ///   `y_uv_limit`/`c_uv_limit` を事前計算して毎ピクセルの `GetDimensions` と除算を排除する。
    /// - 全 9 方式のトーンマッピング定数を `target_peak_nits = 100.0`・`f64 -> f32` で事前計算する。
    #[cfg_attr(not(windows), allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn d3d11_color_params(
        &self,
        bit_depth: u8,
        sample_scale: f32,
        plane_layout: Yuv420PlaneLayout,
        uv_max_x: f32,
        uv_max_y: f32,
        tex_width: u32,
        tex_height: u32,
    ) -> D3d11ColorParams {
        let transfer_kind = self.metadata.transfer_kind();
        let tone_mapping_kind = self.tone_mapping.shader_kind();
        let output_kind = self.output_kind();
        let plane_layout_kind = match plane_layout {
            Yuv420PlaneLayout::Planar3 => 0_u32,
            Yuv420PlaneLayout::SemiPlanar2 => 1_u32,
        };

        // 量子化スケール/オフセット（bit_depth・Limited/Full・sample_scale を事前合成）
        let bd = i32::from(bit_depth.clamp(8, 16));
        let quantum = 2.0_f64.powi(bd - 8);
        let max_code = 2.0_f64.powi(bd) - 1.0;
        let center = 128.0 * quantum / max_code;
        let ss = f64::from(sample_scale);
        let range_full = self.metadata.range == crate::hdr::VideoColorRange::Full;
        let (y_mul, y_add, uv_mul, uv_add) = if range_full {
            (ss, 0.0, ss, -center)
        } else {
            let black = 16.0 * quantum / max_code;
            let y_scale = max_code / (219.0 * quantum);
            let uv_scale = max_code / (224.0 * quantum);
            (
                y_scale * ss,
                -(y_scale * black),
                uv_scale * ss,
                -(uv_scale * center),
            )
        };

        // YUV→RGB 行列係数 [r_v, g_u, g_v, b_u]
        let yuv_matrix = match self.metadata.color_space {
            crate::hdr::YuvColorSpace::Bt2020 => [1.4746_f32, -0.164553, -0.571353, 1.8814],
            crate::hdr::YuvColorSpace::Bt709 => [1.5748_f32, -0.187324, -0.468124, 1.8556],
            crate::hdr::YuvColorSpace::Bt601 => [1.402_f32, -0.344136, -0.714136, 1.772],
        };

        // 実テクスチャ寸法基準の UV 上限（D3D11VA パディング滲み防止）
        let max_u = if uv_max_x > 0.0 {
            f64::from(uv_max_x)
        } else {
            1.0
        };
        let max_v = if uv_max_y > 0.0 {
            f64::from(uv_max_y)
        } else {
            1.0
        };
        let tw = f64::from(tex_width.max(1));
        let th = f64::from(tex_height.max(1));
        let y_uv_limit_x = if max_u < 0.99999 {
            (max_u - 0.5 / tw).max(0.0)
        } else {
            1.0
        };
        let y_uv_limit_y = if max_v < 0.99999 {
            (max_v - 0.5 / th).max(0.0)
        } else {
            1.0
        };
        let c_uv_limit_x = if max_u < 0.99999 {
            (max_u - 1.0 / tw).max(0.0)
        } else {
            1.0
        };
        let c_uv_limit_y = if max_v < 0.99999 {
            (max_v - 1.0 / th).max(0.0)
        } else {
            1.0
        };

        // HDR 基準・トーンマッピング事前計算（target_peak_nits = 100.0、f64 -> f32）
        const TARGET_PEAK_NITS: f64 = 100.0;
        let source_peak = self.source_peak_nits().max(1.0);
        let reference_peak = if transfer_kind == 2 { 1000.0 } else { 10000.0 };
        let sig_peak = (source_peak / 203.0).max(1e-7);
        let dst_peak = (TARGET_PEAK_NITS / 203.0).max(1e-7);
        let normalized_peak = (sig_peak / dst_peak).max(1.0);
        let hdr_norm_scale = (reference_peak / 203.0) / dst_peak;
        let scrgb_scale = reference_peak / 100.0;

        let (tm0, tm1, tm2) = match self.tone_mapping {
            ToneMapping::Clip => ([0.0; 4], [0.0; 4], [0.0; 4]),
            ToneMapping::Mobius => {
                if normalized_peak <= 1.000001 {
                    // `sig_peak <= 1.000001` ガード時は恒等出力（しきい値を巨大値にして `sig <= j` を常に真にする）
                    ([0.0, 0.0, 1.0, 1e30_f32], [0.0; 4], [0.0; 4])
                } else {
                    let j = 0.3_f64;
                    let a = -j * j * (normalized_peak - 1.0) / (j * j - 2.0 * j + normalized_peak);
                    let b = (j * j - 2.0 * j * normalized_peak + normalized_peak)
                        / (normalized_peak - 1.0).max(1e-6);
                    let scale = (b * b + 2.0 * b * j + j * j) / (b - a);
                    (
                        [a as f32, b as f32, scale as f32, j as f32],
                        [0.0; 4],
                        [0.0; 4],
                    )
                }
            }
            ToneMapping::Reinhard => {
                let contrast = 0.5_f64;
                let offset = (1.0 - contrast) / contrast;
                let scale = (normalized_peak + offset) / normalized_peak.max(1e-6);
                ([offset as f32, scale as f32, 0.0, 0.0], [0.0; 4], [0.0; 4])
            }
            ToneMapping::Hable => {
                let exposure = normalized_peak;
                let hable_exp = (exposure * (2.51 * exposure + 0.03))
                    / (exposure * (2.43 * exposure + 0.59) + 0.14);
                let inv_hable_exp = 1.0 / hable_exp;
                ([inv_hable_exp as f32, 0.0, 0.0, 0.0], [0.0; 4], [0.0; 4])
            }
            ToneMapping::Gamma => {
                let cutoff = 0.05_f64;
                let gamma = 1.0_f64 / 1.8;
                let denom = normalized_peak.max(1e-6);
                let inv_peak = 1.0 / denom;
                let scale = (cutoff / denom).powf(gamma) / cutoff;
                (
                    [scale as f32, inv_peak as f32, cutoff as f32, gamma as f32],
                    [0.0; 4],
                    [0.0; 4],
                )
            }
            ToneMapping::Linear => {
                let linear_scale = (1.0 / normalized_peak).min(1.0);
                ([linear_scale as f32, 0.0, 0.0, 0.0], [0.0; 4], [0.0; 4])
            }
            ToneMapping::Spline => {
                let output_peak_nits = TARGET_PEAK_NITS;
                let input_peak_nits = (normalized_peak * output_peak_nits).max(output_peak_nits);
                let input_max = pq_encode_channel_f64(input_peak_nits / 10000.0);
                let output_max = pq_encode_channel_f64(output_peak_nits / 10000.0);

                let knee_min = 0.1_f64;
                let knee_max = 0.8_f64;
                let src_pivot = (input_max * 0.4).clamp(input_max * knee_min, input_max * knee_max);
                let target_ratio = src_pivot / input_max.max(1e-7);
                let adapted = output_max * target_ratio;
                let dst_knee_min = output_max * knee_min;
                let dst_knee_max = output_max * knee_max;
                let adaptation =
                    lerp_f64(1.0, 0.3, smoothstep_unit_f64(0.0, dst_knee_min, src_pivot));
                let dst_pivot =
                    lerp_f64(src_pivot.min(dst_knee_max), adapted, adaptation).max(dst_knee_min);

                let mut slope = dst_pivot / src_pivot.max(1e-7);
                let ratio = (1.5 * (input_max / output_max.max(1e-7) - 1.0)).clamp(0.2, 1.2);
                slope = slope.powf(0.5 * ratio);

                let in_min = -src_pivot;
                let in_max = input_max - src_pivot;
                let out_min = -dst_pivot;
                let out_max = output_max - dst_pivot;
                let linear_seg = 0.9 * 0.15;
                let xu = if slope * in_max > out_max {
                    linear_seg * out_max / slope.max(1e-7)
                } else {
                    0.0
                };
                let yu = slope * xu;
                let pk = (slope * in_min - out_min) / (out_min * in_min).max(1e-7);
                let qk = (slope * (in_max - xu) - (out_max - yu))
                    / ((out_max - yu) * (in_max - xu)).max(1e-7);

                (
                    [
                        src_pivot as f32,
                        dst_pivot as f32,
                        output_max as f32,
                        slope as f32,
                    ],
                    [xu as f32, yu as f32, pk as f32, qk as f32],
                    [
                        normalized_peak as f32,
                        (output_peak_nits / 10000.0) as f32,
                        (10000.0 / output_peak_nits) as f32,
                        (input_peak_nits / 10000.0) as f32,
                    ],
                )
            }
            ToneMapping::Bt2390 => {
                let encoded_peak = pq_encode_channel_f64(sig_peak * 203.0 / 10000.0).max(1e-7);
                let scale = 1.0 / encoded_peak;
                let max_lum = pq_encode_channel_f64(dst_peak * 203.0 / 10000.0) * scale;
                let ks = 1.5 * max_lum - 0.5;
                let one_minus_ks = 1.0 - ks;
                let inv_one_minus_ks = 1.0 / one_minus_ks.max(1e-7);
                let out_scale = (10000.0 / 203.0) / dst_peak.max(1e-7);
                let in_pq_scale = reference_peak / 10000.0;
                (
                    [encoded_peak as f32, scale as f32, max_lum as f32, ks as f32],
                    [
                        one_minus_ks as f32,
                        inv_one_minus_ks as f32,
                        out_scale as f32,
                        in_pq_scale as f32,
                    ],
                    [0.0; 4],
                )
            }
            ToneMapping::Bt2446a => {
                let output_peak_nits = (dst_peak * 203.0).max(1.0);
                let input_peak_nits = (normalized_peak * output_peak_nits).max(output_peak_nits);
                let phdr = 1.0 + 32.0 * (input_peak_nits / 10000.0).powf(1.0 / 2.4);
                let psdr = 1.0 + 32.0 * (output_peak_nits / 10000.0).powf(1.0 / 2.4);
                let in_norm_scale = output_peak_nits / input_peak_nits;
                let phdr_minus_1 = phdr - 1.0;
                let inv_log_phdr = 1.0 / phdr.ln();
                let inv_psdr_minus_1 = 1.0 / (psdr - 1.0);
                (
                    [
                        in_norm_scale as f32,
                        phdr_minus_1 as f32,
                        inv_log_phdr as f32,
                        psdr as f32,
                    ],
                    [inv_psdr_minus_1 as f32, 0.0, 0.0, 0.0],
                    [0.0; 4],
                )
            }
        };

        D3d11ColorParams {
            flags: [
                transfer_kind,
                tone_mapping_kind,
                output_kind,
                plane_layout_kind,
            ],
            yuv_quant: [y_mul as f32, y_add as f32, uv_mul as f32, uv_add as f32],
            yuv_matrix,
            uv_bounds: [
                max_u as f32,
                max_v as f32,
                y_uv_limit_x as f32,
                y_uv_limit_y as f32,
            ],
            uv_chroma_and_hdr: [
                c_uv_limit_x as f32,
                c_uv_limit_y as f32,
                hdr_norm_scale as f32,
                scrgb_scale as f32,
            ],
            tm0,
            tm1,
            tm2,
        }
    }

    /// D3D11 ピクセルシェーダ専用コンスタントバッファのバイト列（128 バイト）を返す。
    #[cfg_attr(not(windows), allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn d3d11_color_params_bytes(
        &self,
        bit_depth: u8,
        sample_scale: f32,
        plane_layout: Yuv420PlaneLayout,
        uv_max_x: f32,
        uv_max_y: f32,
        tex_width: u32,
        tex_height: u32,
    ) -> [u8; D3D11_COLOR_PARAMS_SIZE] {
        self.d3d11_color_params(
            bit_depth,
            sample_scale,
            plane_layout,
            uv_max_x,
            uv_max_y,
            tex_width,
            tex_height,
        )
        .to_bytes()
    }
}

/// surface への描画結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceDrawResult {
    Presented,
    Skipped,
    Outdated,
    Lost,
    /// D3D11 デバイス喪失（`DXGI_ERROR_DEVICE_REMOVED` / `RESET` 等）。
    /// `ResizeBuffers` だけでは復旧できないためデバイスとスワップチェーンの完全再生成が必要。
    DeviceLost,
    Failed(String),
}

/// YUV420P フレームをオフスクリーンテクスチャで RGBA8 へ変換する。
pub fn render_yuv420_offscreen(frame: &Yuv420Frame) -> Result<RgbaFrame, YtbError> {
    GpuYuvRenderer::new_headless()?.render_offscreen(frame)
}

/// 表面寸法と映像 DAR から中央配置の viewport を求める。
pub fn aspect_viewport(
    surface_width: u32,
    surface_height: u32,
    display_aspect_ratio: f64,
) -> Option<(f32, f32, f32, f32)> {
    if surface_width == 0
        || surface_height == 0
        || !display_aspect_ratio.is_finite()
        || display_aspect_ratio <= 0.0
    {
        return None;
    }
    let surface_width_f = f64::from(surface_width);
    let surface_height_f = f64::from(surface_height);
    let surface_aspect = surface_width_f / surface_height_f;
    let (width, height) = if surface_aspect > display_aspect_ratio {
        (surface_height_f * display_aspect_ratio, surface_height_f)
    } else {
        (surface_width_f, surface_width_f / display_aspect_ratio)
    };
    let width = width.clamp(1.0, surface_width_f);
    let height = height.clamp(1.0, surface_height_f);
    let x = ((surface_width_f - width) / 2.0).max(0.0) as f32;
    let y = ((surface_height_f - height) / 2.0).max(0.0) as f32;
    let width = (width as f32).min(surface_width as f32 - x);
    let height = (height as f32).min(surface_height as f32 - y);
    Some((x, y, width, height))
}

#[allow(dead_code)]
pub(crate) fn plane_bytes_for_upload<'a>(
    plane: &'a [u8],
    bit_depth: u8,
    upper_aligned: bool,
    use_16bit: bool,
) -> Cow<'a, [u8]> {
    if bit_depth > 8 && !use_16bit {
        Cow::Owned(high_bit_plane_to8(plane, bit_depth, upper_aligned))
    } else {
        Cow::Borrowed(plane)
    }
}

pub(crate) fn high_bit_plane_to8(plane: &[u8], bit_depth: u8, upper_aligned: bool) -> Vec<u8> {
    let bit_depth = bit_depth.clamp(9, 16);
    let max_code = (1_u32 << u32::from(bit_depth)) - 1;
    let shift = 16 - bit_depth;
    plane
        .as_chunks::<2>()
        .0
        .iter()
        .map(|bytes| {
            let raw = u32::from(u16::from_le_bytes([bytes[0], bytes[1]]));
            let code = if upper_aligned { raw >> shift } else { raw };
            ((code * 255 + max_code / 2) / max_code) as u8
        })
        .collect()
}

/// RGBA8 フレームを PNG として保存する。
pub fn write_png(frame: &RgbaFrame, path: &std::path::Path) -> Result<(), YtbError> {
    let file = std::fs::File::create(path)?;
    let writer = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| YtbError::Render(format!("PNG header を書けません: {e}")))?;
    writer
        .write_image_data(&frame.pixels)
        .map_err(|e| YtbError::Render(format!("PNG データを書けません: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests;
