mod draw;
mod resources;
mod shaders;

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Mutex, OnceLock};

use crate::error::YtbError;

use super::MAX_OVERLAY_SLOTS;
use resources::{
    plane_layout_entry, sampler_layout_entry, uniform_layout_entry, OverlayGpuResource,
    PlaneResourceKey, PlaneResources,
};
use shaders::{OVERLAY_SHADER, SHADER};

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
}
