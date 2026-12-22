use std::num::NonZeroU32;

use crate::error::YtbError;
use crate::model::Yuv420Frame;

use super::super::{overlay_rect_ndc, plane_bytes_for_upload, OverlayQuad, RenderColorOptions};
use super::GpuYuvRenderer;

pub(super) struct OverlayGpuResource {
    width: u32,
    height: u32,
    texture: wgpu::Texture,
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    uploaded_revision: u64,
    last_params: Option<[u32; 8]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct PlaneResourceKey {
    width: u32,
    height: u32,
    texture_format: wgpu::TextureFormat,
    plane_layout: crate::model::Yuv420PlaneLayout,
}

pub(super) struct PlaneResources {
    y_texture: wgpu::Texture,
    u_texture: wgpu::Texture,
    v_texture: Option<wgpu::Texture>,
    uniform_buffer: wgpu::Buffer,
    last_uniform_bytes: Option<[u8; 48]>,
    bind_group: wgpu::BindGroup,
    uploaded_frame_id: Option<u64>,
    pub(super) texture_uploads: u64,
}

impl GpuYuvRenderer {
    pub(super) fn overlay_resources(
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

    pub(super) fn overlay_pipeline_for_format(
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
    pub(super) fn frame_resources(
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

    pub(super) fn pipeline_for_format(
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

pub(super) fn plane_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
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

pub(super) fn sampler_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None::<NonZeroU32>,
    }
}

pub(super) fn uniform_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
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
