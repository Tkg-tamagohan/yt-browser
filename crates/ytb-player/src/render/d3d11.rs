//! Windows ネイティブ D3D11 直接描画バックエンド。
//! `wgpu` / D3D12 / Vulkan を一切ロードせず、単一の `ID3D11Device` とビルド時コンパイル済み
//! DXBC シェーダで YUV420→RGB 色変換・HDR トーンマッピング 9 方式・DXGI Flip-Model 提示を行う。

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, ThreadId};
use std::time::Duration;

use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, DXGI_STATUS_OCCLUDED, HANDLE, HWND, LUID, S_OK};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
    D3D_SRV_DIMENSION_TEXTURE2D, D3D_SRV_DIMENSION_TEXTURE2DARRAY,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer, ID3D11ComputeShader, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView,
    ID3D11VertexShader, ID3D11VideoDevice, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA,
    D3D11_BOX, D3D11_BUFFER_DESC, D3D11_BUFFER_UAV, D3D11_BUFFER_UAV_FLAG_RAW,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_FORMAT_SUPPORT_DISPLAY, D3D11_FORMAT_SUPPORT_RENDER_TARGET,
    D3D11_FORMAT_SUPPORT_SHADER_SAMPLE, D3D11_FORMAT_SUPPORT_TEXTURE2D, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ, D3D11_MAP_WRITE_DISCARD,
    D3D11_RENDER_TARGET_BLEND_DESC, D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS,
    D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_ARRAY_SRV, D3D11_TEX2D_SRV,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_UAV_DIMENSION_BUFFER,
    D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC, D3D11_USAGE_STAGING, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_TYPE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16_UNORM,
    DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory2, IDXGIOutput6, IDXGISwapChain3,
    DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Threading::WaitForSingleObjectEx;

use super::{
    aspect_viewport, surface_output_kind, OverlayQuad, RenderColorOptions, SurfaceDrawResult,
};
use crate::error::YtbError;
use crate::hdr::{
    hlg_inverse_oetf, normalized_luma, pq_eotf_nits, HdrTransfer, RenderTargetFormat,
    SurfaceCapabilitiesInfo, SurfaceColorSpaceKind, SurfaceFormatCapability, VideoColorMetadata,
};
use crate::model::{GpuVideoFrameHandle, RgbaFrame, Yuv420Frame, Yuv420PlaneLayout};

pub(crate) const ZERO_COPY_RING_SLOTS: usize = 5;

/// `Texture2DArray` 直接 SRV 経路（B-2）で共有する `(Y SRV, UV SRV)` ペア。
/// デコーダおよびインフライトフレームの `Arc` 寿命に紐付けることで、
/// 解像度切替・動画切替時に旧 `Texture2DArray` の VRAM 残留とポインタ再利用 ABA を構造的に排除する。
pub type DirectArraySrvs = (ID3D11ShaderResourceView, ID3D11ShaderResourceView);

/// FFmpeg `AVD3D11VADeviceContext.lock` / `unlock` が要求する再入可能排他ロック。
/// 描画スレッド（RAII ガード）と FFmpeg デコードスレッド（C コールバック）の双方が
/// 単一 `ID3D11DeviceContext` の操作区間だけを直列化し、DXGI 待機や `Present` 前に必ず解放する。
#[derive(Default)]
pub struct ReentrantDeviceLock {
    state: Mutex<(Option<ThreadId>, usize)>,
    released: Condvar,
}

pub struct ReentrantLockGuard<'a> {
    lock: &'a ReentrantDeviceLock,
}

impl Drop for ReentrantLockGuard<'_> {
    fn drop(&mut self) {
        self.lock.unlock_raw();
    }
}

impl ReentrantDeviceLock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lock(&self) -> ReentrantLockGuard<'_> {
        self.lock_raw();
        ReentrantLockGuard { lock: self }
    }

    pub fn lock_raw(&self) {
        let current = thread::current().id();
        let mut state = self.state.lock().expect("d3d11 device lock poisoned");
        loop {
            match state.0 {
                None => {
                    state.0 = Some(current);
                    state.1 = 1;
                    return;
                }
                Some(owner) if owner == current => {
                    state.1 += 1;
                    return;
                }
                Some(_) => {
                    state = self
                        .released
                        .wait(state)
                        .expect("d3d11 device lock poisoned");
                }
            }
        }
    }

    pub fn unlock_raw(&self) {
        let current = thread::current().id();
        let mut state = self.state.lock().expect("d3d11 device lock poisoned");
        if state.0 == Some(current) && state.1 > 0 {
            state.1 -= 1;
            if state.1 == 0 {
                state.0 = None;
                self.released.notify_one();
            }
        }
    }
}

/// FFmpeg D3D11VA と描画器の間で共有する単一 `ID3D11Device` コンテキスト。
#[derive(Clone)]
pub struct D3d11SharedDeviceContext {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    device_lock: Arc<ReentrantDeviceLock>,
    adapter_luid: LUID,
    is_warp: bool,
    supports_zero_copy: bool,
}

// SAFETY: `ID3D11Device` は `ID3D11Multithread::SetMultithreadProtected(TRUE)` 下でスレッド安全、
// `ID3D11DeviceContext` は `device_lock` で直列化される。
unsafe impl Send for D3d11SharedDeviceContext {}
unsafe impl Sync for D3d11SharedDeviceContext {}

impl D3d11SharedDeviceContext {
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn device_lock(&self) -> &Arc<ReentrantDeviceLock> {
        &self.device_lock
    }

    pub fn adapter_luid(&self) -> LUID {
        self.adapter_luid
    }

    pub fn is_warp(&self) -> bool {
        self.is_warp
    }

    /// ゼロコピー対象（非 WARP かつ D3D11 ビデオ・NV12 SRV 対応デバイス）か。
    pub fn supports_zero_copy(&self) -> bool {
        self.supports_zero_copy
    }

    /// 与えられた `Texture2DArray` の指定スライスに対して `D3D11_SRV_DIMENSION_TEXTURE2DARRAY`
    /// (`FirstArraySlice = array_slice, ArraySize = 1`) で NV12/P010 の Y/UV SRV を直接生成する（B-2 直接 SRV 経路）。
    pub fn create_direct_array_srvs(
        &self,
        texture: &ID3D11Texture2D,
        array_slice: u32,
        is_10bit: bool,
    ) -> Result<Arc<DirectArraySrvs>, YtbError> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if (desc.BindFlags & (D3D11_BIND_SHADER_RESOURCE.0 as u32)) == 0 {
            return Err(YtbError::Render(
                "Texture2DArray に D3D11_BIND_SHADER_RESOURCE が付与されていません".into(),
            ));
        }
        if array_slice >= desc.ArraySize.max(1) {
            return Err(YtbError::Render(format!(
                "array_slice={array_slice} が ArraySize={} を超えています",
                desc.ArraySize
            )));
        }
        create_array_nv12_p010_srvs(&self.device, texture, array_slice, is_10bit).map(Arc::new)
    }

    /// 与えられた `Texture2DArray` に対して `D3D11_SRV_DIMENSION_TEXTURE2DARRAY` で
    /// NV12/P010 の Y/UV SRV を直接生成できるか事前検証する（B-2 直接 SRV 判定）。
    pub fn can_sample_array_directly(&self, texture: &ID3D11Texture2D, is_10bit: bool) -> bool {
        self.create_direct_array_srvs(texture, 0, is_10bit).is_ok()
    }
}

struct RingSlotEntry {
    texture: ID3D11Texture2D,
    y_srv: ID3D11ShaderResourceView,
    uv_srv: ID3D11ShaderResourceView,
}

struct RingPoolInner {
    width: u32,
    height: u32,
    is_10bit: bool,
    slots: Vec<RingSlotEntry>,
    free_indices: Mutex<Vec<usize>>,
    slot_available: Condvar,
}

// SAFETY: `ID3D11Texture2D` / `ID3D11ShaderResourceView` は不変生成後の共有参照のみで扱う。
unsafe impl Send for RingPoolInner {}
unsafe impl Sync for RingPoolInner {}

/// B-1 自動退避用: 同一 `ID3D11Device` 上の独立 `NV12` / `P010` テクスチャリング（`K = 4`）。
/// 共有ハンドルやクロス API フェンスを使わず、同一デバイス内の `CopySubresourceRegion` で完結する。
pub struct D3d11ZeroCopyRing {
    shared: D3d11SharedDeviceContext,
    pool: Option<Arc<RingPoolInner>>,
}

impl D3d11ZeroCopyRing {
    pub fn new(shared: D3d11SharedDeviceContext) -> Self {
        Self { shared, pool: None }
    }

    /// デコーダ `Texture2DArray` スライスの可視領域（`D3D11_BOX`）を独立リングスロットへ GPU コピーする。
    /// 全スロット使用中は `Condvar` で待機し、`cancel` 時は即座に `Ok(None)` で解除する。
    pub fn copy_from_array_slice(
        &mut self,
        src_texture: &ID3D11Texture2D,
        array_slice: u32,
        visible_width: u32,
        visible_height: u32,
        is_10bit: bool,
        cancel: &AtomicBool,
    ) -> Result<Option<Arc<D3d11ZeroCopyFrame>>, YtbError> {
        let aligned_w = visible_width.next_multiple_of(2).max(2);
        let aligned_h = visible_height.next_multiple_of(2).max(2);
        let needs_rebuild = self.pool.as_ref().is_none_or(|p| {
            p.width != aligned_w || p.height != aligned_h || p.is_10bit != is_10bit
        });
        if needs_rebuild {
            self.pool = Some(Arc::new(create_ring_pool(
                self.shared.device(),
                aligned_w,
                aligned_h,
                is_10bit,
            )?));
        }
        let pool = Arc::clone(self.pool.as_ref().expect("ring pool initialized"));
        let Some(slot_index) = acquire_ring_slot(&pool, cancel) else {
            return Ok(None);
        };
        let slot = &pool.slots[slot_index];
        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: aligned_w,
            bottom: aligned_h,
            back: 1,
        };
        {
            let _guard = self.shared.device_lock().lock();
            unsafe {
                self.shared.context().CopySubresourceRegion(
                    &slot.texture,
                    0,
                    0,
                    0,
                    0,
                    src_texture,
                    array_slice,
                    Some(&src_box),
                );
            }
        }
        let lease = Arc::new(D3d11RingSlotLease {
            pool: Arc::clone(&pool),
            slot_index,
        });
        Ok(Some(Arc::new(D3d11ZeroCopyFrame {
            inner: D3d11ZeroCopyInner::RingSlot { lease },
            tex_width: aligned_w,
            tex_height: aligned_h,
            is_10bit,
        })))
    }

    pub fn wake_waiters(&self) {
        if let Some(pool) = &self.pool {
            pool.slot_available.notify_all();
        }
    }
}

struct D3d11RingSlotLease {
    pool: Arc<RingPoolInner>,
    slot_index: usize,
}

impl Drop for D3d11RingSlotLease {
    fn drop(&mut self) {
        let mut free = self
            .pool
            .free_indices
            .lock()
            .expect("d3d11 ring free list poisoned");
        free.push(self.slot_index);
        self.pool.slot_available.notify_one();
    }
}

enum D3d11ZeroCopyInner {
    /// B-2 一次経路: デコーダ `Texture2DArray` スライスを GPU コピー 0 回で直接 SRV サンプルする。
    /// SRV は `FirstArraySlice = slice, ArraySize = 1` で生成しフレーム／デコーダの `Arc` 寿命に
    /// 紐付けるため、解放と同時に `Texture2DArray` 参照も破棄される。
    DirectArraySlice {
        srvs: Arc<DirectArraySrvs>,
        _owner: Arc<dyn Any + Send + Sync>,
    },
    /// B-1 自動退避経路: 同一デバイス内 `K = 4` 独立リングスロットをサンプルする。
    RingSlot { lease: Arc<D3d11RingSlotLease> },
}

/// D3D11VA ゼロコピーフレーム（`model::GpuVideoFrameHandle` の Windows 具象実装）。
pub struct D3d11ZeroCopyFrame {
    inner: D3d11ZeroCopyInner,
    tex_width: u32,
    tex_height: u32,
    is_10bit: bool,
}

// SAFETY: 内部の `ID3D11Texture2D` と `Arc` はスレッド安全に共有・解放できる。
unsafe impl Send for D3d11ZeroCopyFrame {}
unsafe impl Sync for D3d11ZeroCopyFrame {}

impl std::fmt::Debug for D3d11ZeroCopyFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D3d11ZeroCopyFrame")
            .field("tex_width", &self.tex_width)
            .field("tex_height", &self.tex_height)
            .field("is_10bit", &self.is_10bit)
            .finish()
    }
}

impl D3d11ZeroCopyFrame {
    /// B-2 一次経路: FFmpeg `AVFrame` の所有権 (`owner`) と共有 SRV を保持したまま
    /// `Texture2DArray` スライスを包む。
    pub fn from_direct_array_slice(
        texture: &ID3D11Texture2D,
        srvs: Arc<DirectArraySrvs>,
        is_10bit: bool,
        owner: Arc<dyn Any + Send + Sync>,
    ) -> Self {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        Self {
            inner: D3d11ZeroCopyInner::DirectArraySlice {
                srvs,
                _owner: owner,
            },
            tex_width: desc.Width.max(1),
            tex_height: desc.Height.max(1),
            is_10bit,
        }
    }
}

impl GpuVideoFrameHandle for D3d11ZeroCopyFrame {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn is_10bit(&self) -> bool {
        self.is_10bit
    }
}

const YUV_VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/yuv_vs.cso"));
const YUV_PS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/yuv_ps.cso"));
const YUV_PS_ARRAY_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/yuv_ps_array.cso"));
const HDR_PEAK_CS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hdr_peak_cs.cso"));
const HDR_PEAK_ARRAY_CS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/hdr_peak_array_cs.cso"));
const OVERLAY_VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay_vs.cso"));
const OVERLAY_PS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay_ps.cso"));

struct OverlayGpuResource {
    width: u32,
    height: u32,
    texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    uploaded_revision: u64,
}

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

/// 非ブロッキング GPU ピーク輝度計測の返却値。
/// - `exact_for_frame`: 呼び出し対象フレーム（`frame_id` と `timeline_generation` 一致）の計測結果。
///   フレームキャッシュ（`TimedYuv420Frame::set_measured_peak_nits`）にはこの値のみを書き込む。
/// - `display_peak_nits`: 今回描画に使う表示用ピーク値。対象フレーム自身が完了していれば `exact_for_frame`、
///   未完了なら同一世代内の直近完了値（連続再生時の 1 フレーム遅延近似）を返す。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AsyncPeakMeasurement {
    pub exact_for_frame: Option<f64>,
    pub display_peak_nits: Option<f64>,
}

#[derive(Clone, Copy)]
struct PendingPeakReadback {
    metadata: VideoColorMetadata,
    bit_depth: u8,
    frame_id: u64,
    timeline_generation: (u64, u64, u64),
}

struct PeakAsyncReadbackState {
    write_slot: usize,
    pending: [Option<PendingPeakReadback>; 2],
    last_peak_nits: Option<f64>,
    last_generation: Option<(u64, u64, u64)>,
}

/// D3D11 単一デバイス上でオフスクリーン描画と DXGI Flip-Model 窓描画を担う描画器。
/// すべての `ID3D11DeviceContext` 操作は `device_lock` で直列化し、
/// Step 3 の FFmpeg D3D11VA ゼロコピー共有デバイスと同一ロックを共用する。
pub struct GpuYuvRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    device_lock: Arc<ReentrantDeviceLock>,
    adapter_luid: LUID,
    is_warp: bool,
    supports_zero_copy: bool,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    ps_array: ID3D11PixelShader,
    cs_peak: ID3D11ComputeShader,
    cs_peak_array: ID3D11ComputeShader,
    overlay_vs: ID3D11VertexShader,
    overlay_ps: ID3D11PixelShader,
    overlay_cb: ID3D11Buffer,
    overlay_blend_state: ID3D11BlendState,
    sampler: ID3D11SamplerState,
    color_cb: ID3D11Buffer,
    array_cb: ID3D11Buffer,
    peak_uav_buf: ID3D11Buffer,
    peak_uav: ID3D11UnorderedAccessView,
    peak_staging_buf: ID3D11Buffer,
    peak_async_staging_bufs: [ID3D11Buffer; 2],
    peak_async_state: Mutex<PeakAsyncReadbackState>,
    last_uniform_bytes: Mutex<Option<[u8; 48]>>,
    last_array_cb: Mutex<Option<[u32; 4]>>,
    last_overlay_cb: Mutex<Option<[u32; 4]>>,
    overlay_resource: Mutex<Option<OverlayGpuResource>>,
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

    /// ウィンドウの表示先モニター変化後に DXGI 出力の HDR 対応状況を再取得する。
    pub fn refresh_capabilities(&mut self, renderer: &GpuYuvRenderer) {
        self.capabilities = probe_surface_capabilities(&renderer.device, &self.swap_chain);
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
        let dxgi_cs = surface_color_space_to_dxgi(color_space).ok_or_else(|| {
            YtbError::Render(format!(
                "DXGI 非対応の色空間が指定されました: {color_space:?}"
            ))
        })?;
        let width = width.max(1);
        let height = height.max(1);
        let is_hdr_target =
            format != RenderTargetFormat::Bgra8Unorm || color_space != SurfaceColorSpaceKind::Srgb;
        let _guard = renderer.device_lock.lock();
        self.rtv = None;
        unsafe {
            renderer.context.OMSetRenderTargets(None, None);
            renderer.context.Flush();
            let resize_result = self.swap_chain.ResizeBuffers(
                2,
                width,
                height,
                render_target_format_to_dxgi(format),
                windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(
                    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0,
                ),
            );
            let hdr_failure = match resize_result {
                Err(err) if is_hdr_target => {
                    Some(format!("DXGI HDR ResizeBuffers({format:?}) 失敗: {err}"))
                }
                Err(err) => {
                    return Err(YtbError::Render(format!("DXGI ResizeBuffers 失敗: {err}")));
                }
                Ok(()) => {
                    let cs_supported = self
                        .swap_chain
                        .CheckColorSpaceSupport(dxgi_cs)
                        .map(|flags| {
                            (flags & (DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32))
                                != 0
                        })
                        .unwrap_or(false);
                    let set_cs_result = if cs_supported {
                        self.swap_chain.SetColorSpace1(dxgi_cs)
                    } else {
                        Err(windows::core::Error::from_win32())
                    };
                    match set_cs_result {
                        Err(err) if is_hdr_target => Some(format!(
                            "DXGI HDR SetColorSpace1({color_space:?}) 失敗: {err}"
                        )),
                        _ => None,
                    }
                }
            };
            if let Some(reason) = hdr_failure {
                // 失敗した HDR 候補を capabilities から除外して毎フレームの再試行スラッシングを防ぎ、
                // SDR Bgra8Unorm へロールバックして RTV を復旧する。
                remove_surface_capability(&mut self.capabilities, format, color_space);
                let _ = self.swap_chain.ResizeBuffers(
                    2,
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(
                        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0,
                    ),
                );
                let _ = self
                    .swap_chain
                    .SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                if let Ok(rtv) = create_back_buffer_rtv(&renderer.device, &self.swap_chain) {
                    self.rtv = Some(rtv);
                }
                self.width = width;
                self.height = height;
                self.format = RenderTargetFormat::Bgra8Unorm;
                self.color_space = SurfaceColorSpaceKind::Srgb;
                return Err(YtbError::Render(format!("{reason} のため SDR へ退避")));
            }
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
        let swap_chain1 =
            unsafe { factory.CreateSwapChainForHwnd(&renderer.device, hwnd, &desc, None, None) }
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
        let capabilities = probe_surface_capabilities(&renderer.device, &swap_chain);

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
        let (device, context, adapter_luid, is_warp, supports_zero_copy) =
            create_d3d11_device(adapter)?;
        Self::from_device_parts(device, context, adapter_luid, is_warp, supports_zero_copy)
    }

    #[cfg(test)]
    fn new_headless_warp() -> Result<Self, YtbError> {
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

        let mut overlay_vs = None;
        unsafe { device.CreateVertexShader(OVERLAY_VS_DXBC, None, Some(&mut overlay_vs)) }
            .map_err(|e| YtbError::Render(format!("CreateVertexShader(overlay) 失敗: {e}")))?;
        let overlay_vs =
            overlay_vs.ok_or_else(|| YtbError::Render("VertexShader(overlay) が null です".into()))?;

        let mut overlay_ps = None;
        unsafe { device.CreatePixelShader(OVERLAY_PS_DXBC, None, Some(&mut overlay_ps)) }
            .map_err(|e| YtbError::Render(format!("CreatePixelShader(overlay) 失敗: {e}")))?;
        let overlay_ps =
            overlay_ps.ok_or_else(|| YtbError::Render("PixelShader(overlay) が null です".into()))?;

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
        unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler)) }
            .map_err(|e| YtbError::Render(format!("CreateSamplerState 失敗: {e}")))?;
        let sampler =
            sampler.ok_or_else(|| YtbError::Render("SamplerState が null です".into()))?;

        let color_cb = create_dynamic_cbuffer(&device, 48)?;
        let array_cb = create_dynamic_cbuffer(&device, 16)?;
        let overlay_cb = create_dynamic_cbuffer(&device, 16)?;
        let (peak_uav_buf, peak_uav, peak_staging_buf, peak_async_staging_bufs) =
            create_peak_compute_buffers(&device)?;

        Ok(Self {
            device,
            context,
            device_lock: Arc::new(ReentrantDeviceLock::new()),
            adapter_luid,
            is_warp,
            supports_zero_copy,
            vs,
            ps,
            ps_array,
            cs_peak,
            cs_peak_array,
            overlay_vs,
            overlay_ps,
            overlay_cb,
            overlay_blend_state,
            sampler,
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
            overlay_resource: Mutex::new(None),
            plane_resources: Mutex::new(HashMap::new()),
        })
    }

    /// WARP ソフトウェアアダプター上で動作しているかを返す。
    pub fn is_warp(&self) -> bool {
        self.is_warp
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
        }
    }

    /// `hdr-compute-peak=yes` 時、GPU ゼロコピーフレームの可視 Y 平面最大輝度を
    /// `cs_5_0`（4×4 ストライド `groupshared` + `InterlockedMax`）で同期計測して cd/m^2 で返す。
    /// 単一フレームの厳密値が必要なオフスクリーン撮影およびテスト用途向け。
    pub fn measure_gpu_peak_nits(
        &self,
        frame: &Yuv420Frame,
        metadata: &VideoColorMetadata,
    ) -> Option<f64> {
        if !metadata.is_hdr() {
            return None;
        }
        let gpu = frame
            .gpu_frame
            .as_ref()
            .and_then(|handle| handle.as_any().downcast_ref::<D3d11ZeroCopyFrame>())?;
        let _guard = self.device_lock.lock();
        self.dispatch_peak_compute_locked(frame, gpu, &self.peak_staging_buf)?;
        let max_quantized = unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(
                    &self.peak_staging_buf,
                    0,
                    D3D11_MAP_READ,
                    0,
                    Some(&mut mapped),
                )
                .ok()?;
            let value = *(mapped.pData as *const u32);
            self.context.Unmap(&self.peak_staging_buf, 0);
            value
        };
        quantized_peak_to_nits(max_quantized, metadata, frame.bit_depth)
    }

    /// 連続再生の描画ループ向け: 2 スロットのピンポンステージングバッファと
    /// `D3D11_MAP_FLAG_DO_NOT_WAIT` で 1 フレーム遅延の非ブロッキングピーク輝度計測を行う。
    /// `device_lock` 保持中の GPU 完了待ちストールを回避しつつ、
    /// `frame_id` と `timeline_generation`（再生世代・シーク世代・伝達特性エポック）で完了結果を紐付けることで
    /// シーク直後・一時停止中・HDR↔SDR/PQ↔HLG 切替時に別シーンのピーク値が持ち越されるのを防ぐ。
    pub fn measure_gpu_peak_nits_async(
        &self,
        frame: &Yuv420Frame,
        metadata: &VideoColorMetadata,
        frame_id: u64,
        timeline_generation: (u64, u64, u64),
    ) -> AsyncPeakMeasurement {
        if !metadata.is_hdr() {
            let mut state = self
                .peak_async_state
                .lock()
                .expect("d3d11 peak async state poisoned");
            state.last_peak_nits = None;
            state.last_generation = Some(timeline_generation);
            return AsyncPeakMeasurement::default();
        }
        let Some(gpu) = frame
            .gpu_frame
            .as_ref()
            .and_then(|handle| handle.as_any().downcast_ref::<D3d11ZeroCopyFrame>())
        else {
            return AsyncPeakMeasurement::default();
        };
        let _guard = self.device_lock.lock();
        let mut state = self
            .peak_async_state
            .lock()
            .expect("d3d11 peak async state poisoned");
        if state.last_generation != Some(timeline_generation) {
            // シークまたはファイル切替で世代が変わったら旧世代の近似ピーク値を破棄する。
            state.last_peak_nits = None;
            state.last_generation = Some(timeline_generation);
        }
        let write_idx = state.write_slot;
        let read_idx = 1 - write_idx;
        let mut still_drawing = false;
        let mut exact_for_frame = None;
        // 古いスロット（write_idx = 2 フレーム前）→ 新しいスロット（read_idx = 1 フレーム前）の順で
        // 非ブロッキング回収し、両方完了していても常に最新フレームのピーク値が last_peak_nits に残るようにする。
        for idx in [write_idx, read_idx] {
            if let Some(pending) = state.pending[idx] {
                unsafe {
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    if self
                        .context
                        .Map(
                            &self.peak_async_staging_bufs[idx],
                            0,
                            D3D11_MAP_READ,
                            D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                            Some(&mut mapped),
                        )
                        .is_ok()
                    {
                        let value = *(mapped.pData as *const u32);
                        self.context.Unmap(&self.peak_async_staging_bufs[idx], 0);
                        state.pending[idx] = None;
                        if pending.timeline_generation == timeline_generation {
                            if let Some(nits) =
                                quantized_peak_to_nits(value, &pending.metadata, pending.bit_depth)
                            {
                                state.last_peak_nits = Some(nits);
                                if pending.frame_id == frame_id {
                                    exact_for_frame = Some(nits);
                                }
                            }
                        }
                    } else {
                        still_drawing = true;
                    }
                }
            }
        }
        if still_drawing {
            // Present を伴わないヘッドレス呼び出しでもコマンドが GPU へ確実に送信されるよう非同期 Flush する。
            unsafe { self.context.Flush() };
        }
        let already_in_flight = state.pending.iter().any(|slot| {
            slot.is_some_and(|pending| {
                pending.frame_id == frame_id && pending.timeline_generation == timeline_generation
            })
        });
        if exact_for_frame.is_none()
            && !already_in_flight
            && state.pending[write_idx].is_none()
            && self
                .dispatch_peak_compute_locked(frame, gpu, &self.peak_async_staging_bufs[write_idx])
                .is_some()
        {
            state.pending[write_idx] = Some(PendingPeakReadback {
                metadata: *metadata,
                bit_depth: frame.bit_depth,
                frame_id,
                timeline_generation,
            });
            state.write_slot = read_idx;
        }
        AsyncPeakMeasurement {
            exact_for_frame,
            display_peak_nits: exact_for_frame.or(state.last_peak_nits),
        }
    }

    fn dispatch_peak_compute_locked(
        &self,
        frame: &Yuv420Frame,
        gpu: &D3d11ZeroCopyFrame,
        staging_buf: &ID3D11Buffer,
    ) -> Option<()> {
        let (y_srv, is_array, array_slice) = match &gpu.inner {
            D3d11ZeroCopyInner::DirectArraySlice { srvs, .. } => (srvs.0.clone(), true, 0),
            D3d11ZeroCopyInner::RingSlot { lease } => {
                let slot = &lease.pool.slots[lease.slot_index];
                (slot.y_srv.clone(), false, 0)
            }
        };
        // `peak_sample_scale` を `array_cb` (b1) で渡すため `color_cb` (b0) の差分キャッシュを壊さない。
        self.update_array_cb_if_changed_locked(
            array_slice,
            frame.width,
            frame.height,
            frame.sample_scale(),
        )
        .ok()?;
        let groups_x = frame.width.div_ceil(4).div_ceil(16).max(1);
        let groups_y = frame.height.div_ceil(4).div_ceil(16).max(1);
        unsafe {
            self.context
                .ClearUnorderedAccessViewUint(&self.peak_uav, &[0, 0, 0, 0]);
            self.context.CSSetShader(
                if is_array {
                    &self.cs_peak_array
                } else {
                    &self.cs_peak
                },
                None,
            );
            self.context
                .CSSetConstantBuffers(1, Some(&[Some(self.array_cb.clone())]));
            self.context.CSSetShaderResources(0, Some(&[Some(y_srv)]));
            self.context
                .CSSetUnorderedAccessViews(0, 1, Some(&Some(self.peak_uav.clone())), None);
            self.context.Dispatch(groups_x, groups_y, 1);
            self.context.CSSetShaderResources(0, Some(&[None]));
            self.context
                .CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            self.context.CopyResource(staging_buf, &self.peak_uav_buf);
        }
        Some(())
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
        unsafe {
            self.device
                .CreateTexture2D(&rt_desc, None, Some(&mut rt_tex))
        }
        .map_err(|e| YtbError::Render(format!("offscreen RT 作成失敗: {e}")))?;
        let rt_tex = rt_tex.ok_or_else(|| YtbError::Render("offscreen RT が null です".into()))?;
        let mut rtv = None;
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
        unsafe {
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
        }
        .map_err(|e| YtbError::Render(format!("staging テクスチャ作成失敗: {e}")))?;
        let staging_tex =
            staging_tex.ok_or_else(|| YtbError::Render("staging テクスチャが null です".into()))?;

        let _guard = self.device_lock.lock();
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
        self.clear_surface_with_overlay(surface, None)
    }

    /// 窓サーフェスを黒でクリアし、必要なら上端オーバーレイを合成して 1 フレーム提示する。
    pub fn clear_surface_with_overlay(
        &self,
        surface: &D3d11WindowSurface,
        overlay: Option<OverlayQuad<'_>>,
    ) -> SurfaceDrawResult {
        if !surface.waitable_object.is_invalid() {
            unsafe {
                WaitForSingleObjectEx(surface.waitable_object, 100, false);
            }
        }
        let Some(rtv) = surface.rtv.as_ref() else {
            return SurfaceDrawResult::Outdated;
        };
        let draw_result = {
            let _guard = self.device_lock.lock();
            unsafe {
                self.context
                    .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            if let Some(quad) = overlay {
                let output_kind = surface_output_kind(surface.format, surface.color_space);
                self.draw_overlay_locked(quad, rtv, surface.width, surface.height, output_kind)
            } else {
                Ok(())
            }
        };
        if let Err(error) = draw_result {
            return SurfaceDrawResult::Failed(error.to_string());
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
        self.render_to_surface_with_options_and_overlay(surface, frame, options, None)
    }

    /// 窓サーフェスへ YUV420 フレームを描画し、必要なら同一ロック内で上端オーバーレイを 1 パス合成して提示する。
    pub fn render_to_surface_with_options_and_overlay(
        &self,
        surface: &D3d11WindowSurface,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        overlay: Option<OverlayQuad<'_>>,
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
        let viewport = aspect_viewport(surface.width, surface.height, frame.display_aspect_ratio());
        let draw_result = {
            let _guard = self.device_lock.lock();
            self.draw_frame_locked(frame, options, rtv, surface.width, surface.height, viewport)
                .and_then(|()| {
                    if let Some(quad) = overlay {
                        self.draw_overlay_locked(
                            quad,
                            rtv,
                            surface.width,
                            surface.height,
                            options.output_kind(),
                        )
                    } else {
                        Ok(())
                    }
                })
        };
        if let Err(error) = draw_result {
            return SurfaceDrawResult::Failed(error.to_string());
        }
        present_swap_chain(&surface.swap_chain)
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
        overlay: Option<OverlayQuad<'_>>,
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
        unsafe {
            self.device
                .CreateTexture2D(&rt_desc, None, Some(&mut rt_tex))
        }
        .map_err(|e| YtbError::Render(format!("overlay test RT 作成失敗: {e}")))?;
        let rt_tex =
            rt_tex.ok_or_else(|| YtbError::Render("overlay test RT が null です".into()))?;
        let mut rtv = None;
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
        unsafe {
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
        }
        .map_err(|e| YtbError::Render(format!("overlay test staging 作成失敗: {e}")))?;
        let staging_tex = staging_tex
            .ok_or_else(|| YtbError::Render("overlay test staging が null です".into()))?;

        let _guard = self.device_lock.lock();
        if let Some(f) = frame {
            self.draw_frame_locked(f, options, &rtv, output_width, output_height, None)?;
        } else {
            unsafe {
                self.context
                    .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
        }
        if let Some(quad) = overlay {
            self.draw_overlay_locked(
                quad,
                &rtv,
                output_width,
                output_height,
                overlay_output_kind,
            )?;
        }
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

    fn draw_overlay_locked(
        &self,
        quad: OverlayQuad<'_>,
        rtv: &ID3D11RenderTargetView,
        target_width: u32,
        target_height: u32,
        output_kind: u32,
    ) -> Result<(), YtbError> {
        if quad.width == 0 || quad.height == 0 || target_width == 0 || target_height == 0 {
            return Ok(());
        }
        let expected_bytes = quad.width as usize * quad.height as usize * 4;
        if quad.rgba.len() < expected_bytes {
            return Err(YtbError::InvalidInput(
                "オーバーレイ RGBA バッファ長が不足しています".into(),
            ));
        }

        let srv = self.upload_overlay_texture_locked(quad)?;
        let bar_height_ndc = (2.0 * (quad.height as f32 / target_height as f32)).clamp(0.0, 2.0);
        self.update_overlay_cb_if_changed_locked(bar_height_ndc, output_kind)?;

        let vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: target_width as f32,
            Height: target_height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            self.context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.context
                .OMSetBlendState(&self.overlay_blend_state, None, 0xffffffff);
            self.context.RSSetViewports(Some(&[vp]));
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.IASetInputLayout(None);
            self.context.VSSetShader(&self.overlay_vs, None);
            self.context
                .VSSetConstantBuffers(2, Some(&[Some(self.overlay_cb.clone())]));
            self.context.PSSetShader(&self.overlay_ps, None);
            self.context
                .PSSetConstantBuffers(2, Some(&[Some(self.overlay_cb.clone())]));
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context.PSSetShaderResources(0, Some(&[Some(srv)]));
            self.context.Draw(6, 0);
            self.context.PSSetShaderResources(0, Some(&[None]));
            self.context.OMSetBlendState(None, None, 0xffffffff);
            self.context.OMSetRenderTargets(None, None);
        }
        Ok(())
    }

    fn upload_overlay_texture_locked(
        &self,
        quad: OverlayQuad<'_>,
    ) -> Result<ID3D11ShaderResourceView, YtbError> {
        let mut slot = self
            .overlay_resource
            .lock()
            .expect("d3d11 overlay resource poisoned");
        let needs_recreate = match slot.as_ref() {
            Some(res) => res.width != quad.width || res.height != quad.height,
            None => true,
        };
        if needs_recreate {
            let (texture, srv) = create_dynamic_plane_texture(
                &self.device,
                quad.width,
                quad.height,
                DXGI_FORMAT_R8G8B8A8_UNORM,
            )?;
            *slot = Some(OverlayGpuResource {
                width: quad.width,
                height: quad.height,
                texture,
                srv,
                uploaded_revision: 0,
            });
        }
        let res = slot
            .as_mut()
            .expect("d3d11 overlay resource must be initialized");
        if res.uploaded_revision != quad.revision || quad.revision == 0 {
            upload_dynamic_texture(
                &self.context,
                &res.texture,
                quad.rgba,
                quad.width as usize * 4,
                quad.height as usize,
            )?;
            res.uploaded_revision = quad.revision;
        }
        Ok(res.srv.clone())
    }

    fn update_overlay_cb_if_changed_locked(
        &self,
        bar_height_ndc: f32,
        output_kind: u32,
    ) -> Result<(), YtbError> {
        let data = [bar_height_ndc.to_bits(), output_kind, 0, 0];
        let mut last = self
            .last_overlay_cb
            .lock()
            .expect("d3d11 overlay_cb cache poisoned");
        if *last == Some(data) {
            return Ok(());
        }
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(
                    &self.overlay_cb,
                    0,
                    D3D11_MAP_WRITE_DISCARD,
                    0,
                    Some(&mut mapped),
                )
                .map_err(|e| YtbError::Render(format!("OverlayParams Map 失敗: {e}")))?;
            std::ptr::copy_nonoverlapping(data.as_ptr() as *const u8, mapped.pData as *mut u8, 16);
            self.context.Unmap(&self.overlay_cb, 0);
        }
        *last = Some(data);
        Ok(())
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
        if let Some(gpu_handle) = frame.gpu_frame.as_ref() {
            let gpu = gpu_handle
                .as_any()
                .downcast_ref::<D3d11ZeroCopyFrame>()
                .ok_or_else(|| YtbError::Render("未知の GPU フレームハンドルです".into()))?;
            return self.draw_gpu_frame_locked(
                frame,
                gpu,
                options,
                rtv,
                target_width,
                target_height,
                viewport,
            );
        }
        let uniform =
            options.uniform_bytes(frame.bit_depth, frame.sample_scale(), frame.plane_layout);
        self.update_color_cb_if_changed_locked(uniform)?;

        let (y_srv, u_srv, v_srv) = self.upload_cpu_planes_locked(frame)?;
        let vp = make_viewport(target_width, target_height, viewport);
        let needs_clear = !viewport_covers_target(&vp, target_width, target_height);
        unsafe {
            if needs_clear {
                self.context
                    .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            self.context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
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

    #[allow(clippy::too_many_arguments)]
    fn draw_gpu_frame_locked(
        &self,
        frame: &Yuv420Frame,
        gpu: &D3d11ZeroCopyFrame,
        options: &RenderColorOptions,
        rtv: &ID3D11RenderTargetView,
        target_width: u32,
        target_height: u32,
        viewport: Option<(f32, f32, f32, f32)>,
    ) -> Result<(), YtbError> {
        let uv_max_x = (frame.width as f32 / gpu.tex_width.max(1) as f32).clamp(0.0, 1.0);
        let uv_max_y = (frame.height as f32 / gpu.tex_height.max(1) as f32).clamp(0.0, 1.0);
        let uniform = options.uniform_bytes_with_uv_max(
            frame.bit_depth,
            frame.sample_scale(),
            Yuv420PlaneLayout::SemiPlanar2,
            uv_max_x,
            uv_max_y,
        );
        self.update_color_cb_if_changed_locked(uniform)?;
        let vp = make_viewport(target_width, target_height, viewport);
        let needs_clear = !viewport_covers_target(&vp, target_width, target_height);

        match &gpu.inner {
            D3d11ZeroCopyInner::DirectArraySlice { srvs, .. } => {
                let (y_srv, uv_srv) = (srvs.0.clone(), srvs.1.clone());
                self.update_array_cb_if_changed_locked(
                    0,
                    frame.width,
                    frame.height,
                    frame.sample_scale(),
                )?;
                unsafe {
                    if needs_clear {
                        self.context
                            .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
                    }
                    self.context
                        .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                    self.context.RSSetViewports(Some(&[vp]));
                    self.context
                        .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                    self.context.IASetInputLayout(None);
                    self.context.VSSetShader(&self.vs, None);
                    self.context.PSSetShader(&self.ps_array, None);
                    self.context.PSSetConstantBuffers(
                        0,
                        Some(&[Some(self.color_cb.clone()), Some(self.array_cb.clone())]),
                    );
                    self.context
                        .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                    self.context
                        .PSSetShaderResources(0, Some(&[Some(y_srv), Some(uv_srv)]));
                    self.context.Draw(3, 0);
                    self.context.PSSetShaderResources(0, Some(&[None, None]));
                    self.context.OMSetRenderTargets(None, None);
                }
            }
            D3d11ZeroCopyInner::RingSlot { lease } => {
                let slot = &lease.pool.slots[lease.slot_index];
                unsafe {
                    if needs_clear {
                        self.context
                            .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
                    }
                    self.context
                        .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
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
                    self.context.PSSetShaderResources(
                        0,
                        Some(&[Some(slot.y_srv.clone()), Some(slot.uv_srv.clone()), None]),
                    );
                    self.context.Draw(3, 0);
                    self.context
                        .PSSetShaderResources(0, Some(&[None, None, None]));
                    self.context.OMSetRenderTargets(None, None);
                }
            }
        }
        Ok(())
    }

    fn update_array_cb_if_changed_locked(
        &self,
        array_slice: u32,
        src_width: u32,
        src_height: u32,
        peak_sample_scale: f32,
    ) -> Result<(), YtbError> {
        let data = [
            array_slice,
            src_width,
            src_height,
            peak_sample_scale.to_bits(),
        ];
        let mut last = self
            .last_array_cb
            .lock()
            .expect("d3d11 array_cb cache poisoned");
        if *last == Some(data) {
            return Ok(());
        }
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(
                    &self.array_cb,
                    0,
                    D3D11_MAP_WRITE_DISCARD,
                    0,
                    Some(&mut mapped),
                )
                .map_err(|e| YtbError::Render(format!("ArraySliceParams Map 失敗: {e}")))?;
            std::ptr::copy_nonoverlapping(data.as_ptr() as *const u8, mapped.pData as *mut u8, 16);
            self.context.Unmap(&self.array_cb, 0);
        }
        *last = Some(data);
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
                .Map(
                    &self.color_cb,
                    0,
                    D3D11_MAP_WRITE_DISCARD,
                    0,
                    Some(&mut mapped),
                )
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

fn is_software_adapter(desc: &windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_DESC1) -> bool {
    const MICROSOFT_VENDOR_ID: u32 = 0x1414;
    (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0
        || desc.VendorId == MICROSOFT_VENDOR_ID
}

fn pick_hardware_adapter(factory: &IDXGIFactory2) -> Option<IDXGIAdapter1> {
    let mut index = 0_u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        index += 1;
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
    let adapter = unsafe { dxgi_device.GetAdapter() }.ok()?;
    let adapter1: IDXGIAdapter1 = adapter.cast().ok()?;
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

fn probe_surface_capabilities(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain3,
) -> SurfaceCapabilitiesInfo {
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
        // B8G8R8A8_UNORM スワップチェーン上で CheckColorSpaceSupport を呼ぶと常に HDR 非対応が返るため、
        // ここでは出力の HDR 状態とデバイスの表示・RT フォーマット対応で候補登録し、
        // 実際の色空間切替可否は ResizeBuffers 後の reconfigure 内で検証・フォールバックする。
        let required =
            (D3D11_FORMAT_SUPPORT_DISPLAY.0 | D3D11_FORMAT_SUPPORT_RENDER_TARGET.0) as u32;
        let format_supported = |fmt: DXGI_FORMAT| -> bool {
            unsafe { device.CheckFormatSupport(fmt) }
                .map(|flags| (flags & required) == required)
                .unwrap_or(false)
        };
        if format_supported(DXGI_FORMAT_R10G10B10A2_UNORM) {
            format_capabilities.push(SurfaceFormatCapability {
                format: RenderTargetFormat::Rgb10a2Unorm,
                color_spaces: vec![SurfaceColorSpaceKind::Srgb, SurfaceColorSpaceKind::Bt2100Pq],
            });
        }
        if format_supported(DXGI_FORMAT_R16G16B16A16_FLOAT) {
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

fn create_dynamic_cbuffer(
    device: &ID3D11Device,
    byte_width: u32,
) -> Result<ID3D11Buffer, YtbError> {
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
    unsafe { device.CreateShaderResourceView(&texture, Some(&srv_desc), Some(&mut srv)) }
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

fn surface_color_space_to_dxgi(
    color_space: SurfaceColorSpaceKind,
) -> Option<DXGI_COLOR_SPACE_TYPE> {
    match color_space {
        SurfaceColorSpaceKind::Srgb => Some(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709),
        SurfaceColorSpaceKind::Bt2100Pq => Some(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020),
        // DXGI の RGB スワップチェーンに HLG 専用色空間はないため PQ への誤写像を禁止する。
        SurfaceColorSpaceKind::Bt2100Hlg => None,
        SurfaceColorSpaceKind::ExtendedSrgbLinear => Some(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709),
    }
}

fn remove_surface_capability(
    capabilities: &mut SurfaceCapabilitiesInfo,
    format: RenderTargetFormat,
    color_space: SurfaceColorSpaceKind,
) {
    for entry in &mut capabilities.format_capabilities {
        if entry.format == format {
            entry.color_spaces.retain(|cs| *cs != color_space);
        }
    }
    capabilities
        .format_capabilities
        .retain(|entry| !entry.color_spaces.is_empty());
}

fn viewport_covers_target(vp: &D3D11_VIEWPORT, target_width: u32, target_height: u32) -> bool {
    vp.TopLeftX <= 0.0
        && vp.TopLeftY <= 0.0
        && (vp.TopLeftX + vp.Width) >= target_width as f32
        && (vp.TopLeftY + vp.Height) >= target_height as f32
}

fn quantized_peak_to_nits(
    max_quantized: u32,
    metadata: &VideoColorMetadata,
    bit_depth: u8,
) -> Option<f64> {
    let normalized_max = (f64::from(max_quantized) / 65535.0).clamp(0.0, 1.0);
    let encoded = normalized_luma(normalized_max, metadata.range, bit_depth);
    match metadata.transfer {
        HdrTransfer::Sdr => None,
        HdrTransfer::Pq => Some(pq_eotf_nits(encoded)),
        HdrTransfer::Hlg => Some(hlg_inverse_oetf(encoded) * 1000.0),
    }
}

fn make_viewport(
    target_width: u32,
    target_height: u32,
    viewport: Option<(f32, f32, f32, f32)>,
) -> D3D11_VIEWPORT {
    match viewport {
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
    }
}

fn create_peak_compute_buffers(
    device: &ID3D11Device,
) -> Result<
    (
        ID3D11Buffer,
        ID3D11UnorderedAccessView,
        ID3D11Buffer,
        [ID3D11Buffer; 2],
    ),
    YtbError,
> {
    let uav_desc = D3D11_BUFFER_DESC {
        ByteWidth: 4,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
        StructureByteStride: 0,
    };
    let mut uav_buf = None;
    unsafe { device.CreateBuffer(&uav_desc, None, Some(&mut uav_buf)) }
        .map_err(|e| YtbError::Render(format!("HDR peak UAV buffer 作成失敗: {e}")))?;
    let uav_buf = uav_buf.ok_or_else(|| YtbError::Render("HDR peak UAV buffer が null".into()))?;

    let view_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D11_BUFFER_UAV {
                FirstElement: 0,
                NumElements: 1,
                Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32,
            },
        },
    };
    let mut uav = None;
    unsafe { device.CreateUnorderedAccessView(&uav_buf, Some(&view_desc), Some(&mut uav)) }
        .map_err(|e| YtbError::Render(format!("HDR peak UAV 作成失敗: {e}")))?;
    let uav = uav.ok_or_else(|| YtbError::Render("HDR peak UAV が null".into()))?;

    let create_staging = || -> Result<ID3D11Buffer, YtbError> {
        let staging_desc = D3D11_BUFFER_DESC {
            ByteWidth: 4,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut staging_buf = None;
        unsafe { device.CreateBuffer(&staging_desc, None, Some(&mut staging_buf)) }
            .map_err(|e| YtbError::Render(format!("HDR peak staging buffer 作成失敗: {e}")))?;
        staging_buf.ok_or_else(|| YtbError::Render("HDR peak staging buffer が null".into()))
    };
    let staging_buf = create_staging()?;
    let async_buf0 = create_staging()?;
    let async_buf1 = create_staging()?;

    Ok((uav_buf, uav, staging_buf, [async_buf0, async_buf1]))
}

fn create_array_nv12_p010_srvs(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    array_slice: u32,
    is_10bit: bool,
) -> Result<(ID3D11ShaderResourceView, ID3D11ShaderResourceView), YtbError> {
    let (y_fmt, uv_fmt) = if is_10bit {
        (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM)
    } else {
        (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM)
    };
    let y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: y_fmt,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2DARRAY,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
                FirstArraySlice: array_slice,
                ArraySize: 1,
            },
        },
    };
    let uv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: uv_fmt,
        ..y_desc
    };
    let mut y_srv = None;
    unsafe { device.CreateShaderResourceView(texture, Some(&y_desc), Some(&mut y_srv)) }
        .map_err(|e| YtbError::Render(format!("DirectArray Y SRV 作成失敗: {e}")))?;
    let mut uv_srv = None;
    unsafe { device.CreateShaderResourceView(texture, Some(&uv_desc), Some(&mut uv_srv)) }
        .map_err(|e| YtbError::Render(format!("DirectArray UV SRV 作成失敗: {e}")))?;
    Ok((
        y_srv.ok_or_else(|| YtbError::Render("DirectArray Y SRV が null".into()))?,
        uv_srv.ok_or_else(|| YtbError::Render("DirectArray UV SRV が null".into()))?,
    ))
}

fn create_ring_pool(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    is_10bit: bool,
) -> Result<RingPoolInner, YtbError> {
    let (tex_fmt, y_fmt, uv_fmt) = if is_10bit {
        (
            DXGI_FORMAT_P010,
            DXGI_FORMAT_R16_UNORM,
            DXGI_FORMAT_R16G16_UNORM,
        )
    } else {
        (
            DXGI_FORMAT_NV12,
            DXGI_FORMAT_R8_UNORM,
            DXGI_FORMAT_R8G8_UNORM,
        )
    };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: tex_fmt,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let y_srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: y_fmt,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let uv_srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: uv_fmt,
        ..y_srv_desc
    };
    let mut slots = Vec::with_capacity(ZERO_COPY_RING_SLOTS);
    for _ in 0..ZERO_COPY_RING_SLOTS {
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| YtbError::Render(format!("ZeroCopy Ring Texture2D 作成失敗: {e}")))?;
        let texture =
            texture.ok_or_else(|| YtbError::Render("ZeroCopy Ring Texture2D が null".into()))?;
        let mut y_srv = None;
        unsafe { device.CreateShaderResourceView(&texture, Some(&y_srv_desc), Some(&mut y_srv)) }
            .map_err(|e| YtbError::Render(format!("ZeroCopy Ring Y SRV 作成失敗: {e}")))?;
        let mut uv_srv = None;
        unsafe { device.CreateShaderResourceView(&texture, Some(&uv_srv_desc), Some(&mut uv_srv)) }
            .map_err(|e| YtbError::Render(format!("ZeroCopy Ring UV SRV 作成失敗: {e}")))?;
        slots.push(RingSlotEntry {
            texture,
            y_srv: y_srv.ok_or_else(|| YtbError::Render("ZeroCopy Ring Y SRV が null".into()))?,
            uv_srv: uv_srv
                .ok_or_else(|| YtbError::Render("ZeroCopy Ring UV SRV が null".into()))?,
        });
    }
    let free_indices = (0..ZERO_COPY_RING_SLOTS).rev().collect();
    Ok(RingPoolInner {
        width,
        height,
        is_10bit,
        slots,
        free_indices: Mutex::new(free_indices),
        slot_available: Condvar::new(),
    })
}

fn acquire_ring_slot(pool: &RingPoolInner, cancel: &AtomicBool) -> Option<usize> {
    let mut free = pool
        .free_indices
        .lock()
        .expect("d3d11 ring free list poisoned");
    loop {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        if let Some(index) = free.pop() {
            return Some(index);
        }
        let (next, _) = pool
            .slot_available
            .wait_timeout(free, Duration::from_millis(5))
            .expect("d3d11 ring free list poisoned");
        free = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hdr::select_hdr_surface;

    #[test]
    fn remove_surface_capability_prunes_failed_hdr_candidate_and_falls_back() {
        let mut caps = SurfaceCapabilitiesInfo {
            format_capabilities: vec![
                SurfaceFormatCapability {
                    format: RenderTargetFormat::Bgra8Unorm,
                    color_spaces: vec![SurfaceColorSpaceKind::Srgb],
                },
                SurfaceFormatCapability {
                    format: RenderTargetFormat::Rgb10a2Unorm,
                    color_spaces: vec![
                        SurfaceColorSpaceKind::Srgb,
                        SurfaceColorSpaceKind::Bt2100Pq,
                    ],
                },
                SurfaceFormatCapability {
                    format: RenderTargetFormat::Rgba16Float,
                    color_spaces: vec![SurfaceColorSpaceKind::ExtendedSrgbLinear],
                },
            ],
        };
        let first = select_hdr_surface(&caps, HdrTransfer::Pq).expect("PQ 候補が選ばれること");
        assert_eq!(first.format, RenderTargetFormat::Rgb10a2Unorm);
        assert_eq!(first.color_space, SurfaceColorSpaceKind::Bt2100Pq);

        remove_surface_capability(&mut caps, first.format, first.color_space);
        let second = select_hdr_surface(&caps, HdrTransfer::Pq)
            .expect("次候補 Rgba16Float へフォールバック");
        assert_eq!(second.format, RenderTargetFormat::Rgba16Float);
        assert_eq!(
            second.color_space,
            SurfaceColorSpaceKind::ExtendedSrgbLinear
        );

        remove_surface_capability(&mut caps, second.format, second.color_space);
        assert!(select_hdr_surface(&caps, HdrTransfer::Pq).is_none());
    }

    #[test]
    fn viewport_covers_target_checks_right_and_bottom_edges_with_origin() {
        let full = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: 1920.0,
            Height: 1080.0,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        assert!(viewport_covers_target(&full, 1920, 1080));

        let shifted_left = D3D11_VIEWPORT {
            TopLeftX: -10.0,
            Width: 1920.0,
            ..full
        };
        assert!(!viewport_covers_target(&shifted_left, 1920, 1080));

        let letterboxed = D3D11_VIEWPORT {
            TopLeftY: 100.0,
            Height: 880.0,
            ..full
        };
        assert!(!viewport_covers_target(&letterboxed, 1920, 1080));
    }

    #[test]
    fn hlg_color_space_is_not_mismapped_to_pq() {
        assert!(surface_color_space_to_dxgi(SurfaceColorSpaceKind::Bt2100Hlg).is_none());
        assert!(surface_color_space_to_dxgi(SurfaceColorSpaceKind::Bt2100Pq).is_some());
        assert!(surface_color_space_to_dxgi(SurfaceColorSpaceKind::ExtendedSrgbLinear).is_some());
    }

    #[test]
    fn warp_device_reports_is_warp_and_disables_zero_copy() {
        let renderer = GpuYuvRenderer::new_headless_warp().expect("WARP renderer");
        assert!(
            renderer.is_warp(),
            "inspect_device_adapter が WARP をソフトウェアアダプタとして検出すること"
        );
        assert!(
            !renderer.shared_device_context().supports_zero_copy(),
            "WARP デバイスではゼロコピーが無効化されること"
        );
    }
}
