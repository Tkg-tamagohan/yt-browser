//! Windows ネイティブ D3D11 直接描画バックエンド。
//! `wgpu` / D3D12 / Vulkan を一切ロードせず、単一の `ID3D11Device` とビルド時コンパイル済み
//! DXBC シェーダで YUV420→RGB 色変換・HDR トーンマッピング 9 方式・DXGI Flip-Model 提示を行う。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, DXGI_STATUS_OCCLUDED, HANDLE, HWND, LUID, S_OK};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
    D3D_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Buffer, ID3D11ComputeShader, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
    D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_MAP_WRITE_DISCARD, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_USAGE_STAGING, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_TYPE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory2, IDXGIOutput6, IDXGISwapChain3,
    DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Threading::WaitForSingleObjectEx;

use super::{aspect_viewport, RenderColorOptions, SurfaceDrawResult};
use crate::error::YtbError;
use crate::hdr::{
    RenderTargetFormat, SurfaceCapabilitiesInfo, SurfaceColorSpaceKind, SurfaceFormatCapability,
};
use crate::model::{RgbaFrame, Yuv420Frame, Yuv420PlaneLayout};

const YUV_VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/yuv_vs.cso"));
const YUV_PS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/yuv_ps.cso"));
const YUV_PS_ARRAY_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/yuv_ps_array.cso"));
const HDR_PEAK_CS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hdr_peak_cs.cso"));
const HDR_PEAK_ARRAY_CS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/hdr_peak_array_cs.cso"));

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PlaneResourceKey {
    width: u32,
    height: u32,
    is_16bit: bool,
    plane_layout: Yuv420PlaneLayout,
}

struct PlaneResources {
    y_texture: ID3D11Texture2D,
    y_srv: ID3D11ShaderResourceView,
    u_texture: ID3D11Texture2D,
    u_srv: ID3D11ShaderResourceView,
    v_texture: Option<ID3D11Texture2D>,
    v_srv: Option<ID3D11ShaderResourceView>,
    uploaded_frame_id: Option<u64>,
    texture_uploads: u64,
}

/// D3D11 単一デバイス上でオフスクリーン描画と DXGI Flip-Model 窓描画を担う描画器。
/// すべての `ID3D11DeviceContext` 操作は `device_lock` で直列化し、
/// Step 3 の FFmpeg D3D11VA ゼロコピー共有デバイスと同一ロックを共用する。
pub struct GpuYuvRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    device_lock: Arc<Mutex<()>>,
    adapter_luid: LUID,
    is_warp: bool,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    #[allow(dead_code)]
    ps_array: ID3D11PixelShader,
    #[allow(dead_code)]
    cs_peak: ID3D11ComputeShader,
    #[allow(dead_code)]
    cs_peak_array: ID3D11ComputeShader,
    sampler: ID3D11SamplerState,
    color_cb: ID3D11Buffer,
    #[allow(dead_code)]
    array_cb: ID3D11Buffer,
    last_uniform_bytes: Mutex<Option<[u8; 48]>>,
    plane_resources: Mutex<HashMap<PlaneResourceKey, PlaneResources>>,
}

// SAFETY: D3D11 は `ID3D10Multithread::SetMultithreadProtected(TRUE)` を有効化したうえで、
// すべての `ID3D11DeviceContext` 操作を `device_lock` で保護しているためスレッド間共有できる。
unsafe impl Send for GpuYuvRenderer {}
unsafe impl Sync for GpuYuvRenderer {}

/// DXGI Flip-Model (`FLIP_DISCARD` + `FRAME_LATENCY_WAITABLE_OBJECT`) 窓サーフェス。
pub struct D3d11WindowSurface {
    swap_chain: IDXGISwapChain3,
    waitable_object: HANDLE,
    rtv: Option<ID3D11RenderTargetView>,
    width: u32,
    height: u32,
    format: RenderTargetFormat,
    color_space: SurfaceColorSpaceKind,
    capabilities: SurfaceCapabilitiesInfo,
}

// SAFETY: `D3d11WindowSurface` は winit 窓スレッドからのみ操作される。
unsafe impl Send for D3d11WindowSurface {}

impl Drop for D3d11WindowSurface {
    fn drop(&mut self) {
        self.rtv = None;
        if !self.waitable_object.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.waitable_object);
            }
            self.waitable_object = HANDLE::default();
        }
    }
}

impl D3d11WindowSurface {
    pub fn capabilities(&self) -> &SurfaceCapabilitiesInfo {
        &self.capabilities
    }

    pub fn format(&self) -> RenderTargetFormat {
        self.format
    }

    pub fn color_space(&self) -> SurfaceColorSpaceKind {
        self.color_space
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn resize(
        &mut self,
        renderer: &GpuYuvRenderer,
        width: u32,
        height: u32,
    ) -> Result<(), YtbError> {
        let width = width.max(1);
        let height = height.max(1);
        if self.width == width && self.height == height && self.rtv.is_some() {
            return Ok(());
        }
        self.reconfigure(renderer, width, height, self.format, self.color_space)
    }

    pub fn reconfigure(
        &mut self,
        renderer: &GpuYuvRenderer,
        width: u32,
        height: u32,
        format: RenderTargetFormat,
        color_space: SurfaceColorSpaceKind,
    ) -> Result<(), YtbError> {
        let width = width.max(1);
        let height = height.max(1);
        let _guard = renderer
            .device_lock
            .lock()
            .expect("d3d11 device lock poisoned");
        self.rtv = None;
        unsafe {
            renderer.context.OMSetRenderTargets(None, None);
            renderer.context.Flush();
            self.swap_chain
                .ResizeBuffers(
                    2,
                    width,
                    height,
                    render_target_format_to_dxgi(format),
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(
                        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0,
                    ),
                )
                .map_err(|e| YtbError::Render(format!("DXGI ResizeBuffers 失敗: {e}")))?;
            let dxgi_cs = surface_color_space_to_dxgi(color_space);
            let _ = self.swap_chain.SetColorSpace1(dxgi_cs);
            let rtv = create_back_buffer_rtv(&renderer.device, &self.swap_chain)?;
            self.rtv = Some(rtv);
        }
        self.width = width;
        self.height = height;
        self.format = format;
        self.color_space = color_space;
        Ok(())
    }
}

impl GpuYuvRenderer {
    /// ヘッドレス描画器を作成する（非ソフトウェア GPU 優先、無ければ WARP へフォールバック）。
    pub fn new_headless() -> Result<Self, YtbError> {
        let factory: IDXGIFactory2 = unsafe { CreateDXGIFactory1() }
            .map_err(|e| YtbError::Render(format!("CreateDXGIFactory1 失敗: {e}")))?;
        let selected = pick_hardware_adapter(&factory);
        Self::from_optional_adapter(selected)
    }

    /// 窓 `HWND` の表示モニタに一致する物理 GPU 上で D3D11 デバイスと DXGI Flip-Model サーフェスを構築する。
    pub fn new_for_hwnd(
        hwnd: isize,
        width: u32,
        height: u32,
    ) -> Result<(Self, D3d11WindowSurface), YtbError> {
        let hwnd = HWND(hwnd as *mut std::ffi::c_void);
        let factory: IDXGIFactory2 = unsafe { CreateDXGIFactory1() }
            .map_err(|e| YtbError::Render(format!("CreateDXGIFactory1 失敗: {e}")))?;
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let selected =
            pick_adapter_for_monitor(&factory, monitor).or_else(|| pick_hardware_adapter(&factory));
        let renderer = Self::from_optional_adapter(selected)?;

        let width = width.max(1);
        let height = height.max(1);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
        };
        let swap_chain1 = unsafe {
            factory.CreateSwapChainForHwnd(&renderer.device, hwnd, &desc, None, None)
        }
        .map_err(|e| YtbError::Render(format!("CreateSwapChainForHwnd 失敗: {e}")))?;
        unsafe {
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        }
        let swap_chain: IDXGISwapChain3 = swap_chain1
            .cast()
            .map_err(|e| YtbError::Render(format!("IDXGISwapChain3 取得失敗: {e}")))?;
        unsafe {
            let _ = swap_chain.SetMaximumFrameLatency(1);
        }
        let waitable_object = unsafe { swap_chain.GetFrameLatencyWaitableObject() };
        let rtv = unsafe { create_back_buffer_rtv(&renderer.device, &swap_chain)? };
        let capabilities = probe_surface_capabilities(&swap_chain);

        let surface = D3d11WindowSurface {
            swap_chain,
            waitable_object,
            rtv: Some(rtv),
            width,
            height,
            format: RenderTargetFormat::Bgra8Unorm,
            color_space: SurfaceColorSpaceKind::Srgb,
            capabilities,
        };
        Ok((renderer, surface))
    }

    fn from_optional_adapter(adapter: Option<IDXGIAdapter1>) -> Result<Self, YtbError> {
        let (device, context, adapter_luid, is_warp) = create_d3d11_device(adapter)?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let mut vs = None;
        unsafe { device.CreateVertexShader(YUV_VS_DXBC, None, Some(&mut vs)) }
            .map_err(|e| YtbError::Render(format!("CreateVertexShader 失敗: {e}")))?;
        let vs = vs.ok_or_else(|| YtbError::Render("VertexShader が null です".into()))?;

        let mut ps = None;
        unsafe { device.CreatePixelShader(YUV_PS_DXBC, None, Some(&mut ps)) }
            .map_err(|e| YtbError::Render(format!("CreatePixelShader 失敗: {e}")))?;
        let ps = ps.ok_or_else(|| YtbError::Render("PixelShader が null です".into()))?;

        let mut ps_array = None;
        unsafe { device.CreatePixelShader(YUV_PS_ARRAY_DXBC, None, Some(&mut ps_array)) }
            .map_err(|e| YtbError::Render(format!("CreatePixelShader(array) 失敗: {e}")))?;
        let ps_array =
            ps_array.ok_or_else(|| YtbError::Render("PixelShader(array) が null です".into()))?;

        let mut cs_peak = None;
        unsafe { device.CreateComputeShader(HDR_PEAK_CS_DXBC, None, Some(&mut cs_peak)) }
            .map_err(|e| YtbError::Render(format!("CreateComputeShader(peak) 失敗: {e}")))?;
        let cs_peak =
            cs_peak.ok_or_else(|| YtbError::Render("ComputeShader(peak) が null です".into()))?;

        let mut cs_peak_array = None;
        unsafe {
            device.CreateComputeShader(HDR_PEAK_ARRAY_CS_DXBC, None, Some(&mut cs_peak_array))
        }
        .map_err(|e| YtbError::Render(format!("CreateComputeShader(peak_array) 失敗: {e}")))?;
        let cs_peak_array = cs_peak_array
            .ok_or_else(|| YtbError::Render("ComputeShader(peak_array) が null です".into()))?;

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut sampler = None;
        unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler)) }
            .map_err(|e| YtbError::Render(format!("CreateSamplerState 失敗: {e}")))?;
        let sampler = sampler.ok_or_else(|| YtbError::Render("SamplerState が null です".into()))?;

        let color_cb = create_dynamic_cbuffer(&device, 48)?;
        let array_cb = create_dynamic_cbuffer(&device, 16)?;

        Ok(Self {
            device,
            context,
            device_lock: Arc::new(Mutex::new(())),
            adapter_luid,
            is_warp,
            vs,
            ps,
            ps_array,
            cs_peak,
            cs_peak_array,
            sampler,
            color_cb,
            array_cb,
            last_uniform_bytes: Mutex::new(None),
            plane_resources: Mutex::new(HashMap::new()),
        })
    }

    #[allow(dead_code)]
    pub(crate) fn d3d11_device(&self) -> &ID3D11Device {
        &self.device
    }

    #[allow(dead_code)]
    pub(crate) fn d3d11_context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    #[allow(dead_code)]
    pub(crate) fn device_lock(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.device_lock)
    }

    #[allow(dead_code)]
    pub(crate) fn adapter_luid(&self) -> LUID {
        self.adapter_luid
    }

    #[allow(dead_code)]
    pub(crate) fn is_warp(&self) -> bool {
        self.is_warp
    }

    #[cfg(test)]
    pub(super) fn plane_cache_len(&self) -> usize {
        self.plane_resources
            .lock()
            .expect("plane resource cache poisoned")
            .len()
    }

    #[cfg(test)]
    pub(super) fn total_texture_uploads(&self) -> u64 {
        self.plane_resources
            .lock()
            .expect("plane resource cache poisoned")
            .values()
            .map(|entry| entry.texture_uploads)
            .sum()
    }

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

    pub(super) fn render_offscreen_raw(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        format: RenderTargetFormat,
    ) -> Result<(u32, u32, Vec<u8>), YtbError> {
        self.render_offscreen_raw_viewport(frame, options, format, frame.width, frame.height, None)
    }

    pub(super) fn render_offscreen_raw_viewport(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        format: RenderTargetFormat,
        output_width: u32,
        output_height: u32,
        viewport: Option<(f32, f32, f32, f32)>,
    ) -> Result<(u32, u32, Vec<u8>), YtbError> {
        frame.validate()?;
        let (dxgi_format, bytes_per_pixel) = match format {
            RenderTargetFormat::Rgba8Unorm => (DXGI_FORMAT_R8G8B8A8_UNORM, 4_usize),
            RenderTargetFormat::Rgba16Float => (DXGI_FORMAT_R16G16B16A16_FLOAT, 8_usize),
            other => {
                return Err(YtbError::InvalidInput(format!(
                    "offscreen readback は {other:?} に対応しません"
                )))
            }
        };
        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: output_width,
            Height: output_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: dxgi_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut rt_tex = None;
        unsafe { self.device.CreateTexture2D(&rt_desc, None, Some(&mut rt_tex)) }
            .map_err(|e| YtbError::Render(format!("offscreen RT 作成失敗: {e}")))?;
        let rt_tex = rt_tex.ok_or_else(|| YtbError::Render("offscreen RT が null です".into()))?;
        let mut rtv = None;
        unsafe { self.device.CreateRenderTargetView(&rt_tex, None, Some(&mut rtv)) }
            .map_err(|e| YtbError::Render(format!("offscreen RTV 作成失敗: {e}")))?;
        let rtv = rtv.ok_or_else(|| YtbError::Render("offscreen RTV が null です".into()))?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..rt_desc
        };
        let mut staging_tex = None;
        unsafe {
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
        }
        .map_err(|e| YtbError::Render(format!("staging テクスチャ作成失敗: {e}")))?;
        let staging_tex =
            staging_tex.ok_or_else(|| YtbError::Render("staging テクスチャが null です".into()))?;

        let _guard = self.device_lock.lock().expect("d3d11 device lock poisoned");
        self.draw_frame_locked(frame, options, &rtv, output_width, output_height, viewport)?;
        unsafe {
            self.context.CopyResource(&staging_tex, &rt_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| YtbError::Render(format!("staging Map 失敗: {e}")))?;
            let row_bytes = output_width as usize * bytes_per_pixel;
            let row_pitch = mapped.RowPitch as usize;
            let mut pixels = vec![0_u8; row_bytes * output_height as usize];
            let src_ptr = mapped.pData as *const u8;
            for row in 0..output_height as usize {
                let src_row = std::slice::from_raw_parts(src_ptr.add(row * row_pitch), row_bytes);
                pixels[row * row_bytes..(row + 1) * row_bytes].copy_from_slice(src_row);
            }
            self.context.Unmap(&staging_tex, 0);
            Ok((output_width, output_height, pixels))
        }
    }

    /// 窓サーフェスを黒でクリアして 1 フレーム提示する。
    pub fn clear_surface(&self, surface: &D3d11WindowSurface) -> SurfaceDrawResult {
        if !surface.waitable_object.is_invalid() {
            unsafe {
                WaitForSingleObjectEx(surface.waitable_object, 100, false);
            }
        }
        let Some(rtv) = surface.rtv.as_ref() else {
            return SurfaceDrawResult::Outdated;
        };
        {
            let _guard = self.device_lock.lock().expect("d3d11 device lock poisoned");
            unsafe {
                self.context.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
        }
        present_swap_chain(&surface.swap_chain)
    }

    /// 窓サーフェスへ YUV420 フレームを描画して提示する。
    /// 排他ロックは GPU コマンド投入区間のみ保持し、DXGI 待機と `Present` 前に必ず解放する。
    pub fn render_to_surface_with_options(
        &self,
        surface: &D3d11WindowSurface,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
    ) -> SurfaceDrawResult {
        if let Err(error) = frame.validate() {
            return SurfaceDrawResult::Failed(error.to_string());
        }
        if !surface.waitable_object.is_invalid() {
            unsafe {
                WaitForSingleObjectEx(surface.waitable_object, 100, false);
            }
        }
        let Some(rtv) = surface.rtv.as_ref() else {
            return SurfaceDrawResult::Outdated;
        };
        let viewport = aspect_viewport(
            surface.width,
            surface.height,
            frame.display_aspect_ratio(),
        );
        let draw_result = {
            let _guard = self.device_lock.lock().expect("d3d11 device lock poisoned");
            self.draw_frame_locked(
                frame,
                options,
                rtv,
                surface.width,
                surface.height,
                viewport,
            )
        };
        if let Err(error) = draw_result {
            return SurfaceDrawResult::Failed(error.to_string());
        }
        present_swap_chain(&surface.swap_chain)
    }

    fn draw_frame_locked(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        rtv: &ID3D11RenderTargetView,
        target_width: u32,
        target_height: u32,
        viewport: Option<(f32, f32, f32, f32)>,
    ) -> Result<(), YtbError> {
        let uniform = options.uniform_bytes(
            frame.bit_depth,
            frame.sample_scale(),
            frame.plane_layout,
        );
        self.update_color_cb_if_changed_locked(uniform)?;

        let (y_srv, u_srv, v_srv) = self.upload_cpu_planes_locked(frame)?;
        let vp = match viewport {
            Some((x, y, w, h)) => D3D11_VIEWPORT {
                TopLeftX: x,
                TopLeftY: y,
                Width: w,
                Height: h,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            },
            None => D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: target_width as f32,
                Height: target_height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            },
        };
        unsafe {
            self.context.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            self.context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.context.RSSetViewports(Some(&[vp]));
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.IASetInputLayout(None);
            self.context.VSSetShader(&self.vs, None);
            self.context.PSSetShader(&self.ps, None);
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(self.color_cb.clone())]));
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context
                .PSSetShaderResources(0, Some(&[Some(y_srv), Some(u_srv), v_srv]));
            self.context.Draw(3, 0);
            self.context
                .PSSetShaderResources(0, Some(&[None, None, None]));
            self.context.OMSetRenderTargets(None, None);
        }
        Ok(())
    }

    fn update_color_cb_if_changed_locked(&self, uniform: [u8; 48]) -> Result<(), YtbError> {
        let mut last = self
            .last_uniform_bytes
            .lock()
            .expect("d3d11 uniform cache poisoned");
        if *last == Some(uniform) {
            return Ok(());
        }
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.color_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .map_err(|e| YtbError::Render(format!("ColorParams Map 失敗: {e}")))?;
            std::ptr::copy_nonoverlapping(uniform.as_ptr(), mapped.pData as *mut u8, 48);
            self.context.Unmap(&self.color_cb, 0);
        }
        *last = Some(uniform);
        Ok(())
    }

    fn upload_cpu_planes_locked(
        &self,
        frame: &Yuv420Frame,
    ) -> Result<
        (
            ID3D11ShaderResourceView,
            ID3D11ShaderResourceView,
            Option<ID3D11ShaderResourceView>,
        ),
        YtbError,
    > {
        let is_16bit = frame.bit_depth > 8;
        let key = PlaneResourceKey {
            width: frame.width,
            height: frame.height,
            is_16bit,
            plane_layout: frame.plane_layout,
        };
        let mut cache = self
            .plane_resources
            .lock()
            .expect("plane resource cache poisoned");
        if !cache.contains_key(&key) {
            // 解像度切替時に古いキャッシュを滞留させないよう 4 エントリ上限とする。
            if cache.len() >= 4 {
                cache.clear();
            }
            let y_fmt = if is_16bit {
                DXGI_FORMAT_R16_UNORM
            } else {
                DXGI_FORMAT_R8_UNORM
            };
            let chroma_w = frame.chroma_width();
            let chroma_h = frame.chroma_height();
            let (y_texture, y_srv) =
                create_dynamic_plane_texture(&self.device, frame.width, frame.height, y_fmt)?;
            let (u_texture, u_srv, v_texture, v_srv) = match frame.plane_layout {
                Yuv420PlaneLayout::Planar3 => {
                    let (u_tex, u_srv) =
                        create_dynamic_plane_texture(&self.device, chroma_w, chroma_h, y_fmt)?;
                    let (v_tex, v_srv) =
                        create_dynamic_plane_texture(&self.device, chroma_w, chroma_h, y_fmt)?;
                    (u_tex, u_srv, Some(v_tex), Some(v_srv))
                }
                Yuv420PlaneLayout::SemiPlanar2 => {
                    let uv_fmt = if is_16bit {
                        DXGI_FORMAT_R16G16_UNORM
                    } else {
                        DXGI_FORMAT_R8G8_UNORM
                    };
                    let (uv_tex, uv_srv) =
                        create_dynamic_plane_texture(&self.device, chroma_w, chroma_h, uv_fmt)?;
                    (uv_tex, uv_srv, None, None)
                }
            };
            cache.insert(
                key,
                PlaneResources {
                    y_texture,
                    y_srv,
                    u_texture,
                    u_srv,
                    v_texture,
                    v_srv,
                    uploaded_frame_id: None,
                    texture_uploads: 0,
                },
            );
        }
        let entry = cache
            .get_mut(&key)
            .expect("plane resource entry must exist");
        if entry.uploaded_frame_id != Some(frame.frame_id) {
            let bps = usize::from(frame.bytes_per_sample());
            let y_row_bytes = frame.width as usize * bps;
            upload_dynamic_texture(
                &self.context,
                &entry.y_texture,
                &frame.y,
                y_row_bytes,
                frame.height as usize,
            )?;
            let chroma_w = frame.chroma_width() as usize;
            let chroma_h = frame.chroma_height() as usize;
            match frame.plane_layout {
                Yuv420PlaneLayout::Planar3 => {
                    let c_row_bytes = chroma_w * bps;
                    upload_dynamic_texture(
                        &self.context,
                        &entry.u_texture,
                        &frame.u,
                        c_row_bytes,
                        chroma_h,
                    )?;
                    if let Some(v_tex) = entry.v_texture.as_ref() {
                        upload_dynamic_texture(
                            &self.context,
                            v_tex,
                            &frame.v,
                            c_row_bytes,
                            chroma_h,
                        )?;
                    }
                }
                Yuv420PlaneLayout::SemiPlanar2 => {
                    let uv_row_bytes = chroma_w * bps * 2;
                    upload_dynamic_texture(
                        &self.context,
                        &entry.u_texture,
                        &frame.uv,
                        uv_row_bytes,
                        chroma_h,
                    )?;
                }
            }
            entry.uploaded_frame_id = Some(frame.frame_id);
            entry.texture_uploads += 1;
        }
        Ok((
            entry.y_srv.clone(),
            entry.u_srv.clone(),
            entry.v_srv.clone(),
        ))
    }
}

fn pick_adapter_for_monitor(
    factory: &IDXGIFactory2,
    target_monitor: HMONITOR,
) -> Option<IDXGIAdapter1> {
    if target_monitor.0.is_null() {
        return None;
    }
    let mut index = 0_u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        index += 1;
        let mut out_index = 0_u32;
        while let Ok(output) = unsafe { adapter.EnumOutputs(out_index) } {
            out_index += 1;
            if let Ok(desc) = unsafe { output.GetDesc() } {
                if desc.Monitor == target_monitor {
                    return Some(adapter);
                }
            }
        }
    }
    None
}

fn pick_hardware_adapter(factory: &IDXGIFactory2) -> Option<IDXGIAdapter1> {
    let mut index = 0_u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        index += 1;
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) == 0 {
                return Some(adapter);
            }
        }
    }
    None
}

fn create_d3d11_device(
    adapter: Option<IDXGIAdapter1>,
) -> Result<(ID3D11Device, ID3D11DeviceContext, LUID, bool), YtbError> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let flags_with_video =
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

    if let Some(adapter) = adapter {
        let luid = unsafe { adapter.GetDesc1() }
            .map(|desc| desc.AdapterLuid)
            .unwrap_or_default();
        for flags in [flags_with_video, D3D11_CREATE_DEVICE_BGRA_SUPPORT] {
            if let Ok((dev, ctx)) =
                try_create_device(Some(&adapter), D3D_DRIVER_TYPE_UNKNOWN, flags, &feature_levels)
            {
                return Ok((dev, ctx, luid, false));
            }
        }
    }

    // 既定ハードウェア → WARP ヘッドレスフォールバック（Windows CI 対応）
    for (driver_type, is_warp, flags) in [
        (D3D_DRIVER_TYPE_HARDWARE, false, flags_with_video),
        (
            D3D_DRIVER_TYPE_HARDWARE,
            false,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        ),
        (D3D_DRIVER_TYPE_WARP, true, D3D11_CREATE_DEVICE_BGRA_SUPPORT),
    ] {
        if let Ok((dev, ctx)) = try_create_device(None, driver_type, flags, &feature_levels) {
            return Ok((dev, ctx, LUID::default(), is_warp));
        }
    }
    Err(YtbError::Render(
        "D3D11 デバイス（Hardware / WARP とも）を作成できません".into(),
    ))
}

fn try_create_device(
    adapter: Option<&IDXGIAdapter1>,
    driver_type: windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE,
    flags: D3D11_CREATE_DEVICE_FLAG,
    feature_levels: &[D3D_FEATURE_LEVEL],
) -> Result<(ID3D11Device, ID3D11DeviceContext), windows::core::Error> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter.map(|a| a as &windows::Win32::Graphics::Dxgi::IDXGIAdapter),
            driver_type,
            windows::Win32::Foundation::HMODULE::default(),
            flags,
            Some(feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let device = device.ok_or_else(windows::core::Error::from_win32)?;
    let context = context.ok_or_else(windows::core::Error::from_win32)?;
    Ok((device, context))
}

unsafe fn create_back_buffer_rtv(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain3,
) -> Result<ID3D11RenderTargetView, YtbError> {
    let back_buffer: ID3D11Texture2D = swap_chain
        .GetBuffer(0)
        .map_err(|e| YtbError::Render(format!("SwapChain GetBuffer(0) 失敗: {e}")))?;
    let mut rtv = None;
    device
        .CreateRenderTargetView(&back_buffer, None, Some(&mut rtv))
        .map_err(|e| YtbError::Render(format!("BackBuffer RTV 作成失敗: {e}")))?;
    rtv.ok_or_else(|| YtbError::Render("BackBuffer RTV が null です".into()))
}

fn probe_surface_capabilities(swap_chain: &IDXGISwapChain3) -> SurfaceCapabilitiesInfo {
    let mut format_capabilities = vec![SurfaceFormatCapability {
        format: RenderTargetFormat::Bgra8Unorm,
        color_spaces: vec![SurfaceColorSpaceKind::Srgb],
    }];

    let output_is_hdr = unsafe { swap_chain.GetContainingOutput() }
        .ok()
        .and_then(|output| output.cast::<IDXGIOutput6>().ok())
        .and_then(|output6| unsafe { output6.GetDesc1() }.ok())
        .is_some_and(|desc| desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);

    if output_is_hdr {
        let supports = |cs: DXGI_COLOR_SPACE_TYPE| -> bool {
            unsafe { swap_chain.CheckColorSpaceSupport(cs) }
                .map(|flags| {
                    (flags & (DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32)) != 0
                })
                .unwrap_or(false)
        };
        if supports(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) {
            format_capabilities.push(SurfaceFormatCapability {
                format: RenderTargetFormat::Rgb10a2Unorm,
                color_spaces: vec![
                    SurfaceColorSpaceKind::Srgb,
                    SurfaceColorSpaceKind::Bt2100Pq,
                ],
            });
        }
        if supports(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709) {
            format_capabilities.push(SurfaceFormatCapability {
                format: RenderTargetFormat::Rgba16Float,
                color_spaces: vec![SurfaceColorSpaceKind::ExtendedSrgbLinear],
            });
        }
    }

    SurfaceCapabilitiesInfo {
        format_capabilities,
    }
}

fn present_swap_chain(swap_chain: &IDXGISwapChain3) -> SurfaceDrawResult {
    let hr = unsafe { swap_chain.Present(1, DXGI_PRESENT(0)) };
    if hr == S_OK {
        SurfaceDrawResult::Presented
    } else if hr == DXGI_STATUS_OCCLUDED {
        SurfaceDrawResult::Skipped
    } else if hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET {
        SurfaceDrawResult::Lost
    } else {
        SurfaceDrawResult::Failed(format!("DXGI Present 失敗: HRESULT=0x{:08X}", hr.0 as u32))
    }
}

fn create_dynamic_cbuffer(device: &ID3D11Device, byte_width: u32) -> Result<ID3D11Buffer, YtbError> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: byte_width,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }
        .map_err(|e| YtbError::Render(format!("ConstantBuffer 作成失敗: {e}")))?;
    buffer.ok_or_else(|| YtbError::Render("ConstantBuffer が null です".into()))
}

fn create_dynamic_plane_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView), YtbError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(1),
        Height: height.max(1),
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .map_err(|e| YtbError::Render(format!("Plane Texture2D 作成失敗: {e}")))?;
    let texture = texture.ok_or_else(|| YtbError::Render("Plane Texture2D が null です".into()))?;
    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv = None;
    unsafe {
        device.CreateShaderResourceView(&texture, Some(&srv_desc), Some(&mut srv))
    }
    .map_err(|e| YtbError::Render(format!("Plane SRV 作成失敗: {e}")))?;
    let srv = srv.ok_or_else(|| YtbError::Render("Plane SRV が null です".into()))?;
    Ok((texture, srv))
}

fn upload_dynamic_texture(
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    src: &[u8],
    row_bytes: usize,
    height: usize,
) -> Result<(), YtbError> {
    unsafe {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(texture, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
            .map_err(|e| YtbError::Render(format!("Plane Texture Map 失敗: {e}")))?;
        let dst_pitch = mapped.RowPitch as usize;
        let dst_ptr = mapped.pData as *mut u8;
        if dst_pitch == row_bytes {
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst_ptr, row_bytes * height);
        } else {
            for row in 0..height {
                std::ptr::copy_nonoverlapping(
                    src.as_ptr().add(row * row_bytes),
                    dst_ptr.add(row * dst_pitch),
                    row_bytes,
                );
            }
        }
        context.Unmap(texture, 0);
    }
    Ok(())
}

fn render_target_format_to_dxgi(format: RenderTargetFormat) -> DXGI_FORMAT {
    match format {
        RenderTargetFormat::Bgra8Unorm => DXGI_FORMAT_B8G8R8A8_UNORM,
        RenderTargetFormat::Bgra8UnormSrgb => DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
        RenderTargetFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
        RenderTargetFormat::Rgba8UnormSrgb => DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
        RenderTargetFormat::Rgb10a2Unorm => DXGI_FORMAT_R10G10B10A2_UNORM,
        RenderTargetFormat::Rgba16Float => DXGI_FORMAT_R16G16B16A16_FLOAT,
    }
}

fn surface_color_space_to_dxgi(color_space: SurfaceColorSpaceKind) -> DXGI_COLOR_SPACE_TYPE {
    match color_space {
        SurfaceColorSpaceKind::Srgb => DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        SurfaceColorSpaceKind::Bt2100Pq => DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
        SurfaceColorSpaceKind::Bt2100Hlg => DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
        SurfaceColorSpaceKind::ExtendedSrgbLinear => DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
    }
}
