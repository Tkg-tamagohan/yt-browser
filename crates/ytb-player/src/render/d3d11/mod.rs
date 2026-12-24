//! Windows ネイティブ D3D11 直接描画バックエンド。
//! wgpu / D3D12 / Vulkan を一切ロードせず、単一の ID3D11Device とビルド時コンパイル済み
//! DXBC シェーダで YUV420→RGB 色変換・HDR トーンマッピング 9 方式・DXGI Flip-Model 提示を行う。

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::Interface;
use windows::Win32::Foundation::{HWND, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
#[cfg(test)]
use windows::Win32::Graphics::Direct3D11::D3D11_VIEWPORT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer, ID3D11ComputeShader, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader, ID3D11SamplerState,
    ID3D11UnorderedAccessView, ID3D11VertexShader, ID3D11VideoDevice, D3D11_BIND_RENDER_TARGET,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BLEND_SRC_ALPHA, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_FORMAT_SUPPORT_SHADER_SAMPLE, D3D11_FORMAT_SUPPORT_TEXTURE2D, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
#[cfg(test)]
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R10G10B10A2_UNORM;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory2, IDXGISwapChain3,
    DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MWA_NO_ALT_ENTER, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};

use super::{
    aspect_viewport, surface_output_kind, OverlayQuad, RenderColorOptions, SurfaceDrawResult,
    D3D11_COLOR_PARAMS_SIZE, MAX_OVERLAY_SLOTS,
};
use crate::error::YtbError;
#[cfg(test)]
use crate::hdr::{HdrTransfer, SurfaceCapabilitiesInfo, SurfaceFormatCapability};
use crate::hdr::{RenderTargetFormat, SurfaceColorSpaceKind};
use crate::model::{RgbaFrame, Yuv420Frame};

mod d3d12_readback;
mod d3d12_share;
mod peak;
mod shaders;
mod swapchain;
mod zero_copy;

pub use d3d12_readback::{
    D3d12DirectReadback, D3d12MappedPlanes, D3d12ReadbackFormat, D3d12ReadbackSource,
};
pub use d3d12_share::{D3d12CrossApiContext, D3D12_FENCE_WAIT_TIMEOUT_MS};
pub use peak::AsyncPeakMeasurement;
pub use swapchain::D3d11WindowSurface;
pub use zero_copy::{
    D3d11DeviceProvider, D3d11SharedDeviceContext, D3d11ZeroCopyFrame, D3d11ZeroCopyRing,
    D3d12ZeroCopyRing, DirectArraySrvs, ReentrantDeviceLock,
};

static NEXT_D3D11_DEVICE_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(super) const STALE_GPU_FRAME_ERROR_PREFIX: &str = "stale d3d11 zero-copy frame:";

fn is_stale_gpu_frame_error(error: &YtbError) -> bool {
    matches!(
        error,
        YtbError::Render(message) if message.starts_with(STALE_GPU_FRAME_ERROR_PREFIX)
    )
}

use peak::{
    create_peak_compute_buffers, PeakAsyncReadbackState, HDR_PEAK_ARRAY_CS_DXBC, HDR_PEAK_CS_DXBC,
};
#[cfg(test)]
use shaders::viewport_covers_target;
use shaders::{
    create_dynamic_cbuffer, OverlayGpuResource, PipelineStateCache, PlaneResourceKey,
    PlaneResources, OVERLAY_PS_DXBC, OVERLAY_VS_DXBC, YUV_PS_HDR_PASSTHROUGH_ARRAY_DXBC,
    YUV_PS_HDR_PASSTHROUGH_DXBC, YUV_PS_HDR_TONEMAP_ARRAY_DXBC, YUV_PS_HDR_TONEMAP_DXBC,
    YUV_PS_SDR_ARRAY_DXBC, YUV_PS_SDR_DXBC, YUV_VS_DXBC,
};
use swapchain::{create_back_buffer_rtv, present_swap_chain, probe_surface_capabilities};
#[cfg(test)]
use swapchain::{
    ensure_waitable_handle, remove_surface_capability, should_refresh_for_monitor_change,
    surface_color_space_to_dxgi, try_acquire_waitable_handle,
};

/// D3D11 単一デバイス上でオフスクリーン描画と DXGI Flip-Model 窓描画を担う描画器。
/// すべての `ID3D11DeviceContext` 操作は `device_lock` で直列化し、
/// Step 3 の FFmpeg D3D11VA ゼロコピー共有デバイスと同一ロックを共用する。
pub struct GpuYuvRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    device_lock: Arc<ReentrantDeviceLock>,
    device_generation: u64,
    device_invalidated: Arc<AtomicBool>,
    adapter_luid: LUID,
    is_warp: bool,
    supports_zero_copy: bool,
    vs: ID3D11VertexShader,
    ps_sdr: ID3D11PixelShader,
    ps_sdr_array: ID3D11PixelShader,
    ps_hdr_passthrough: ID3D11PixelShader,
    ps_hdr_passthrough_array: ID3D11PixelShader,
    ps_hdr_tonemap: ID3D11PixelShader,
    ps_hdr_tonemap_array: ID3D11PixelShader,
    cs_peak: ID3D11ComputeShader,
    cs_peak_array: ID3D11ComputeShader,
    overlay_vs: ID3D11VertexShader,
    overlay_ps: ID3D11PixelShader,
    overlay_cb: ID3D11Buffer,
    overlay_blend_state: ID3D11BlendState,
    _sampler: ID3D11SamplerState,
    color_cb: ID3D11Buffer,
    array_cb: ID3D11Buffer,
    peak_uav_buf: ID3D11Buffer,
    peak_uav: ID3D11UnorderedAccessView,
    peak_staging_buf: ID3D11Buffer,
    peak_async_staging_bufs: [ID3D11Buffer; 2],
    peak_async_state: Mutex<PeakAsyncReadbackState>,
    last_uniform_bytes: Mutex<Option<[u8; D3D11_COLOR_PARAMS_SIZE]>>,
    last_array_cb: Mutex<Option<[u32; 4]>>,
    last_overlay_cb: Mutex<Option<[u32; 8]>>,
    pipeline_state: Mutex<PipelineStateCache>,
    overlay_resources: Mutex<[Option<OverlayGpuResource>; MAX_OVERLAY_SLOTS]>,
    plane_resources: Mutex<HashMap<PlaneResourceKey, PlaneResources>>,
}

// SAFETY: D3D11 は `ID3D11Multithread::SetMultithreadProtected(TRUE)` を有効化したうえで、
// すべての `ID3D11DeviceContext` 操作を `device_lock` で保護しているため別スレッドへの移動は安全。
unsafe impl Send for GpuYuvRenderer {}
// SAFETY: 同上。不変シェーダ・`SetMultithreadProtected(TRUE)` 下の `ID3D11Device`・`device_lock` 保護下の
// `ID3D11DeviceContext` および各 `Mutex` 状態により、複数スレッドからの共有参照は安全。
unsafe impl Sync for GpuYuvRenderer {}

impl GpuYuvRenderer {
    /// ヘッドレス描画器を作成する（非ソフトウェア GPU 優先、無ければ WARP へフォールバック）。
    pub fn new_headless() -> Result<Self, YtbError> {
        // SAFETY: 引数なしの DXGI ファクトリ生成。返却 COM 所有権は `IDXGIFactory2` が管理する。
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
        // SAFETY: 引数なしの DXGI ファクトリ生成。返却 COM 所有権は `IDXGIFactory2` が管理する。
        let factory: IDXGIFactory2 = unsafe { CreateDXGIFactory1() }
            .map_err(|e| YtbError::Render(format!("CreateDXGIFactory1 失敗: {e}")))?;
        // SAFETY: `hwnd` は呼び出し元から渡されたウィンドウハンドル。戻り値 `HMONITOR` は OS 共有ハンドルで解放不要。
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
        // SAFETY: `factory`・`renderer.device` は有効な COM 参照、`hwnd` は対象ウィンドウ、`desc` は有効な
        // Flip-Model 記述子。生成された `IDXGISwapChain1` の COM 所有権は戻り値が管理する。
        let swap_chain1 =
            unsafe { factory.CreateSwapChainForHwnd(&renderer.device, hwnd, &desc, None, None) }
                .map_err(|e| YtbError::Render(format!("CreateSwapChainForHwnd 失敗: {e}")))?;
        // SAFETY: 有効な `factory` と `hwnd` に対し Alt+Enter 全画面自動切替の抑止のみ設定する。
        unsafe {
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        }
        let swap_chain: IDXGISwapChain3 = swap_chain1
            .cast()
            .map_err(|e| YtbError::Render(format!("IDXGISwapChain3 取得失敗: {e}")))?;
        // SAFETY: `swap_chain` は `FRAME_LATENCY_WAITABLE_OBJECT` 付きで作成した有効な `IDXGISwapChain3`。
        unsafe {
            let _ = swap_chain.SetMaximumFrameLatency(1);
        }
        // SAFETY: 同上、返却 Win32 ハンドルの所有権は `D3d11WindowSurface` へ格納して `Drop` で必ず `CloseHandle` する。
        let waitable_object = unsafe { swap_chain.GetFrameLatencyWaitableObject() };
        // SAFETY: `renderer.device` と `swap_chain` は同一 D3D11 デバイス上の有効な COM 参照。
        let rtv = unsafe { create_back_buffer_rtv(&renderer.device, &swap_chain)? };
        let capabilities = probe_surface_capabilities(&renderer.device, &swap_chain);

        let surface = D3d11WindowSurface {
            hwnd,
            current_monitor: monitor,
            swap_chain,
            waitable_object,
            frame_latency_acquired: Cell::new(false),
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
        let (device, context, adapter_luid, is_warp, supports_zero_copy) =
            create_d3d11_device(adapter)?;
        Self::from_device_parts(device, context, adapter_luid, is_warp, supports_zero_copy)
    }

    #[cfg(test)]
    pub(crate) fn new_headless_warp() -> Result<Self, YtbError> {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let (device, context) = try_create_device(
            None,
            D3D_DRIVER_TYPE_WARP,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            &feature_levels,
        )
        .map_err(|e| YtbError::Render(format!("WARP 作成失敗: {e}")))?;
        let (luid, is_software) =
            inspect_device_adapter(&device).unwrap_or((LUID::default(), true));
        let is_warp = is_software;
        let supports_zero_copy = device_supports_zero_copy(&device, is_warp, false);
        Self::from_device_parts(device, context, luid, is_warp, supports_zero_copy)
    }

    fn from_device_parts(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        adapter_luid: LUID,
        is_warp: bool,
        supports_zero_copy: bool,
    ) -> Result<Self, YtbError> {
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            // SAFETY: `device` から取得した有効な `ID3D11Multithread` に対しスレッド保護を有効化する。
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let mut vs = None;
        // SAFETY: `device` は有効な `ID3D11Device`、`YUV_VS_DXBC` はビルド時生成済み DXBC バイトコード。
        // 生成されたシェーダの COM 所有権は `Option` が管理する。
        unsafe { device.CreateVertexShader(YUV_VS_DXBC, None, Some(&mut vs)) }
            .map_err(|e| YtbError::Render(format!("CreateVertexShader 失敗: {e}")))?;
        let vs = vs.ok_or_else(|| YtbError::Render("VertexShader が null です".into()))?;

        let create_ps = |dxbc: &[u8], label: &str| -> Result<ID3D11PixelShader, YtbError> {
            let mut shader = None;
            // SAFETY: `device` は有効な `ID3D11Device`、`dxbc` はビルド時生成済み DXBC バイトコード。
            // 生成されたシェーダの COM 所有権は `Option` が管理する。
            unsafe { device.CreatePixelShader(dxbc, None, Some(&mut shader)) }
                .map_err(|e| YtbError::Render(format!("CreatePixelShader({label}) 失敗: {e}")))?;
            shader.ok_or_else(|| YtbError::Render(format!("PixelShader({label}) が null です")))
        };
        let ps_sdr = create_ps(YUV_PS_SDR_DXBC, "sdr")?;
        let ps_sdr_array = create_ps(YUV_PS_SDR_ARRAY_DXBC, "sdr_array")?;
        let ps_hdr_passthrough = create_ps(YUV_PS_HDR_PASSTHROUGH_DXBC, "hdr_passthrough")?;
        let ps_hdr_passthrough_array =
            create_ps(YUV_PS_HDR_PASSTHROUGH_ARRAY_DXBC, "hdr_passthrough_array")?;
        let ps_hdr_tonemap = create_ps(YUV_PS_HDR_TONEMAP_DXBC, "hdr_tonemap")?;
        let ps_hdr_tonemap_array = create_ps(YUV_PS_HDR_TONEMAP_ARRAY_DXBC, "hdr_tonemap_array")?;

        let mut cs_peak = None;
        // SAFETY: `device` は有効な `ID3D11Device`、`HDR_PEAK_CS_DXBC` はビルド時生成済み DXBC。
        unsafe { device.CreateComputeShader(HDR_PEAK_CS_DXBC, None, Some(&mut cs_peak)) }
            .map_err(|e| YtbError::Render(format!("CreateComputeShader(peak) 失敗: {e}")))?;
        let cs_peak =
            cs_peak.ok_or_else(|| YtbError::Render("ComputeShader(peak) が null です".into()))?;

        let mut cs_peak_array = None;
        // SAFETY: `device` は有効な `ID3D11Device`、`HDR_PEAK_ARRAY_CS_DXBC` はビルド時生成済み DXBC。
        unsafe {
            device.CreateComputeShader(HDR_PEAK_ARRAY_CS_DXBC, None, Some(&mut cs_peak_array))
        }
        .map_err(|e| YtbError::Render(format!("CreateComputeShader(peak_array) 失敗: {e}")))?;
        let cs_peak_array = cs_peak_array
            .ok_or_else(|| YtbError::Render("ComputeShader(peak_array) が null です".into()))?;

        let mut overlay_vs = None;
        // SAFETY: `device` は有効な `ID3D11Device`、`OVERLAY_VS_DXBC` はビルド時生成済み DXBC。
        unsafe { device.CreateVertexShader(OVERLAY_VS_DXBC, None, Some(&mut overlay_vs)) }
            .map_err(|e| YtbError::Render(format!("CreateVertexShader(overlay) 失敗: {e}")))?;
        let overlay_vs = overlay_vs
            .ok_or_else(|| YtbError::Render("VertexShader(overlay) が null です".into()))?;

        let mut overlay_ps = None;
        // SAFETY: `device` は有効な `ID3D11Device`、`OVERLAY_PS_DXBC` はビルド時生成済み DXBC。
        unsafe { device.CreatePixelShader(OVERLAY_PS_DXBC, None, Some(&mut overlay_ps)) }
            .map_err(|e| YtbError::Render(format!("CreatePixelShader(overlay) 失敗: {e}")))?;
        let overlay_ps = overlay_ps
            .ok_or_else(|| YtbError::Render("PixelShader(overlay) が null です".into()))?;

        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_SRC_ALPHA,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut overlay_blend_state = None;
        // SAFETY: `device` は有効な `ID3D11Device`、`blend_desc` は有効な記述子。COM 所有権は `Option` が管理する。
        unsafe { device.CreateBlendState(&blend_desc, Some(&mut overlay_blend_state)) }
            .map_err(|e| YtbError::Render(format!("CreateBlendState(overlay) 失敗: {e}")))?;
        let overlay_blend_state = overlay_blend_state
            .ok_or_else(|| YtbError::Render("BlendState(overlay) が null です".into()))?;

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
        // SAFETY: `device` は有効な `ID3D11Device`、`sampler_desc` は有効な記述子。COM 所有権は `Option` が管理する。
        unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler)) }
            .map_err(|e| YtbError::Render(format!("CreateSamplerState 失敗: {e}")))?;
        let sampler =
            sampler.ok_or_else(|| YtbError::Render("SamplerState が null です".into()))?;

        let color_cb = create_dynamic_cbuffer(&device, D3D11_COLOR_PARAMS_SIZE as u32)?;
        let array_cb = create_dynamic_cbuffer(&device, 16)?;
        let overlay_cb = create_dynamic_cbuffer(&device, 32)?;
        let (peak_uav_buf, peak_uav, peak_staging_buf, peak_async_staging_bufs) =
            create_peak_compute_buffers(&device)?;

        // 全描画パスで不変な IA / Sampler / 定数バッファバインドを初期化時に 1 回だけ設定し、
        // 毎フレームの重複 D3D11 ステート設定と COM 参照カウント更新を削減する。
        // SAFETY: 構築中で他スレッドへ未公開の独占 `context` に対し、同一デバイス上の有効な COM リソースを初期バインドする。
        unsafe {
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.IASetInputLayout(None);
            context.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
            context.VSSetConstantBuffers(2, Some(&[Some(overlay_cb.clone())]));
            context.PSSetConstantBuffers(
                0,
                Some(&[
                    Some(color_cb.clone()),
                    Some(array_cb.clone()),
                    Some(overlay_cb.clone()),
                ]),
            );
            context.CSSetConstantBuffers(1, Some(&[Some(array_cb.clone())]));
        }

        let device_generation = NEXT_D3D11_DEVICE_GENERATION.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            device,
            context,
            device_lock: Arc::new(ReentrantDeviceLock::new()),
            device_generation,
            device_invalidated: Arc::new(AtomicBool::new(false)),
            adapter_luid,
            is_warp,
            supports_zero_copy,
            vs,
            ps_sdr,
            ps_sdr_array,
            ps_hdr_passthrough,
            ps_hdr_passthrough_array,
            ps_hdr_tonemap,
            ps_hdr_tonemap_array,
            cs_peak,
            cs_peak_array,
            overlay_vs,
            overlay_ps,
            overlay_cb,
            overlay_blend_state,
            _sampler: sampler,
            color_cb,
            array_cb,
            peak_uav_buf,
            peak_uav,
            peak_staging_buf,
            peak_async_staging_bufs,
            peak_async_state: Mutex::new(PeakAsyncReadbackState {
                write_slot: 0,
                pending: [None, None],
                last_peak_nits: None,
                last_generation: None,
            }),
            last_uniform_bytes: Mutex::new(None),
            last_array_cb: Mutex::new(None),
            last_overlay_cb: Mutex::new(None),
            pipeline_state: Mutex::new(PipelineStateCache::default()),
            overlay_resources: Mutex::new([None, None, None]),
            plane_resources: Mutex::new(HashMap::new()),
        })
    }

    /// WARP ソフトウェアアダプター上で動作しているかを返す。
    pub fn is_warp(&self) -> bool {
        self.is_warp
    }

    /// プロセス内で単調増加する D3D11 デバイス世代番号を返す。
    pub fn device_generation(&self) -> u64 {
        self.device_generation
    }

    /// `ID3D11Device::GetDeviceRemovedReason()` の結果を返す。
    /// 正常なら `Ok(())`、デバイス喪失時は `Err(HRESULT)` を返す。
    pub fn device_removed_reason(&self) -> Result<(), u32> {
        // SAFETY: `self.device` は `SetMultithreadProtected(TRUE)` 下の有効な `ID3D11Device` COM 参照（読み取り照会のみ）。
        unsafe { self.device.GetDeviceRemovedReason() }.map_err(|e| e.code().0 as u32)
    }

    /// この描画器に紐付く D3D11 デバイスが失効または喪失状態かを返す。
    pub fn is_device_lost(&self) -> bool {
        self.device_invalidated.load(Ordering::Acquire) || self.device_removed_reason().is_err()
    }

    /// デバイスロスト検知時に旧デバイスを失効マークし、リング待機中スレッドを即時起床させる。
    pub fn invalidate_device(&self) {
        self.device_invalidated.store(true, Ordering::Release);
        self.device_lock.wake_ring_waiters();
    }

    /// 指定フレームがこの描画器の現行デバイス世代と互換かを返す。
    /// CPU フレームは常に互換、GPU ゼロコピーフレームは同一世代のみ互換とする。
    pub fn is_frame_compatible(&self, frame: &Yuv420Frame) -> bool {
        match frame
            .gpu_frame
            .as_ref()
            .and_then(|handle| handle.as_any().downcast_ref::<D3d11ZeroCopyFrame>())
        {
            Some(gpu) => {
                gpu.device_generation() == self.device_generation && !gpu.is_aborted_shared_d3d12()
            }
            None => true,
        }
    }

    /// FFmpeg D3D11VA デコーダと単一 `ID3D11Device` および再入可能排他ロックを共有するためのコンテキストを返す。
    pub fn shared_device_context(&self) -> D3d11SharedDeviceContext {
        D3d11SharedDeviceContext {
            device: self.device.clone(),
            context: self.context.clone(),
            device_lock: Arc::clone(&self.device_lock),
            adapter_luid: self.adapter_luid,
            is_warp: self.is_warp,
            supports_zero_copy: self.supports_zero_copy,
            device_generation: self.device_generation,
            device_invalidated: Arc::clone(&self.device_invalidated),
        }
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

    /// 指定フォーマット（`Rgba8Unorm` / `Rgba16Float`）でオフスクリーン描画し生バイト列を返す。
    pub fn render_offscreen_with_format(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        format: RenderTargetFormat,
    ) -> Result<(u32, u32, Vec<u8>), YtbError> {
        self.render_offscreen_raw(frame, options, format)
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
        // SAFETY: `self.device` は `SetMultithreadProtected(TRUE)` 下の有効な `ID3D11Device`、`rt_desc` は有効な記述子。
        unsafe {
            self.device
                .CreateTexture2D(&rt_desc, None, Some(&mut rt_tex))
        }
        .map_err(|e| YtbError::Render(format!("offscreen RT 作成失敗: {e}")))?;
        let rt_tex = rt_tex.ok_or_else(|| YtbError::Render("offscreen RT が null です".into()))?;
        let mut rtv = None;
        // SAFETY: `self.device` と `rt_tex` は同一デバイス上の有効な COM 参照であり RTV 所有権は `Option` が管理する。
        unsafe {
            self.device
                .CreateRenderTargetView(&rt_tex, None, Some(&mut rtv))
        }
        .map_err(|e| YtbError::Render(format!("offscreen RTV 作成失敗: {e}")))?;
        let rtv = rtv.ok_or_else(|| YtbError::Render("offscreen RTV が null です".into()))?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..rt_desc
        };
        let mut staging_tex = None;
        // SAFETY: `self.device` は有効な `ID3D11Device`、`staging_desc` は読み取り用ステージング記述子。
        unsafe {
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
        }
        .map_err(|e| YtbError::Render(format!("staging テクスチャ作成失敗: {e}")))?;
        let staging_tex =
            staging_tex.ok_or_else(|| YtbError::Render("staging テクスチャが null です".into()))?;

        let _guard = self.device_lock.lock();
        self.draw_frame_locked(
            frame,
            options,
            &rtv,
            output_width,
            output_height,
            viewport,
            false,
        )?;
        // SAFETY: 直前で `device_lock` 獲得済み。`staging_tex` は `output_width × output_height × bytes_per_pixel` の
        // `D3D11_USAGE_STAGING` テクスチャであり、`Map` 成功時の `mapped.pData` は各行 `row_pitch >= row_bytes` で
        // `output_height` 行分読み取り可能。全行コピー後に必ず `Unmap` する。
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
        self.clear_surface_with_overlay(surface, &[])
    }

    /// 窓サーフェスを黒でクリアし、必要なら複数オーバーレイを合成して 1 フレーム提示する。
    pub fn clear_surface_with_overlay(
        &self,
        surface: &D3d11WindowSurface,
        overlays: &[OverlayQuad<'_>],
    ) -> SurfaceDrawResult {
        self.clear_surface_with_overlay_and_sync(surface, overlays, 1)
    }

    /// 窓サーフェスを黒でクリアし、指定の `sync_interval` で 1 フレーム提示する。
    pub fn clear_surface_with_overlay_and_sync(
        &self,
        surface: &D3d11WindowSurface,
        overlays: &[OverlayQuad<'_>],
        sync_interval: u32,
    ) -> SurfaceDrawResult {
        let Some(rtv) = surface.rtv.as_ref() else {
            return SurfaceDrawResult::Outdated;
        };
        surface.ensure_frame_latency_slot();
        let draw_result = {
            let _guard = self.device_lock.lock();
            // SAFETY: 直前で `device_lock` 獲得済み、`rtv` は同一デバイス上の有効な RTV COM 参照。
            unsafe {
                self.context
                    .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            if !overlays.is_empty() {
                let output_kind = surface_output_kind(surface.format, surface.color_space);
                self.draw_overlays_locked(
                    overlays,
                    rtv,
                    surface.width,
                    surface.height,
                    output_kind,
                    false,
                )
            } else {
                Ok(())
            }
        };
        if let Err(error) = draw_result {
            if self.is_device_lost() {
                return SurfaceDrawResult::DeviceLost;
            }
            return SurfaceDrawResult::Failed(error.to_string());
        }
        surface.frame_latency_acquired.set(false);
        present_swap_chain(&surface.swap_chain, sync_interval)
    }

    /// 窓サーフェスへ YUV420 フレームを描画して提示する。
    /// 排他ロックは GPU コマンド投入区間のみ保持し、DXGI 待機と `Present` 前に必ず解放する。
    pub fn render_to_surface_with_options(
        &self,
        surface: &D3d11WindowSurface,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
    ) -> SurfaceDrawResult {
        self.render_to_surface_with_options_and_overlay(surface, frame, options, &[])
    }

    /// 窓サーフェスへ YUV420 フレームを描画し、必要なら同一ロック内で複数オーバーレイを合成して提示する。
    pub fn render_to_surface_with_options_and_overlay(
        &self,
        surface: &D3d11WindowSurface,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        overlays: &[OverlayQuad<'_>],
    ) -> SurfaceDrawResult {
        self.render_to_surface_with_options_and_overlay_and_sync(
            surface, frame, options, overlays, 1,
        )
    }

    /// 窓サーフェスへ YUV420 フレームと任意の複数オーバーレイを合成し、指定の `sync_interval` で提示する。
    pub fn render_to_surface_with_options_and_overlay_and_sync(
        &self,
        surface: &D3d11WindowSurface,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        overlays: &[OverlayQuad<'_>],
        sync_interval: u32,
    ) -> SurfaceDrawResult {
        if let Err(error) = frame.validate() {
            return SurfaceDrawResult::Failed(error.to_string());
        }
        let Some(rtv) = surface.rtv.as_ref() else {
            return SurfaceDrawResult::Outdated;
        };
        surface.ensure_frame_latency_slot();
        let viewport = aspect_viewport(surface.width, surface.height, frame.display_aspect_ratio());
        let draw_result = {
            let _guard = self.device_lock.lock();
            let has_overlays = !overlays.is_empty();
            self.draw_frame_locked(
                frame,
                options,
                rtv,
                surface.width,
                surface.height,
                viewport,
                has_overlays,
            )
            .and_then(|()| {
                if has_overlays {
                    self.draw_overlays_locked(
                        overlays,
                        rtv,
                        surface.width,
                        surface.height,
                        options.output_kind(),
                        true,
                    )
                } else {
                    Ok(())
                }
            })
        };
        if let Err(error) = draw_result {
            if is_stale_gpu_frame_error(&error) {
                return SurfaceDrawResult::Skipped;
            }
            if self.is_device_lost() {
                return SurfaceDrawResult::DeviceLost;
            }
            return SurfaceDrawResult::Failed(error.to_string());
        }
        surface.frame_latency_acquired.set(false);
        present_swap_chain(&surface.swap_chain, sync_interval)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_offscreen_with_overlay_for_test(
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
        let (dxgi_format, bytes_per_pixel) = match format {
            RenderTargetFormat::Rgba8Unorm => (DXGI_FORMAT_R8G8B8A8_UNORM, 4_usize),
            RenderTargetFormat::Rgb10a2Unorm => (DXGI_FORMAT_R10G10B10A2_UNORM, 4_usize),
            RenderTargetFormat::Rgba16Float => (DXGI_FORMAT_R16G16B16A16_FLOAT, 8_usize),
            other => {
                return Err(YtbError::InvalidInput(format!(
                    "overlay test readback は {other:?} に対応しません"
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
        // SAFETY: `self.device` は有効な `ID3D11Device`、`rt_desc` は有効な RT テクスチャ記述子。
        unsafe {
            self.device
                .CreateTexture2D(&rt_desc, None, Some(&mut rt_tex))
        }
        .map_err(|e| YtbError::Render(format!("overlay test RT 作成失敗: {e}")))?;
        let rt_tex =
            rt_tex.ok_or_else(|| YtbError::Render("overlay test RT が null です".into()))?;
        let mut rtv = None;
        // SAFETY: `self.device` と `rt_tex` は同一デバイス上の有効な COM 参照であり RTV 所有権は `Option` が管理する。
        unsafe {
            self.device
                .CreateRenderTargetView(&rt_tex, None, Some(&mut rtv))
        }
        .map_err(|e| YtbError::Render(format!("overlay test RTV 作成失敗: {e}")))?;
        let rtv = rtv.ok_or_else(|| YtbError::Render("overlay test RTV が null です".into()))?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..rt_desc
        };
        let mut staging_tex = None;
        // SAFETY: `self.device` は有効な `ID3D11Device`、`staging_desc` は読み取り用ステージング記述子。
        unsafe {
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
        }
        .map_err(|e| YtbError::Render(format!("overlay test staging 作成失敗: {e}")))?;
        let staging_tex = staging_tex
            .ok_or_else(|| YtbError::Render("overlay test staging が null です".into()))?;

        let _guard = self.device_lock.lock();
        let has_overlays = !overlays.is_empty();
        let rtv_already_bound = if let Some(f) = frame {
            self.draw_frame_locked(
                f,
                options,
                &rtv,
                output_width,
                output_height,
                None,
                has_overlays,
            )?;
            has_overlays
        } else {
            // SAFETY: 直前で `device_lock` 獲得済み、`&rtv` は有効な RTV COM 参照。
            unsafe {
                self.context
                    .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            false
        };
        if has_overlays {
            self.draw_overlays_locked(
                overlays,
                &rtv,
                output_width,
                output_height,
                overlay_output_kind,
                rtv_already_bound,
            )?;
        }
        // SAFETY: `device_lock` 獲得済み。`staging_tex` は `output_width × output_height × bytes_per_pixel` の
        // `D3D11_USAGE_STAGING` テクスチャであり、`Map` 成功時の `mapped.pData` は各行 `row_pitch >= row_bytes` で
        // `output_height` 行分読み取り可能。全行コピー後に必ず `Unmap` する。
        unsafe {
            self.context.CopyResource(&staging_tex, &rt_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| YtbError::Render(format!("overlay test staging Map 失敗: {e}")))?;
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
}

fn pick_adapter_for_monitor(
    factory: &IDXGIFactory2,
    target_monitor: HMONITOR,
) -> Option<IDXGIAdapter1> {
    if target_monitor.0.is_null() {
        return None;
    }
    let mut index = 0_u32;
    // SAFETY: `factory` は有効な `IDXGIFactory2` COM 参照。列挙終了時は `DXGI_ERROR_NOT_FOUND` を返し安全に抜ける。
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        index += 1;
        let mut out_index = 0_u32;
        // SAFETY: `adapter` は直前の列挙で取得した有効な `IDXGIAdapter1` COM 参照。
        while let Ok(output) = unsafe { adapter.EnumOutputs(out_index) } {
            out_index += 1;
            // SAFETY: `output` は直前の列挙で取得した有効な `IDXGIOutput` COM 参照（読み取り専用記述子取得）。
            if let Ok(desc) = unsafe { output.GetDesc() } {
                if desc.Monitor == target_monitor {
                    return Some(adapter);
                }
            }
        }
    }
    None
}

fn is_software_adapter(desc: &windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_DESC1) -> bool {
    const MICROSOFT_VENDOR_ID: u32 = 0x1414;
    (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0
        || desc.VendorId == MICROSOFT_VENDOR_ID
}

fn pick_hardware_adapter(factory: &IDXGIFactory2) -> Option<IDXGIAdapter1> {
    let mut index = 0_u32;
    // SAFETY: `factory` は有効な `IDXGIFactory2` COM 参照。列挙終了時はエラーで安全に抜ける。
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        index += 1;
        // SAFETY: `adapter` は有効な `IDXGIAdapter1` COM 参照（読み取り専用記述子取得）。
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            if !is_software_adapter(&desc) {
                return Some(adapter);
            }
        }
    }
    None
}

fn device_supports_zero_copy(device: &ID3D11Device, is_warp: bool, has_video_flag: bool) -> bool {
    if is_warp || !has_video_flag {
        return false;
    }
    if device.cast::<ID3D11VideoDevice>().is_err() {
        return false;
    }
    let required = (D3D11_FORMAT_SUPPORT_TEXTURE2D.0 | D3D11_FORMAT_SUPPORT_SHADER_SAMPLE.0) as u32;
    // SAFETY: `device` は有効な `ID3D11Device` COM 参照（NV12 フォーマット対応の読み取り照会のみ）。
    unsafe { device.CheckFormatSupport(DXGI_FORMAT_NV12) }
        .map(|flags| (flags & required) == required)
        .unwrap_or(false)
}

fn create_d3d11_device(
    adapter: Option<IDXGIAdapter1>,
) -> Result<(ID3D11Device, ID3D11DeviceContext, LUID, bool, bool), YtbError> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let flags_with_video = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

    if let Some(adapter) = adapter {
        // SAFETY: `adapter` は有効な `IDXGIAdapter1` COM 参照（記述子読み取りのみ）。
        let desc = unsafe { adapter.GetDesc1() }.ok();
        let luid = desc.as_ref().map(|d| d.AdapterLuid).unwrap_or_default();
        let is_software = desc.as_ref().is_some_and(is_software_adapter);
        for (flags, has_video) in [
            (flags_with_video, true),
            (D3D11_CREATE_DEVICE_BGRA_SUPPORT, false),
        ] {
            if let Ok((dev, ctx)) = try_create_device(
                Some(&adapter),
                D3D_DRIVER_TYPE_UNKNOWN,
                flags,
                &feature_levels,
            ) {
                let zc = device_supports_zero_copy(&dev, is_software, has_video);
                return Ok((dev, ctx, luid, is_software, zc));
            }
        }
    }

    // 既定ハードウェア → WARP ヘッドレスフォールバック（Windows CI 対応）
    for (driver_type, fallback_is_warp, flags, has_video) in [
        (D3D_DRIVER_TYPE_HARDWARE, false, flags_with_video, true),
        (
            D3D_DRIVER_TYPE_HARDWARE,
            false,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            false,
        ),
        (
            D3D_DRIVER_TYPE_WARP,
            true,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            false,
        ),
    ] {
        if let Ok((dev, ctx)) = try_create_device(None, driver_type, flags, &feature_levels) {
            // Microsoft Basic Render Driver 上で D3D_DRIVER_TYPE_HARDWARE が成功した場合も
            // DXGI アダプタ属性から実際の LUID とソフトウェアフラグを検査して is_warp を確定する。
            let (luid, is_software) =
                inspect_device_adapter(&dev).unwrap_or((LUID::default(), fallback_is_warp));
            let is_warp = fallback_is_warp || is_software;
            let zc = device_supports_zero_copy(&dev, is_warp, has_video);
            return Ok((dev, ctx, luid, is_warp, zc));
        }
    }
    Err(YtbError::Render(
        "D3D11 デバイス（Hardware / WARP とも）を作成できません".into(),
    ))
}

fn inspect_device_adapter(device: &ID3D11Device) -> Option<(LUID, bool)> {
    let dxgi_device: IDXGIDevice = device.cast().ok()?;
    // SAFETY: `dxgi_device` は `device.cast()` 成功済みの有効な `IDXGIDevice` COM 参照。
    let adapter = unsafe { dxgi_device.GetAdapter() }.ok()?;
    let adapter1: IDXGIAdapter1 = adapter.cast().ok()?;
    // SAFETY: `adapter1` は有効な `IDXGIAdapter1` COM 参照（記述子読み取りのみ）。
    let desc = unsafe { adapter1.GetDesc1() }.ok()?;
    let is_software = is_software_adapter(&desc);
    Some((desc.AdapterLuid, is_software))
}

fn try_create_device(
    adapter: Option<&IDXGIAdapter1>,
    driver_type: windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE,
    flags: D3D11_CREATE_DEVICE_FLAG,
    feature_levels: &[D3D_FEATURE_LEVEL],
) -> Result<(ID3D11Device, ID3D11DeviceContext), windows::core::Error> {
    let mut device = None;
    let mut context = None;
    // SAFETY: `adapter`（存在時は有効な COM 参照）および `feature_levels` スライスは呼び出し中生存し、
    // 生成された `device` / `context` の COM 所有権は各 `Option` が管理する。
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
    let device = device.ok_or_else(windows::core::Error::from_thread)?;
    let context = context.ok_or_else(windows::core::Error::from_thread)?;
    Ok((device, context))
}

#[cfg(test)]
mod tests;
