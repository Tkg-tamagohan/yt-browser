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
    D3d11ZeroCopyFrame, D3d11ZeroCopyRing, D3d12CrossApiContext, D3d12ZeroCopyRing,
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
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::hdr::RenderTargetFormat;

    static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn rejects_invalid_yuv_frame() {
        let frame = Yuv420Frame::new_planar(0, 0, 8, 1, 1, false, vec![], vec![], vec![]);
        assert!(render_yuv420_offscreen(&frame).is_err());
    }

    #[test]
    fn p8_hw_010_gpu_uniform_carries_effective_bit_depth() {
        let options = RenderColorOptions::default();
        assert_eq!(
            options.uniform_bytes(10, 1.0, Yuv420PlaneLayout::Planar3)[28..32],
            10_u32.to_ne_bytes()
        );
    }

    #[test]
    fn aspect_viewport_adds_letterbox_and_pillarbox() {
        let (x, y, width, height) = aspect_viewport(1920, 1080, 16.0 / 9.0).unwrap();
        assert!((x - 0.0).abs() < 0.5);
        assert!((y - 0.0).abs() < 0.5);
        assert!((width - 1920.0).abs() < 0.5);
        assert!((height - 1080.0).abs() < 0.5);

        let (x, y, width, height) = aspect_viewport(1000, 1000, 16.0 / 9.0).unwrap();
        assert!((x - 0.0).abs() < 0.5);
        assert!(y > 200.0);
        assert!((width - 1000.0).abs() < 0.5);
        assert!((height - 562.5).abs() < 1.0);

        let (x, y, width, height) = aspect_viewport(1600, 900, 4.0 / 3.0).unwrap();
        assert!(x > 199.0);
        assert!((y - 0.0).abs() < 0.5);
        assert!((width - 1200.0).abs() < 1.0);
        assert!((height - 900.0).abs() < 0.5);
    }

    #[test]
    fn renders_primary_red_offscreen() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let frame = Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![81; 4], vec![90], vec![240]);
        let rgba = render_yuv420_offscreen(&frame).unwrap();
        assert_eq!(rgba.width, 2);
        assert_eq!(rgba.height, 2);
        assert!(rgba.pixels[0] > 220, "R={}", rgba.pixels[0]);
        assert!(rgba.pixels[1] < 35, "G={}", rgba.pixels[1]);
        assert!(rgba.pixels[2] < 35, "B={}", rgba.pixels[2]);
        assert_eq!(rgba.pixels[3], 255);
    }

    fn gray_bt601_frame(y_value: u8) -> Yuv420Frame {
        Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![y_value; 4], vec![128], vec![128])
    }

    #[test]
    fn p9c_color_001_bt601_gray_is_achromatic_in_limited_and_full_range() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();

        let limited = renderer
            .render_offscreen_with_options(
                &gray_bt601_frame(126),
                &RenderColorOptions {
                    metadata: VideoColorMetadata {
                        color_space: crate::hdr::YuvColorSpace::Bt601,
                        range: crate::hdr::VideoColorRange::Limited,
                        ..VideoColorMetadata::default()
                    },
                    ..RenderColorOptions::default()
                },
            )
            .unwrap();
        assert_eq!(limited.pixels[0], limited.pixels[1]);
        assert_eq!(limited.pixels[1], limited.pixels[2]);
        assert!((120..=135).contains(&limited.pixels[0]));

        let full = renderer
            .render_offscreen_with_options(
                &gray_bt601_frame(128),
                &RenderColorOptions {
                    metadata: VideoColorMetadata {
                        color_space: crate::hdr::YuvColorSpace::Bt601,
                        range: crate::hdr::VideoColorRange::Full,
                        ..VideoColorMetadata::default()
                    },
                    ..RenderColorOptions::default()
                },
            )
            .unwrap();
        assert_eq!(full.pixels[0], full.pixels[1]);
        assert_eq!(full.pixels[1], full.pixels[2]);
        assert!((126..=130).contains(&full.pixels[0]));
    }

    #[test]
    fn p9c_color_002_srgb_output_correction_darkens_linearized_mid_gray() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let frame = gray_bt601_frame(126);
        let unorm = renderer
            .render_offscreen_with_options(
                &frame,
                &RenderColorOptions {
                    sdr_output_is_srgb: false,
                    ..RenderColorOptions::default()
                },
            )
            .unwrap();
        let srgb = renderer
            .render_offscreen_with_options(
                &frame,
                &RenderColorOptions {
                    sdr_output_is_srgb: true,
                    ..RenderColorOptions::default()
                },
            )
            .unwrap();
        assert!(
            srgb.pixels[0] < unorm.pixels[0] / 2,
            "sRGB 出力面では線形化して渡すため値が下がること: unorm={}, srgb={}",
            unorm.pixels[0],
            srgb.pixels[0]
        );
    }

    #[test]
    fn p9c_viewport_002_offscreen_render_applies_pillarbox_viewport() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let width = 90;
        let height = 160;
        let frame = Yuv420Frame::new_planar(
            width,
            height,
            8,
            1,
            1,
            false,
            vec![235; (width * height) as usize],
            vec![128; (width.div_ceil(2) * height.div_ceil(2)) as usize],
            vec![128; (width.div_ceil(2) * height.div_ceil(2)) as usize],
        );
        let dar = frame.display_aspect_ratio();
        let viewport = aspect_viewport(160, 90, dar);
        let (_, _, pixels) = renderer
            .render_offscreen_raw_viewport(
                &frame,
                &RenderColorOptions::default(),
                RenderTargetFormat::Rgba8Unorm,
                160,
                90,
                viewport,
            )
            .unwrap();
        let pixel = |x, y| {
            let index = (y as usize * 160 + x as usize) * 4;
            [pixels[index], pixels[index + 1], pixels[index + 2]]
        };
        assert_eq!(pixel(20, 45), [0, 0, 0], "左黒帯が黒いこと");
        assert!(
            pixel(80, 45).iter().all(|value| *value > 240),
            "中央に映像が描画されること: {:?}",
            pixel(80, 45)
        );
        assert_eq!(pixel(140, 45), [0, 0, 0], "右黒帯が黒いこと");
    }

    fn half_to_f32(bytes: &[u8]) -> f32 {
        let bits = u16::from_ne_bytes([bytes[0], bytes[1]]);
        let sign = if bits & 0x8000 != 0 { -1.0_f32 } else { 1.0 };
        let exponent = (bits >> 10) & 0x1f;
        let fraction = bits & 0x3ff;
        if exponent == 0 {
            return sign * f32::from(fraction) * 2f32.powi(-24);
        }
        if exponent == 0x1f {
            return if fraction == 0 {
                sign * f32::INFINITY
            } else {
                f32::NAN
            };
        }
        sign * (1.0 + f32::from(fraction) / 1024.0) * 2f32.powi(i32::from(exponent) - 15)
    }

    fn neutral_hdr_frame(y_value: u8) -> Yuv420Frame {
        Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![y_value; 4], vec![128], vec![128])
    }

    fn extended_srgb_options(measured_peak_nits: f64) -> RenderColorOptions {
        RenderColorOptions {
            metadata: VideoColorMetadata {
                color_space: crate::hdr::YuvColorSpace::Bt2020,
                transfer: crate::hdr::HdrTransfer::Pq,
                ..VideoColorMetadata::default()
            },
            hdr_compute_peak: true,
            measured_peak_nits: Some(measured_peak_nits),
            surface_output: Some(HdrSurfaceOutput::ExtendedSrgbLinear),
            ..RenderColorOptions::default()
        }
    }

    #[test]
    fn p7_hdr_007_extended_srgb_linear_uses_absolute_luminance() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let dark_frame = neutral_hdr_frame(49);
        let (_, _, dark) = renderer
            .render_offscreen_raw(
                &dark_frame,
                &extended_srgb_options(1.014_580_497_862_563_4),
                RenderTargetFormat::Rgba16Float,
            )
            .unwrap();
        let dark_red = half_to_f32(&dark[0..2]);
        assert!(
            (0.008..0.012).contains(&dark_red),
            "約 1 nit は scRGB 1.0 ではなく約 0.01 になること: {dark_red}"
        );

        let bright_frame = neutral_hdr_frame(235);
        let (_, _, bright) = renderer
            .render_offscreen_raw(
                &bright_frame,
                &extended_srgb_options(10_000.0),
                RenderTargetFormat::Rgba16Float,
            )
            .unwrap();
        let bright_red = half_to_f32(&bright[0..2]);
        assert!(
            (63.0..=64.0).contains(&bright_red),
            "10000 nit は乗算後に 64 へクランプされること: {bright_red}"
        );
    }

    #[test]
    fn p7_hdr_008_compute_peak_disabled_ignores_measured_peak() {
        let metadata = VideoColorMetadata {
            transfer: crate::hdr::HdrTransfer::Pq,
            ..VideoColorMetadata::default()
        };
        let without_metadata = RenderColorOptions {
            metadata,
            hdr_compute_peak: false,
            measured_peak_nits: Some(50.0),
            ..RenderColorOptions::default()
        };
        assert_eq!(without_metadata.source_peak_nits(), 1000.0);

        let with_metadata = RenderColorOptions {
            metadata: VideoColorMetadata {
                max_cll: Some(700),
                ..metadata
            },
            hdr_compute_peak: false,
            measured_peak_nits: Some(50.0),
            ..RenderColorOptions::default()
        };
        assert_eq!(with_metadata.source_peak_nits(), 700.0);

        let computed = RenderColorOptions {
            metadata,
            hdr_compute_peak: true,
            measured_peak_nits: Some(50.0),
            ..RenderColorOptions::default()
        };
        assert_eq!(computed.source_peak_nits(), 50.0);
    }

    #[test]
    fn p9d_gpu_001_semiplanar_and_planar_frames_render_same_color() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let planar =
            Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![81; 4], vec![90], vec![240]);
        let semi_planar =
            Yuv420Frame::new_semi_planar(2, 2, 8, 1, 1, false, vec![81; 4], vec![90, 240]);
        let options = RenderColorOptions::default();
        let planar_render = renderer
            .render_offscreen_with_options(&planar, &options)
            .unwrap();
        let semi_render = renderer
            .render_offscreen_with_options(&semi_planar, &options)
            .unwrap();
        assert_eq!(planar_render.pixels, semi_render.pixels);
    }

    #[test]
    fn p9d_gpu_002_p010_semiplanar_matches_10bit_planar_conversion() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let y = 0x3c00_u16.to_le_bytes().repeat(4);
        let u = 0x2000_u16.to_le_bytes().to_vec();
        let v = 0x3c00_u16.to_le_bytes().to_vec();
        let planar = Yuv420Frame::new_planar(2, 2, 10, 1, 1, true, y.clone(), u.clone(), v.clone());
        let semi_planar = Yuv420Frame::new_semi_planar(2, 2, 10, 1, 1, true, y, [u, v].concat());
        let options = RenderColorOptions::default();
        let planar_render = renderer
            .render_offscreen_with_options(&planar, &options)
            .unwrap();
        let semi_render = renderer
            .render_offscreen_with_options(&semi_planar, &options)
            .unwrap();
        assert_eq!(planar_render.pixels, semi_render.pixels);
    }

    #[test]
    fn p9d_gpu_003_same_frame_id_skips_duplicate_texture_upload() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let frame = neutral_hdr_frame(128);
        let options = RenderColorOptions::default();
        renderer
            .render_offscreen_with_options(&frame, &options)
            .unwrap();
        renderer
            .render_offscreen_with_options(&frame.clone(), &options)
            .unwrap();
        assert_eq!(renderer.plane_cache_len(), 1);
        assert_eq!(
            renderer.total_texture_uploads(),
            1,
            "同一 frame_id の 2 回目描画ではテクスチャ転送をしないこと"
        );
    }

    #[test]
    fn p9d_gpu_004_high_bit_fallback_supports_16bit_boundary() {
        let input = 65535_u16.to_le_bytes();
        assert_eq!(high_bit_plane_to8(&input, 16, false), vec![255]);
    }

    #[test]
    fn p11_ovl_002_overlay_composition_hdr_203_nits_and_offscreen_isolation() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();

        // 1) SDR 映像上端への 1 パス合成（上帯のみ変化し下帯は変化しない）
        let black_frame = Yuv420Frame::new_planar(
            64,
            64,
            8,
            1,
            1,
            false,
            vec![16; 64 * 64],
            vec![128; 32 * 32],
            vec![128; 32 * 32],
        );
        let mut white_bar = vec![0_u8; 64 * 16 * 4];
        for px in white_bar.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
        let quad = OverlayQuad {
            slot: OverlaySlot::TopBar,
            x: 0,
            y: 0,
            width: 64,
            height: 16,
            rgba: &white_bar,
            revision: 1,
        };
        let sdr_opts = RenderColorOptions::default();
        let (_, _, sdr_with_ovl) = renderer
            .render_offscreen_with_overlay_for_test(
                Some(&black_frame),
                &sdr_opts,
                RenderTargetFormat::Rgba8Unorm,
                64,
                64,
                &[quad],
                0,
            )
            .unwrap();
        // 上帯内 (y = 4, x = 32) は白く合成されていること
        let top_idx = (4 * 64 + 32) * 4;
        assert!(
            sdr_with_ovl[top_idx] >= 250
                && sdr_with_ovl[top_idx + 1] >= 250
                && sdr_with_ovl[top_idx + 2] >= 250,
            "SDR オーバーレイ上帯が白く合成されること: {:?}",
            &sdr_with_ovl[top_idx..top_idx + 4]
        );
        // 上帯外 (y = 40, x = 32) は黒のままであること
        let bot_idx = (40 * 64 + 32) * 4;
        assert!(
            sdr_with_ovl[bot_idx] <= 5
                && sdr_with_ovl[bot_idx + 1] <= 5
                && sdr_with_ovl[bot_idx + 2] <= 5,
            "SDR オーバーレイ下部は背景黒のまま維持されること: {:?}",
            &sdr_with_ovl[bot_idx..bot_idx + 4]
        );

        // 2) video == None (clear_surface) 相当の黒背景上への合成
        let (_, _, clear_with_ovl) = renderer
            .render_offscreen_with_overlay_for_test(
                None,
                &sdr_opts,
                RenderTargetFormat::Rgba8Unorm,
                64,
                64,
                &[quad],
                0,
            )
            .unwrap();
        assert!(
            clear_with_ovl[top_idx] >= 250 && clear_with_ovl[bot_idx] <= 5,
            "video == None クリアパスでも上端オーバーレイが合成されること"
        );

        // 3) HDR PQ (output_kind = 2) での UI 基準白 203 nits 符号化検証
        //    pq_encode(203 / 10000) ≈ 0.5807 -> 10-bit code ≈ 594 (許容誤差 ±6)
        let pq_opts = RenderColorOptions {
            surface_output: Some(HdrSurfaceOutput::Pq),
            ..RenderColorOptions::default()
        };
        let (_, _, pq_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                None,
                &pq_opts,
                RenderTargetFormat::Rgb10a2Unorm,
                64,
                64,
                &[quad],
                HdrSurfaceOutput::Pq.shader_kind(),
            )
            .unwrap();
        let packed = u32::from_le_bytes(pq_pixels[top_idx..top_idx + 4].try_into().unwrap());
        let r10 = packed & 0x3ff;
        let g10 = (packed >> 10) & 0x3ff;
        let b10 = (packed >> 20) & 0x3ff;
        assert!(
            (588..=600).contains(&r10) && (588..=600).contains(&g10) && (588..=600).contains(&b10),
            "HDR PQ の UI 基準白 203 nits は 10bit PQ 約 594 になること: r={r10}, g={g10}, b={b10}"
        );

        // 4) HDR scRGB (output_kind = 4) での UI 基準白 203 nits 符号化検証 (2.03 ± 0.05)
        let scrgb_opts = extended_srgb_options(1000.0);
        let (_, _, scrgb_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                None,
                &scrgb_opts,
                RenderTargetFormat::Rgba16Float,
                64,
                64,
                &[quad],
                HdrSurfaceOutput::ExtendedSrgbLinear.shader_kind(),
            )
            .unwrap();
        let f16_top = (4 * 64 + 32) * 8;
        let sr = half_to_f32(&scrgb_pixels[f16_top..f16_top + 2]);
        let sg = half_to_f32(&scrgb_pixels[f16_top + 2..f16_top + 4]);
        let sb = half_to_f32(&scrgb_pixels[f16_top + 4..f16_top + 6]);
        assert!(
            (1.98..=2.08).contains(&sr)
                && (1.98..=2.08).contains(&sg)
                && (1.98..=2.08).contains(&sb),
            "HDR scRGB の UI 基準白 203 nits は約 2.03 になること: ({sr}, {sg}, {sb})"
        );

        // 4b) HDR HLG (output_kind = 3) での UI 基準白 203 nits 符号化検証
        //     hlg_oetf(203 / 1000) ≈ 0.6969 -> 10-bit code ≈ 713 (許容誤差 ±8)
        let hlg_opts = RenderColorOptions {
            surface_output: Some(HdrSurfaceOutput::Hlg),
            ..RenderColorOptions::default()
        };
        let (_, _, hlg_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                None,
                &hlg_opts,
                RenderTargetFormat::Rgb10a2Unorm,
                64,
                64,
                &[quad],
                HdrSurfaceOutput::Hlg.shader_kind(),
            )
            .unwrap();
        let hlg_packed = u32::from_le_bytes(hlg_pixels[top_idx..top_idx + 4].try_into().unwrap());
        let hr10 = hlg_packed & 0x3ff;
        let hg10 = (hlg_packed >> 10) & 0x3ff;
        let hb10 = (hlg_packed >> 20) & 0x3ff;
        assert!(
            (705..=721).contains(&hr10)
                && (705..=721).contains(&hg10)
                && (705..=721).contains(&hb10),
            "HDR HLG の UI 基準白 203 nits は 10bit HLG 約 713 になること: r={hr10}, g={hg10}, b={hb10}"
        );

        // 4c) 半透明アルファブレンド検証: 白映像上に 50% 黒バーを合成 -> 上帯が中間灰 (~128)、下帯は白 (~255)
        let white_frame = Yuv420Frame::new_planar(
            64,
            64,
            8,
            1,
            1,
            false,
            vec![235; 64 * 64],
            vec![128; 32 * 32],
            vec![128; 32 * 32],
        );
        let mut half_black_bar = vec![0_u8; 64 * 16 * 4];
        for px in half_black_bar.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[0, 0, 0, 128]);
        }
        let half_quad = OverlayQuad {
            slot: OverlaySlot::TopBar,
            x: 0,
            y: 0,
            width: 64,
            height: 16,
            rgba: &half_black_bar,
            revision: 2,
        };
        let (_, _, blended) = renderer
            .render_offscreen_with_overlay_for_test(
                Some(&white_frame),
                &sdr_opts,
                RenderTargetFormat::Rgba8Unorm,
                64,
                64,
                &[half_quad],
                0,
            )
            .unwrap();
        assert!(
            (115..=140).contains(&blended[top_idx])
                && (115..=140).contains(&blended[top_idx + 1])
                && (115..=140).contains(&blended[top_idx + 2]),
            "50% アルファの黒オーバーレイが白背景と中間値へ合成されること: {:?}",
            &blended[top_idx..top_idx + 4]
        );
        assert!(
            blended[bot_idx] >= 245 && blended[bot_idx + 1] >= 245 && blended[bot_idx + 2] >= 245,
            "オーバーレイ下部は白映像のまま維持されること: {:?}",
            &blended[bot_idx..bot_idx + 4]
        );

        // 5) screenshot-to-file が使う render_offscreen へはオーバーレイが一切混入しないこと
        let offscreen = renderer.render_offscreen(&black_frame).unwrap();
        assert!(
            offscreen.pixels[top_idx] <= 5
                && offscreen.pixels[top_idx + 1] <= 5
                && offscreen.pixels[top_idx + 2] <= 5,
            "render_offscreen にオーバーレイが混入しないこと: {:?}",
            &offscreen.pixels[top_idx..top_idx + 4]
        );
    }

    #[test]
    fn multi_quad_overlay_composition_top_and_bottom_sdr_and_hdr_203_nits() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();

        let black_frame = Yuv420Frame::new_planar(
            64,
            64,
            8,
            1,
            1,
            false,
            vec![16; 64 * 64],
            vec![128; 32 * 32],
            vec![128; 32 * 32],
        );
        let mut white_top = vec![0_u8; 64 * 12 * 4];
        for px in white_top.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
        let mut white_bottom = vec![0_u8; 64 * 16 * 4];
        for px in white_bottom.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
        let quads = [
            OverlayQuad {
                slot: OverlaySlot::TopBar,
                x: 0,
                y: 0,
                width: 64,
                height: 12,
                rgba: &white_top,
                revision: 10,
            },
            OverlayQuad {
                slot: OverlaySlot::BottomBar,
                x: 0,
                y: 48,
                width: 64,
                height: 16,
                rgba: &white_bottom,
                revision: 11,
            },
        ];

        let top_idx = (4 * 64 + 32) * 4;
        let mid_idx = (32 * 64 + 32) * 4;
        let bot_idx = (56 * 64 + 32) * 4;

        // 1) SDR: 上帯・下帯のみ白く合成され、中央映像領域は黒のまま
        let sdr_opts = RenderColorOptions::default();
        let (_, _, sdr_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                Some(&black_frame),
                &sdr_opts,
                RenderTargetFormat::Rgba8Unorm,
                64,
                64,
                &quads,
                0,
            )
            .unwrap();
        assert!(sdr_pixels[top_idx] >= 250 && sdr_pixels[top_idx + 1] >= 250);
        assert!(sdr_pixels[mid_idx] <= 5 && sdr_pixels[mid_idx + 1] <= 5);
        assert!(sdr_pixels[bot_idx] >= 250 && sdr_pixels[bot_idx + 1] >= 250);

        // 2) HDR PQ (output_kind = 2): 下帯も 203 nits (10bit PQ 約 594) で合成されること
        let pq_opts = RenderColorOptions {
            surface_output: Some(HdrSurfaceOutput::Pq),
            ..RenderColorOptions::default()
        };
        let (_, _, pq_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                None,
                &pq_opts,
                RenderTargetFormat::Rgb10a2Unorm,
                64,
                64,
                &quads,
                HdrSurfaceOutput::Pq.shader_kind(),
            )
            .unwrap();
        for idx in [top_idx, bot_idx] {
            let packed = u32::from_le_bytes(pq_pixels[idx..idx + 4].try_into().unwrap());
            let r10 = packed & 0x3ff;
            let g10 = (packed >> 10) & 0x3ff;
            let b10 = (packed >> 20) & 0x3ff;
            assert!(
                (588..=600).contains(&r10)
                    && (588..=600).contains(&g10)
                    && (588..=600).contains(&b10),
                "PQ 2クワッド合成で 203 nits になること: r={r10}, g={g10}, b={b10}"
            );
        }
        let mid_packed = u32::from_le_bytes(pq_pixels[mid_idx..mid_idx + 4].try_into().unwrap());
        assert_eq!(mid_packed & 0x3ff, 0);

        // 3) HDR HLG (output_kind = 3): 上下帯とも 203 nits (10bit HLG 約 713)
        let hlg_opts = RenderColorOptions {
            surface_output: Some(HdrSurfaceOutput::Hlg),
            ..RenderColorOptions::default()
        };
        let (_, _, hlg_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                None,
                &hlg_opts,
                RenderTargetFormat::Rgb10a2Unorm,
                64,
                64,
                &quads,
                HdrSurfaceOutput::Hlg.shader_kind(),
            )
            .unwrap();
        for idx in [top_idx, bot_idx] {
            let packed = u32::from_le_bytes(hlg_pixels[idx..idx + 4].try_into().unwrap());
            let r10 = packed & 0x3ff;
            let g10 = (packed >> 10) & 0x3ff;
            let b10 = (packed >> 20) & 0x3ff;
            assert!(
                (705..=721).contains(&r10)
                    && (705..=721).contains(&g10)
                    && (705..=721).contains(&b10),
                "HLG 2クワッド合成で 203 nits になること: r={r10}, g={g10}, b={b10}"
            );
        }

        // 4) HDR scRGB (output_kind = 4): 上下帯とも 2.03 ± 0.05、中央 0.0
        let scrgb_opts = extended_srgb_options(1000.0);
        let (_, _, scrgb_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                None,
                &scrgb_opts,
                RenderTargetFormat::Rgba16Float,
                64,
                64,
                &quads,
                HdrSurfaceOutput::ExtendedSrgbLinear.shader_kind(),
            )
            .unwrap();
        for row in [4_usize, 56_usize] {
            let f16_idx = (row * 64 + 32) * 8;
            let sr = half_to_f32(&scrgb_pixels[f16_idx..f16_idx + 2]);
            let sg = half_to_f32(&scrgb_pixels[f16_idx + 2..f16_idx + 4]);
            let sb = half_to_f32(&scrgb_pixels[f16_idx + 4..f16_idx + 6]);
            assert!(
                (1.98..=2.08).contains(&sr)
                    && (1.98..=2.08).contains(&sg)
                    && (1.98..=2.08).contains(&sb),
                "scRGB 2クワッド合成で 2.03 になること: ({sr}, {sg}, {sb})"
            );
        }
        let f16_mid = (32 * 64 + 32) * 8;
        assert!(half_to_f32(&scrgb_pixels[f16_mid..f16_mid + 2]).abs() < 0.01);

        // 5) screenshot 用 render_offscreen には下帯も含めて混入しない
        let offscreen = renderer.render_offscreen(&black_frame).unwrap();
        assert!(offscreen.pixels[top_idx] <= 5 && offscreen.pixels[bot_idx] <= 5);
    }

    #[test]
    fn p2_ren_001_three_quad_overlay_composition_z_order_sdr_and_hdr_203_nits() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();

        let black_frame = Yuv420Frame::new_planar(
            64,
            64,
            8,
            1,
            1,
            false,
            vec![16; 64 * 64],
            vec![128; 32 * 32],
            vec![128; 32 * 32],
        );
        let mut white_top = vec![0_u8; 64 * 12 * 4];
        for px in white_top.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
        let mut white_bottom = vec![0_u8; 64 * 16 * 4];
        for px in white_bottom.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
        let mut red_popover = vec![0_u8; 32 * 32 * 4];
        for px in red_popover.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 0, 0, 255]);
        }
        let mut white_popover = vec![0_u8; 32 * 32 * 4];
        for px in white_popover.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }

        // Popover (x=20..52, y=20..52) を BottomBar (y=48..64) と意図的に重ね、最前面描画順を検証する
        let sdr_quads = [
            OverlayQuad {
                slot: OverlaySlot::TopBar,
                x: 0,
                y: 0,
                width: 64,
                height: 12,
                rgba: &white_top,
                revision: 20,
            },
            OverlayQuad {
                slot: OverlaySlot::BottomBar,
                x: 0,
                y: 48,
                width: 64,
                height: 16,
                rgba: &white_bottom,
                revision: 21,
            },
            OverlayQuad {
                slot: OverlaySlot::Popover,
                x: 20,
                y: 20,
                width: 32,
                height: 32,
                rgba: &red_popover,
                revision: 22,
            },
        ];

        let top_idx = (4 * 64 + 32) * 4;
        let video_idx = (32 * 64 + 8) * 4;
        let bottom_only_idx = (56 * 64 + 8) * 4;
        let popover_only_idx = (30 * 64 + 36) * 4;
        let overlap_idx = (50 * 64 + 36) * 4;

        // 1) SDR: 3 クワッド同時合成 + Popover 最前面（BottomBar との重複部で赤が勝つ）
        let sdr_opts = RenderColorOptions::default();
        let (_, _, sdr_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                Some(&black_frame),
                &sdr_opts,
                RenderTargetFormat::Rgba8Unorm,
                64,
                64,
                &sdr_quads,
                0,
            )
            .unwrap();
        assert!(sdr_pixels[top_idx] >= 250 && sdr_pixels[top_idx + 1] >= 250);
        assert!(sdr_pixels[video_idx] <= 5 && sdr_pixels[video_idx + 1] <= 5);
        assert!(sdr_pixels[bottom_only_idx] >= 250 && sdr_pixels[bottom_only_idx + 1] >= 250);
        assert!(
            sdr_pixels[popover_only_idx] >= 250
                && sdr_pixels[popover_only_idx + 1] <= 5
                && sdr_pixels[popover_only_idx + 2] <= 5,
            "Popover 単独領域が赤になること: {:?}",
            &sdr_pixels[popover_only_idx..popover_only_idx + 4]
        );
        assert!(
            sdr_pixels[overlap_idx] >= 250
                && sdr_pixels[overlap_idx + 1] <= 5
                && sdr_pixels[overlap_idx + 2] <= 5,
            "BottomBar と重なる領域で Popover が最前面になること: {:?}",
            &sdr_pixels[overlap_idx..overlap_idx + 4]
        );

        let hdr_quads = [
            sdr_quads[0],
            sdr_quads[1],
            OverlayQuad {
                slot: OverlaySlot::Popover,
                x: 20,
                y: 20,
                width: 32,
                height: 32,
                rgba: &white_popover,
                revision: 23,
            },
        ];

        // 2) HDR PQ (output_kind = 2): 3 スロットとも 203 nits (10bit PQ 約 594)
        let pq_opts = RenderColorOptions {
            surface_output: Some(HdrSurfaceOutput::Pq),
            ..RenderColorOptions::default()
        };
        let (_, _, pq_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                None,
                &pq_opts,
                RenderTargetFormat::Rgb10a2Unorm,
                64,
                64,
                &hdr_quads,
                HdrSurfaceOutput::Pq.shader_kind(),
            )
            .unwrap();
        for idx in [top_idx, bottom_only_idx, popover_only_idx] {
            let packed = u32::from_le_bytes(pq_pixels[idx..idx + 4].try_into().unwrap());
            let r10 = packed & 0x3ff;
            let g10 = (packed >> 10) & 0x3ff;
            let b10 = (packed >> 20) & 0x3ff;
            assert!(
                (588..=600).contains(&r10)
                    && (588..=600).contains(&g10)
                    && (588..=600).contains(&b10),
                "PQ 3クワッド合成で 203 nits になること: r={r10}, g={g10}, b={b10}"
            );
        }
        let pq_video = u32::from_le_bytes(pq_pixels[video_idx..video_idx + 4].try_into().unwrap());
        assert_eq!(pq_video & 0x3ff, 0);

        // 3) HDR HLG (output_kind = 3): 3 スロットとも 203 nits (10bit HLG 約 713)
        let hlg_opts = RenderColorOptions {
            surface_output: Some(HdrSurfaceOutput::Hlg),
            ..RenderColorOptions::default()
        };
        let (_, _, hlg_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                None,
                &hlg_opts,
                RenderTargetFormat::Rgb10a2Unorm,
                64,
                64,
                &hdr_quads,
                HdrSurfaceOutput::Hlg.shader_kind(),
            )
            .unwrap();
        for idx in [top_idx, bottom_only_idx, popover_only_idx] {
            let packed = u32::from_le_bytes(hlg_pixels[idx..idx + 4].try_into().unwrap());
            let r10 = packed & 0x3ff;
            let g10 = (packed >> 10) & 0x3ff;
            let b10 = (packed >> 20) & 0x3ff;
            assert!(
                (705..=721).contains(&r10)
                    && (705..=721).contains(&g10)
                    && (705..=721).contains(&b10),
                "HLG 3クワッド合成で 203 nits になること: r={r10}, g={g10}, b={b10}"
            );
        }

        // 4) HDR scRGB (output_kind = 4): 3 スロットとも 2.03 ± 0.05、未覆領域は 0.0
        let scrgb_opts = extended_srgb_options(1000.0);
        let (_, _, scrgb_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                None,
                &scrgb_opts,
                RenderTargetFormat::Rgba16Float,
                64,
                64,
                &hdr_quads,
                HdrSurfaceOutput::ExtendedSrgbLinear.shader_kind(),
            )
            .unwrap();
        for (row, col) in [(4_usize, 32_usize), (56, 8), (30, 36)] {
            let f16_idx = (row * 64 + col) * 8;
            let sr = half_to_f32(&scrgb_pixels[f16_idx..f16_idx + 2]);
            let sg = half_to_f32(&scrgb_pixels[f16_idx + 2..f16_idx + 4]);
            let sb = half_to_f32(&scrgb_pixels[f16_idx + 4..f16_idx + 6]);
            assert!(
                (1.98..=2.08).contains(&sr)
                    && (1.98..=2.08).contains(&sg)
                    && (1.98..=2.08).contains(&sb),
                "scRGB 3クワッド合成で 2.03 になること: ({sr}, {sg}, {sb})"
            );
        }
        let video_f16_idx = (32 * 64 + 8) * 8;
        let vr = half_to_f32(&scrgb_pixels[video_f16_idx..video_f16_idx + 2]);
        assert!(vr.abs() < 0.02, "未覆映像領域が 0.0 であること: {vr}");

        // 5) オフスクリーン隔離: screenshot 用 render_offscreen にもオーバーレイ無し描画にも混入しないこと
        let offscreen = renderer.render_offscreen(&black_frame).unwrap();
        for idx in [top_idx, bottom_only_idx, popover_only_idx] {
            assert!(
                offscreen.pixels[idx] <= 5
                    && offscreen.pixels[idx + 1] <= 5
                    && offscreen.pixels[idx + 2] <= 5,
                "screenshot 用 render_offscreen に 3 クワッドが混入しないこと: {:?}",
                &offscreen.pixels[idx..idx + 4]
            );
        }
        let (_, _, clean_pixels) = renderer
            .render_offscreen_with_overlay_for_test(
                Some(&black_frame),
                &sdr_opts,
                RenderTargetFormat::Rgba8Unorm,
                64,
                64,
                &[],
                0,
            )
            .unwrap();
        for idx in [top_idx, bottom_only_idx, popover_only_idx] {
            assert!(
                clean_pixels[idx] <= 5 && clean_pixels[idx + 1] <= 5 && clean_pixels[idx + 2] <= 5,
                "オーバーレイ無し描画に前フレームの 3 クワッド残留がないこと: {:?}",
                &clean_pixels[idx..idx + 4]
            );
        }
    }

    #[test]
    fn w2a_5_d3d11_color_params_layout_uv_limits_and_uniform_48b_preserved() {
        let options = RenderColorOptions {
            metadata: VideoColorMetadata {
                color_space: crate::hdr::YuvColorSpace::Bt2020,
                range: crate::hdr::VideoColorRange::Limited,
                transfer: crate::hdr::HdrTransfer::Pq,
                ..VideoColorMetadata::default()
            },
            tone_mapping: ToneMapping::Mobius,
            hdr_compute_peak: true,
            measured_peak_nits: Some(100.0),
            ..RenderColorOptions::default()
        };

        // 既存 48 バイト uniform_bytes は完全無変更（Ubuntu CI / wgpu_backend / P8-HW-010 保護）
        let legacy = options.uniform_bytes(10, 1.0, Yuv420PlaneLayout::SemiPlanar2);
        assert_eq!(legacy.len(), 48);
        assert_eq!(legacy[0..4], 2_u32.to_ne_bytes()); // BT.2020
        assert_eq!(legacy[4..8], 1_u32.to_ne_bytes()); // PQ
        assert_eq!(legacy[8..12], 1_u32.to_ne_bytes()); // Mobius
        assert_eq!(legacy[20..24], 100.0_f32.to_ne_bytes());
        assert_eq!(legacy[28..32], 10_u32.to_ne_bytes());

        // D3D11 専用 cbuffer（128 バイト、16 バイトアライン）は D3D11VA 実テクスチャ寸法基準で UV 上限を事前計算する
        let uv_max_x = 1.0_f32;
        let uv_max_y = 1080.0_f32 / 1088.0_f32;
        let params = options.d3d11_color_params(
            10,
            1.0,
            Yuv420PlaneLayout::SemiPlanar2,
            uv_max_x,
            uv_max_y,
            1920,
            1088,
        );
        let bytes = options.d3d11_color_params_bytes(
            10,
            1.0,
            Yuv420PlaneLayout::SemiPlanar2,
            uv_max_x,
            uv_max_y,
            1920,
            1088,
        );
        assert_eq!(bytes.len(), D3D11_COLOR_PARAMS_SIZE);
        assert_eq!(params.uv_bounds[2], 1.0);
        assert!(
            (params.uv_bounds[3] - ((f64::from(uv_max_y) - 0.5 / 1088.0) as f32)).abs() < 1e-6,
            "y_uv_limit_y はパディング込 1088 基準で 0.5 テクセル内側にクランプされること"
        );
        assert!(
            (params.uv_chroma_and_hdr[1] - ((f64::from(uv_max_y) - 1.0 / 1088.0) as f32)).abs()
                < 1e-6,
            "c_uv_limit_y はパディング込 1088 基準で 1.0 テクセル内側にクランプされること"
        );
        // normalized_peak <= 1.000001 の Mobius は恒等バイパスしきい値が設定されること
        assert!(params.tm0[3] > 1e20);

        // 全 9 方式で複数ピーク（50/100/1000/4000/10000 nits）の事前計算定数がすべて有限値であること
        for tm in ToneMapping::ALL {
            for peak in [50.0, 100.0, 1000.0, 4000.0, 10000.0] {
                let opt = RenderColorOptions {
                    tone_mapping: tm,
                    measured_peak_nits: Some(peak),
                    ..options
                };
                let p = opt.d3d11_color_params(
                    10,
                    1.0,
                    Yuv420PlaneLayout::Planar3,
                    1.0,
                    1.0,
                    1920,
                    1080,
                );
                for v in p
                    .yuv_quant
                    .into_iter()
                    .chain(p.yuv_matrix)
                    .chain(p.uv_bounds)
                    .chain(p.uv_chroma_and_hdr)
                    .chain(p.tm0)
                    .chain(p.tm1)
                    .chain(p.tm2)
                {
                    assert!(
                        v.is_finite(),
                        "tm={tm:?} peak={peak} に非有限定数が含まれています: {p:?}"
                    );
                }
            }
        }
    }
}
