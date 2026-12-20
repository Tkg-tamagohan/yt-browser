use std::cell::Cell;

use windows::core::Interface;
use windows::Win32::Foundation::{
    CloseHandle, DXGI_STATUS_OCCLUDED, HANDLE, HWND, S_OK, WAIT_OBJECT_0,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11RenderTargetView, ID3D11Texture2D, D3D11_FORMAT_SUPPORT_DISPLAY,
    D3D11_FORMAT_SUPPORT_RENDER_TARGET,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_TYPE, DXGI_FORMAT,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutput6, IDXGISwapChain3, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_PRESENT, DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Threading::WaitForSingleObjectEx;

use super::super::SurfaceDrawResult;
use super::GpuYuvRenderer;
use crate::error::YtbError;
use crate::hdr::{
    RenderTargetFormat, SurfaceCapabilitiesInfo, SurfaceColorSpaceKind, SurfaceFormatCapability,
};

/// DXGI Flip-Model (`FLIP_DISCARD` + `FRAME_LATENCY_WAITABLE_OBJECT`) 窓サーフェス。
pub struct D3d11WindowSurface {
    pub(super) hwnd: HWND,
    pub(super) current_monitor: HMONITOR,
    pub(super) swap_chain: IDXGISwapChain3,
    pub(super) waitable_object: HANDLE,
    pub(super) frame_latency_acquired: Cell<bool>,
    pub(super) rtv: Option<ID3D11RenderTargetView>,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) format: RenderTargetFormat,
    pub(super) color_space: SurfaceColorSpaceKind,
    pub(super) capabilities: SurfaceCapabilitiesInfo,
}

// SAFETY: `D3d11WindowSurface` は winit 窓スレッドからのみ操作される。
unsafe impl Send for D3d11WindowSurface {}

impl Drop for D3d11WindowSurface {
    fn drop(&mut self) {
        self.rtv = None;
        if !self.waitable_object.is_invalid() {
            // SAFETY: `waitable_object` は `GetFrameLatencyWaitableObject` で所有権取得した有効な
            // Win32 ハンドルであり、`Drop` 時に 1 回だけ閉じて直後に無効値へクリアする。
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

    /// ウィンドウの表示先 `HMONITOR` が変化した場合のみ DXGI 出力の HDR 対応状況を再取得する。
    pub fn refresh_capabilities_if_monitor_changed(&mut self, renderer: &GpuYuvRenderer) -> bool {
        // SAFETY: `self.hwnd` は本サーフェス対象のウィンドウハンドル。戻り値 `HMONITOR` は OS 共有ハンドルで解放不要。
        let next_monitor = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
        if !should_refresh_for_monitor_change(
            self.current_monitor.0 as isize,
            next_monitor.0 as isize,
        ) {
            return false;
        }
        self.current_monitor = next_monitor;
        self.refresh_capabilities(renderer);
        true
    }

    /// `FRAME_LATENCY_WAITABLE_OBJECT` を非ブロッキング（0 ms）で取得試行する。
    /// `WAIT_OBJECT_0` の場合のみ `frame_latency_acquired` を `true` にして二重待機を防ぐ。
    pub fn try_acquire_frame_latency_slot(&self) -> bool {
        try_acquire_waitable_handle(self.waitable_object, &self.frame_latency_acquired)
    }

    /// `Present` 前に未取得なら `FRAME_LATENCY_WAITABLE_OBJECT` を待機して取得する。
    pub(super) fn ensure_frame_latency_slot(&self) {
        ensure_waitable_handle(self.waitable_object, &self.frame_latency_acquired, 100);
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
        self.resize_buffers_same_format(renderer, width, height)
    }

    /// 現行のフォーマットと色空間を維持したままスワップチェーンのバックバッファ寸法だけを再確保する。
    /// フォーマット切替を伴わない通常リサイズで `Flush` や `SetColorSpace1` 再交渉を省き、
    /// HDR フォーマット維持での `ResizeBuffers` 失敗時のみフル `reconfigure`（SDR 退避付き）へフォールバックする。
    fn resize_buffers_same_format(
        &mut self,
        renderer: &GpuYuvRenderer,
        width: u32,
        height: u32,
    ) -> Result<(), YtbError> {
        let format = self.format;
        let color_space = self.color_space;
        let is_hdr_target =
            format != RenderTargetFormat::Bgra8Unorm || color_space != SurfaceColorSpaceKind::Srgb;
        let fallback_to_reconfigure = {
            let _guard = renderer.device_lock.lock();
            self.rtv = None;
            // SAFETY: 直前で `device_lock` 獲得済みかつ `self.rtv = None` でバックバッファ参照を解放済み。
            // `OMSetRenderTargets(None, None)` でパイプライン束縛を解除してから `ResizeBuffers` と
            // `create_back_buffer_rtv` を実行するため D3D11/DXGI 契約を満たす。
            unsafe {
                renderer.context.OMSetRenderTargets(None, None);
                match self.swap_chain.ResizeBuffers(
                    2,
                    width,
                    height,
                    render_target_format_to_dxgi(format),
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(
                        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0,
                    ),
                ) {
                    Err(_) if is_hdr_target => true,
                    Err(err) => {
                        return Err(YtbError::Render(format!("DXGI ResizeBuffers 失敗: {err}")));
                    }
                    Ok(()) => {
                        let rtv = create_back_buffer_rtv(&renderer.device, &self.swap_chain)?;
                        self.rtv = Some(rtv);
                        self.width = width;
                        self.height = height;
                        return Ok(());
                    }
                }
            }
        };
        if fallback_to_reconfigure {
            return self.reconfigure(renderer, width, height, format, color_space);
        }
        Ok(())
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
        // SAFETY: 直前で `device_lock` 獲得済みかつ `self.rtv = None` でバックバッファ参照を解放済み。
        // `OMSetRenderTargets(None, None)` / `Flush` で未処理参照を排除したうえで
        // `ResizeBuffers` / `CheckColorSpaceSupport` / `SetColorSpace1` / `create_back_buffer_rtv` を呼ぶ。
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
                        Err(windows::core::Error::from_thread())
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

/// スワップチェーンのバックバッファ 0 から `ID3D11RenderTargetView` を生成する。
///
/// # Safety
///
/// `device` と `swap_chain` は同一 D3D11 デバイスに属する有効な COM 参照であり、
/// `swap_chain` に有効なバックバッファ 0 が存在すること。
pub(super) unsafe fn create_back_buffer_rtv(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain3,
) -> Result<ID3D11RenderTargetView, YtbError> {
    // SAFETY: 本関数の `# Safety` 契約により、`swap_chain` は有効な COM 参照でバックバッファ 0 が存在する。
    let back_buffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0) }
        .map_err(|e| YtbError::Render(format!("SwapChain GetBuffer(0) 失敗: {e}")))?;
    let mut rtv = None;
    // SAFETY: `device` と直前で取得した `back_buffer` は同一 D3D11 デバイス上の有効な COM 参照であり、
    // 生成された RTV の COM 所有権は `Option` が管理する。
    unsafe { device.CreateRenderTargetView(&back_buffer, None, Some(&mut rtv)) }
        .map_err(|e| YtbError::Render(format!("BackBuffer RTV 作成失敗: {e}")))?;
    rtv.ok_or_else(|| YtbError::Render("BackBuffer RTV が null です".into()))
}

pub(super) fn probe_surface_capabilities(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain3,
) -> SurfaceCapabilitiesInfo {
    let mut format_capabilities = vec![SurfaceFormatCapability {
        format: RenderTargetFormat::Bgra8Unorm,
        color_spaces: vec![SurfaceColorSpaceKind::Srgb],
    }];

    // SAFETY: `swap_chain` は有効な COM 参照、`output6` は `cast::<IDXGIOutput6>()` 成功済みの有効な COM 参照。
    // それぞれ所有権は COM スマートポインタが管理し、出力情報照会のみで副作用はない。
    let output_is_hdr = unsafe { swap_chain.GetContainingOutput() }
        .ok()
        .and_then(|output| output.cast::<IDXGIOutput6>().ok())
        .and_then(|output6| {
            // SAFETY: `output6` は直前の `cast::<IDXGIOutput6>()` で取得した有効な COM 参照。
            unsafe { output6.GetDesc1() }.ok()
        })
        .is_some_and(|desc| desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);

    if output_is_hdr {
        // B8G8R8A8_UNORM スワップチェーン上で CheckColorSpaceSupport を呼ぶと常に HDR 非対応が返るため、
        // ここでは出力の HDR 状態とデバイスの表示・RT フォーマット対応で候補登録し、
        // 実際の色空間切替可否は ResizeBuffers 後の reconfigure 内で検証・フォールバックする。
        let required =
            (D3D11_FORMAT_SUPPORT_DISPLAY.0 | D3D11_FORMAT_SUPPORT_RENDER_TARGET.0) as u32;
        let format_supported = |fmt: DXGI_FORMAT| -> bool {
            // SAFETY: `device` は `SetMultithreadProtected(TRUE)` 下の有効な `ID3D11Device` COM 参照（読み取り照会のみ）。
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

pub(super) fn try_acquire_waitable_handle(handle: HANDLE, acquired: &Cell<bool>) -> bool {
    if acquired.get() || handle.is_invalid() {
        return true;
    }
    // SAFETY: `handle` は直前で `!is_invalid()` 確認済みの有効な待機可能ハンドル（0 ms 非ブロッキング照会）。
    let status = unsafe { WaitForSingleObjectEx(handle, 0, false) };
    if status == WAIT_OBJECT_0 {
        acquired.set(true);
        true
    } else {
        false
    }
}

pub(super) fn ensure_waitable_handle(handle: HANDLE, acquired: &Cell<bool>, timeout_ms: u32) {
    if acquired.get() || handle.is_invalid() {
        return;
    }
    // SAFETY: `handle` は直前で `!is_invalid()` 確認済みの有効な待機可能ハンドルに対する有限時間待機。
    let status = unsafe { WaitForSingleObjectEx(handle, timeout_ms, false) };
    if status == WAIT_OBJECT_0 {
        acquired.set(true);
    }
}

pub(super) fn should_refresh_for_monitor_change(current: isize, next: isize) -> bool {
    next != 0 && next != current
}

pub(super) fn present_swap_chain(
    swap_chain: &IDXGISwapChain3,
    sync_interval: u32,
) -> SurfaceDrawResult {
    // SAFETY: `swap_chain` は有効な `IDXGISwapChain3` COM 参照であり、窓スレッド上で Present を発行する。
    let hr = unsafe { swap_chain.Present(sync_interval, DXGI_PRESENT(0)) };
    if hr == S_OK {
        SurfaceDrawResult::Presented
    } else if hr == DXGI_STATUS_OCCLUDED {
        SurfaceDrawResult::Skipped
    } else if hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET {
        SurfaceDrawResult::DeviceLost
    } else {
        SurfaceDrawResult::Failed(format!("DXGI Present 失敗: HRESULT=0x{:08X}", hr.0 as u32))
    }
}

pub(super) fn render_target_format_to_dxgi(format: RenderTargetFormat) -> DXGI_FORMAT {
    match format {
        RenderTargetFormat::Bgra8Unorm => DXGI_FORMAT_B8G8R8A8_UNORM,
        RenderTargetFormat::Bgra8UnormSrgb => DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
        RenderTargetFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
        RenderTargetFormat::Rgba8UnormSrgb => DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
        RenderTargetFormat::Rgb10a2Unorm => DXGI_FORMAT_R10G10B10A2_UNORM,
        RenderTargetFormat::Rgba16Float => DXGI_FORMAT_R16G16B16A16_FLOAT,
    }
}

pub(super) fn surface_color_space_to_dxgi(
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

pub(super) fn remove_surface_capability(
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
