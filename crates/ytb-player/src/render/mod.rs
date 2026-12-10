use std::borrow::Cow;

use crate::error::YtbError;
use crate::hdr::{HdrSurfaceOutput, ToneMapping, VideoColorMetadata};
use crate::model::{RgbaFrame, Yuv420Frame, Yuv420PlaneLayout};

#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
pub use d3d11::{
    D3d11SharedDeviceContext, D3d11WindowSurface, D3d11ZeroCopyFrame, D3d11ZeroCopyRing,
    DirectArraySrvs, GpuYuvRenderer, ReentrantDeviceLock,
};

#[cfg(not(windows))]
mod wgpu_backend;
#[cfg(not(windows))]
pub use wgpu_backend::GpuYuvRenderer;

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

    pub(crate) fn uniform_bytes(
        &self,
        bit_depth: u8,
        sample_scale: f32,
        plane_layout: Yuv420PlaneLayout,
    ) -> [u8; 48] {
        self.uniform_bytes_with_uv_max(bit_depth, sample_scale, plane_layout, 1.0, 1.0)
    }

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
            self.surface_output.map_or_else(
                || u32::from(self.sdr_output_is_srgb),
                HdrSurfaceOutput::shader_kind,
            ),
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
}

/// surface への描画結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceDrawResult {
    Presented,
    Skipped,
    Outdated,
    Lost,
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
        let frame = Yuv420Frame::new_planar(
            2,
            2,
            8,
            1,
            1,
            false,
            vec![81; 4],
            vec![90],
            vec![240],
        );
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
}
