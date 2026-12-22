use std::sync::mpsc;

use crate::error::YtbError;
use crate::hdr::RenderTargetFormat;
use crate::model::{RgbaFrame, Yuv420Frame};

use super::super::{aspect_viewport, OverlayQuad, RenderColorOptions, SurfaceDrawResult};
use super::shaders::render_target_format_to_wgpu;
use super::GpuYuvRenderer;

impl GpuYuvRenderer {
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

    pub(in crate::render) fn render_offscreen_raw(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        format: RenderTargetFormat,
    ) -> Result<(u32, u32, Vec<u8>), YtbError> {
        self.render_offscreen_raw_viewport(frame, options, format, frame.width, frame.height, None)
    }

    pub(in crate::render) fn render_offscreen_raw_viewport(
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
    pub(in crate::render) fn render_offscreen_with_overlay_for_test(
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
