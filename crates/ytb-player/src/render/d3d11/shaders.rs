use windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11ShaderResourceView, ID3D11Texture2D, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DYNAMIC,
    D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};

use super::super::{overlay_rect_ndc, OverlayQuad, RenderColorOptions, D3D11_COLOR_PARAMS_SIZE};
use super::zero_copy::{D3d11ZeroCopyFrame, D3d11ZeroCopyInner};
use super::GpuYuvRenderer;
use crate::error::YtbError;
use crate::model::{Yuv420Frame, Yuv420PlaneLayout};

pub(super) const YUV_VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/yuv_vs.cso"));
pub(super) const YUV_PS_SDR_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/yuv_ps_sdr.cso"));
pub(super) const YUV_PS_SDR_ARRAY_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/yuv_ps_sdr_array.cso"));
pub(super) const YUV_PS_HDR_PASSTHROUGH_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/yuv_ps_hdr_passthrough.cso"));
pub(super) const YUV_PS_HDR_PASSTHROUGH_ARRAY_DXBC: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/yuv_ps_hdr_passthrough_array.cso"
));
pub(super) const YUV_PS_HDR_TONEMAP_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/yuv_ps_hdr_tonemap.cso"));
pub(super) const YUV_PS_HDR_TONEMAP_ARRAY_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/yuv_ps_hdr_tonemap_array.cso"));
pub(super) const OVERLAY_VS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/overlay_vs.cso"));
pub(super) const OVERLAY_PS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/overlay_ps.cso"));

/// フレームの色メタデータと出力モードに応じた特化ピクセルシェーダ種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum YuvPixelShaderKind {
    Sdr,
    HdrPassthrough,
    HdrTonemap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundVertexShader {
    Yuv,
    Overlay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundPixelShader {
    Yuv(YuvPixelShaderKind, bool),
    Overlay,
}

/// 同一 `ID3D11DeviceContext` 上で重複するシェーダ・ビューポート設定を省くための状態キャッシュ。
/// すべての更新は `device_lock` 保持下で行う。
#[derive(Debug, Default)]
pub(super) struct PipelineStateCache {
    vs: Option<BoundVertexShader>,
    ps: Option<BoundPixelShader>,
    cs_is_array: Option<bool>,
    viewport: Option<[u32; 4]>,
}

impl YuvPixelShaderKind {
    fn from_options(options: &RenderColorOptions) -> Self {
        if !options.metadata.is_hdr() {
            Self::Sdr
        } else if options.output_kind() >= 2 {
            Self::HdrPassthrough
        } else {
            Self::HdrTonemap
        }
    }
}

pub(super) struct OverlayGpuResource {
    width: u32,
    height: u32,
    texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    uploaded_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct PlaneResourceKey {
    width: u32,
    height: u32,
    is_16bit: bool,
    plane_layout: Yuv420PlaneLayout,
}

pub(super) struct PlaneResources {
    y_texture: ID3D11Texture2D,
    y_srv: ID3D11ShaderResourceView,
    u_texture: ID3D11Texture2D,
    u_srv: ID3D11ShaderResourceView,
    v_texture: Option<ID3D11Texture2D>,
    v_srv: Option<ID3D11ShaderResourceView>,
    uploaded_frame_id: Option<u64>,
    pub(super) texture_uploads: u64,
}

impl GpuYuvRenderer {
    fn bind_vs_if_changed_locked(&self, target: BoundVertexShader) {
        let mut cache = crate::sync::lock_or_recover(&self.pipeline_state);
        if cache.vs == Some(target) {
            return;
        }
        let vs = match target {
            BoundVertexShader::Yuv => &self.vs,
            BoundVertexShader::Overlay => &self.overlay_vs,
        };
        // SAFETY: 呼び出し元で `device_lock` 獲得済み（`_locked` 契約）。`vs` は同一デバイス上の有効な COM 参照。
        unsafe {
            self.context.VSSetShader(vs, None);
        }
        cache.vs = Some(target);
    }

    fn bind_ps_if_changed_locked(&self, target: BoundPixelShader) {
        let mut cache = crate::sync::lock_or_recover(&self.pipeline_state);
        if cache.ps == Some(target) {
            return;
        }
        let ps = match target {
            BoundPixelShader::Yuv(kind, is_array) => self.select_yuv_ps_by_kind(kind, is_array),
            BoundPixelShader::Overlay => &self.overlay_ps,
        };
        // SAFETY: 呼び出し元で `device_lock` 獲得済み（`_locked` 契約）。`ps` は同一デバイス上の有効な COM 参照。
        unsafe {
            self.context.PSSetShader(ps, None);
        }
        cache.ps = Some(target);
    }

    fn bind_viewport_if_changed_locked(&self, vp: D3D11_VIEWPORT) {
        let key = [
            vp.TopLeftX.to_bits(),
            vp.TopLeftY.to_bits(),
            vp.Width.to_bits(),
            vp.Height.to_bits(),
        ];
        let mut cache = crate::sync::lock_or_recover(&self.pipeline_state);
        if cache.viewport == Some(key) {
            return;
        }
        // SAFETY: 呼び出し元で `device_lock` 獲得済み（`_locked` 契約）。`&[vp]` は有効なビューポート配列参照。
        unsafe {
            self.context.RSSetViewports(Some(&[vp]));
        }
        cache.viewport = Some(key);
    }

    pub(super) fn bind_cs_peak_if_changed_locked(&self, is_array: bool) {
        let mut cache = crate::sync::lock_or_recover(&self.pipeline_state);
        if cache.cs_is_array == Some(is_array) {
            return;
        }
        let cs = if is_array {
            &self.cs_peak_array
        } else {
            &self.cs_peak
        };
        // SAFETY: 呼び出し元で `device_lock` 獲得済み（`_locked` 契約）。`cs` は同一デバイス上の有効な COM 参照。
        unsafe {
            self.context.CSSetShader(cs, None);
        }
        cache.cs_is_array = Some(is_array);
    }

    pub(super) fn draw_overlays_locked(
        &self,
        overlays: &[OverlayQuad<'_>],
        rtv: &ID3D11RenderTargetView,
        target_width: u32,
        target_height: u32,
        output_kind: u32,
        rtv_already_bound: bool,
    ) -> Result<(), YtbError> {
        if overlays.is_empty() || target_width == 0 || target_height == 0 {
            if rtv_already_bound {
                // SAFETY: 呼び出し元で `device_lock` 獲得済み。RTV 束縛解除のみ行う。
                unsafe {
                    self.context.OMSetRenderTargets(None, None);
                }
            }
            return Ok(());
        }
        let vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: target_width as f32,
            Height: target_height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        if !rtv_already_bound {
            // SAFETY: 呼び出し元で `device_lock` 獲得済み。`rtv` は同一デバイス上の有効な RTV COM 参照。
            unsafe {
                self.context
                    .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            }
        }
        // SAFETY: 呼び出し元で `device_lock` 獲得済み。`overlay_blend_state` は同一デバイス上の有効な COM 参照。
        unsafe {
            self.context
                .OMSetBlendState(&self.overlay_blend_state, None, 0xffffffff);
        }
        self.bind_viewport_if_changed_locked(vp);
        self.bind_vs_if_changed_locked(BoundVertexShader::Overlay);
        self.bind_ps_if_changed_locked(BoundPixelShader::Overlay);

        let draw_result = (|| -> Result<(), YtbError> {
            for &quad in overlays {
                if quad.width == 0 || quad.height == 0 {
                    continue;
                }
                let expected_bytes = quad.width as usize * quad.height as usize * 4;
                if quad.rgba.len() < expected_bytes {
                    return Err(YtbError::InvalidInput(
                        "オーバーレイ RGBA バッファ長が不足しています".into(),
                    ));
                }
                let srv = self.upload_overlay_texture_locked(quad)?;
                let rect_ndc = overlay_rect_ndc(
                    quad.x,
                    quad.y,
                    quad.width,
                    quad.height,
                    target_width,
                    target_height,
                );
                self.update_overlay_cb_if_changed_locked(rect_ndc, output_kind)?;
                // SAFETY: 呼び出し元で `device_lock` 獲得済み。`srv` は直前で取得した同一デバイス上の有効な COM 参照。
                unsafe {
                    self.context.PSSetShaderResources(0, Some(&[Some(srv)]));
                    self.context.Draw(6, 0);
                }
            }
            Ok(())
        })();

        // SAFETY: 呼び出し元で `device_lock` 獲得済み。SRV・BlendState・RTV 束縛を `None` 解除する。
        unsafe {
            self.context.PSSetShaderResources(0, Some(&[None]));
            self.context.OMSetBlendState(None, None, 0xffffffff);
            self.context.OMSetRenderTargets(None, None);
        }
        draw_result
    }

    fn upload_overlay_texture_locked(
        &self,
        quad: OverlayQuad<'_>,
    ) -> Result<ID3D11ShaderResourceView, YtbError> {
        let mut slots = crate::sync::lock_or_recover(&self.overlay_resources);
        let slot = &mut slots[quad.slot as usize];
        let res = match slot.as_mut() {
            Some(res) if res.width == quad.width && res.height == quad.height => res,
            _ => {
                let (texture, srv) = create_dynamic_plane_texture(
                    &self.device,
                    quad.width,
                    quad.height,
                    DXGI_FORMAT_R8G8B8A8_UNORM,
                )?;
                slot.insert(OverlayGpuResource {
                    width: quad.width,
                    height: quad.height,
                    texture,
                    srv,
                    uploaded_revision: 0,
                })
            }
        };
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
        rect_ndc: [f32; 4],
        output_kind: u32,
    ) -> Result<(), YtbError> {
        let data = [
            rect_ndc[0].to_bits(),
            rect_ndc[1].to_bits(),
            rect_ndc[2].to_bits(),
            rect_ndc[3].to_bits(),
            output_kind,
            0,
            0,
            0,
        ];
        let mut last = crate::sync::lock_or_recover(&self.last_overlay_cb);
        if *last == Some(data) {
            return Ok(());
        }
        // SAFETY: 呼び出し元で `device_lock` 獲得済み。`overlay_cb` は 32 バイトの `D3D11_USAGE_DYNAMIC` バッファであり、
        // `Map(WRITE_DISCARD)` 成功時の `mapped.pData` へ `[u32; 8]`（32 バイト）を非重複コピーして直後に `Unmap` する。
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
            std::ptr::copy_nonoverlapping(data.as_ptr() as *const u8, mapped.pData as *mut u8, 32);
            self.context.Unmap(&self.overlay_cb, 0);
        }
        *last = Some(data);
        Ok(())
    }

    fn select_yuv_ps_by_kind(
        &self,
        kind: YuvPixelShaderKind,
        is_array: bool,
    ) -> &ID3D11PixelShader {
        match (kind, is_array) {
            (YuvPixelShaderKind::Sdr, false) => &self.ps_sdr,
            (YuvPixelShaderKind::Sdr, true) => &self.ps_sdr_array,
            (YuvPixelShaderKind::HdrPassthrough, false) => &self.ps_hdr_passthrough,
            (YuvPixelShaderKind::HdrPassthrough, true) => &self.ps_hdr_passthrough_array,
            (YuvPixelShaderKind::HdrTonemap, false) => &self.ps_hdr_tonemap,
            (YuvPixelShaderKind::HdrTonemap, true) => &self.ps_hdr_tonemap_array,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_frame_locked(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        rtv: &ID3D11RenderTargetView,
        target_width: u32,
        target_height: u32,
        viewport: Option<(f32, f32, f32, f32)>,
        keep_rtv_bound: bool,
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
                keep_rtv_bound,
            );
        }
        let uniform = options.d3d11_color_params_bytes(
            frame.bit_depth,
            frame.sample_scale(),
            frame.plane_layout,
            1.0,
            1.0,
            frame.width,
            frame.height,
        );
        self.update_color_cb_if_changed_locked(uniform)?;
        let ps_kind = YuvPixelShaderKind::from_options(options);

        let (y_srv, u_srv, v_srv) = self.upload_cpu_planes_locked(frame)?;
        let vp = make_viewport(target_width, target_height, viewport);
        let needs_clear = !viewport_covers_target(&vp, target_width, target_height);
        self.bind_viewport_if_changed_locked(vp);
        self.bind_vs_if_changed_locked(BoundVertexShader::Yuv);
        self.bind_ps_if_changed_locked(BoundPixelShader::Yuv(ps_kind, false));
        // SAFETY: 呼び出し元で `device_lock` 獲得済み。`rtv`・`y_srv`・`u_srv`・`v_srv` はすべて同一デバイス上の
        // 有効な COM 参照であり、フルスクリーン三角形描画後に SRV 束縛を `None` 解除する。
        unsafe {
            if needs_clear {
                self.context
                    .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            self.context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.context
                .PSSetShaderResources(0, Some(&[Some(y_srv), Some(u_srv), v_srv]));
            self.context.Draw(3, 0);
            self.context
                .PSSetShaderResources(0, Some(&[None, None, None]));
            if !keep_rtv_bound {
                self.context.OMSetRenderTargets(None, None);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_gpu_frame_locked(
        &self,
        frame: &Yuv420Frame,
        gpu: &D3d11ZeroCopyFrame,
        options: &RenderColorOptions,
        rtv: &ID3D11RenderTargetView,
        target_width: u32,
        target_height: u32,
        viewport: Option<(f32, f32, f32, f32)>,
        keep_rtv_bound: bool,
    ) -> Result<(), YtbError> {
        if gpu.device_generation != self.device_generation {
            return Err(YtbError::Render(format!(
                "{} frame_gen: {}, renderer_gen: {}",
                super::STALE_GPU_FRAME_ERROR_PREFIX,
                gpu.device_generation,
                self.device_generation
            )));
        }
        let uv_max_x = (frame.width as f32 / gpu.tex_width.max(1) as f32).clamp(0.0, 1.0);
        let uv_max_y = (frame.height as f32 / gpu.tex_height.max(1) as f32).clamp(0.0, 1.0);
        let uniform = options.d3d11_color_params_bytes(
            frame.bit_depth,
            frame.sample_scale(),
            Yuv420PlaneLayout::SemiPlanar2,
            uv_max_x,
            uv_max_y,
            gpu.tex_width,
            gpu.tex_height,
        );
        self.update_color_cb_if_changed_locked(uniform)?;
        let vp = make_viewport(target_width, target_height, viewport);
        let needs_clear = !viewport_covers_target(&vp, target_width, target_height);
        let ps_kind = YuvPixelShaderKind::from_options(options);

        match &gpu.inner {
            D3d11ZeroCopyInner::DirectArraySlice { srvs, .. } => {
                let (y_srv, uv_srv) = (srvs.0.clone(), srvs.1.clone());
                self.update_array_cb_if_changed_locked(
                    0,
                    frame.width,
                    frame.height,
                    frame.sample_scale(),
                )?;
                self.bind_viewport_if_changed_locked(vp);
                self.bind_vs_if_changed_locked(BoundVertexShader::Yuv);
                self.bind_ps_if_changed_locked(BoundPixelShader::Yuv(ps_kind, true));
                // SAFETY: 呼び出し元で `device_lock` 獲得済みかつ世代一致検証済み。
                // `rtv`・`y_srv`・`uv_srv` は同一デバイス上の有効な COM 参照であり、描画後に SRV 束縛を解除する。
                unsafe {
                    if needs_clear {
                        self.context
                            .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
                    }
                    self.context
                        .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                    self.context
                        .PSSetShaderResources(0, Some(&[Some(y_srv), Some(uv_srv)]));
                    self.context.Draw(3, 0);
                    self.context.PSSetShaderResources(0, Some(&[None, None]));
                    if !keep_rtv_bound {
                        self.context.OMSetRenderTargets(None, None);
                    }
                }
            }
            D3d11ZeroCopyInner::RingSlot { lease } => {
                let slot = &lease.pool.slots[lease.slot_index];
                self.bind_viewport_if_changed_locked(vp);
                self.bind_vs_if_changed_locked(BoundVertexShader::Yuv);
                self.bind_ps_if_changed_locked(BoundPixelShader::Yuv(ps_kind, false));
                // SAFETY: 呼び出し元で `device_lock` 獲得済みかつ世代一致検証済み。
                // `rtv` とリングスロット SRV は同一デバイス上の有効な COM 参照であり、描画後に SRV 束縛を解除する。
                unsafe {
                    if needs_clear {
                        self.context
                            .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
                    }
                    self.context
                        .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                    self.context.PSSetShaderResources(
                        0,
                        Some(&[Some(slot.y_srv.clone()), Some(slot.uv_srv.clone()), None]),
                    );
                    self.context.Draw(3, 0);
                    self.context
                        .PSSetShaderResources(0, Some(&[None, None, None]));
                    if !keep_rtv_bound {
                        self.context.OMSetRenderTargets(None, None);
                    }
                }
            }
            D3d11ZeroCopyInner::SharedD3d12Slot {
                lease,
                copy_fence_value,
            } => {
                if lease
                    .pool
                    .is_copy_fence_aborted_and_unsignaled(*copy_fence_value)
                {
                    return Err(YtbError::Render(format!(
                        "{}: D3D12 共有コピーがアボート済みのためスキップ",
                        super::STALE_GPU_FRAME_ERROR_PREFIX
                    )));
                }
                use windows::core::Interface;
                use windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext4;
                let ctx4: ID3D11DeviceContext4 = self.context.cast().map_err(|e| {
                    YtbError::Render(format!(
                        "D3D12 共有フレーム描画に必要な ID3D11DeviceContext4 を取得できません: {e}"
                    ))
                })?;
                let slot = &lease.pool.slots[lease.slot_index];
                // SAFETY: 呼び出し元で `device_lock` 獲得済みかつ世代一致検証済み。
                // D3D12 側のコピー完了を GPU Wait してから描画する。
                unsafe { ctx4.Wait(&lease.pool.d3d11_wait_fence, *copy_fence_value) }.map_err(
                    |e| {
                        self.invalidate_device();
                        YtbError::Render(format!("D3D11 Context4::Wait(D3D12 copy) 失敗: {e}"))
                    },
                )?;
                self.bind_viewport_if_changed_locked(vp);
                self.bind_vs_if_changed_locked(BoundVertexShader::Yuv);
                self.bind_ps_if_changed_locked(BoundPixelShader::Yuv(ps_kind, false));
                // SAFETY: 呼び出し元で `device_lock` 獲得済みかつ世代一致検証済み。
                // `rtv` と共有スロット SRV は同一デバイス上の有効な COM 参照であり、描画後に SRV 束縛を解除する。
                unsafe {
                    if needs_clear {
                        self.context
                            .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
                    }
                    self.context
                        .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                    self.context.PSSetShaderResources(
                        0,
                        Some(&[Some(slot.y_srv.clone()), Some(slot.uv_srv.clone()), None]),
                    );
                    self.context.Draw(3, 0);
                    self.context
                        .PSSetShaderResources(0, Some(&[None, None, None]));
                    if !keep_rtv_bound {
                        self.context.OMSetRenderTargets(None, None);
                    }
                }
                let release_val = lease
                    .pool
                    .next_release_value
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                // SAFETY: 呼び出し元で `device_lock` 獲得済み。描画・SRV 解除後に
                // D3D12 スロット再利用許可フェンスを GPU Signal し、Flush でクロス API デッドロックを防ぐ。
                unsafe { ctx4.Signal(&lease.pool.d3d11_release_fence, release_val) }.map_err(
                    |e| {
                        self.invalidate_device();
                        YtbError::Render(format!("D3D11 Context4::Signal(D3D12 release) 失敗: {e}"))
                    },
                )?;
                slot.last_release_value
                    .fetch_max(release_val, std::sync::atomic::Ordering::Release);
                // SAFETY: `device_lock` 獲得済み。オフスクリーン描画や Present 遅延時も
                // D3D12 側の Wait が停止しないよう即時 Flush する。
                unsafe { self.context.Flush() };
            }
        }
        Ok(())
    }

    pub(super) fn update_array_cb_if_changed_locked(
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
        let mut last = crate::sync::lock_or_recover(&self.last_array_cb);
        if *last == Some(data) {
            return Ok(());
        }
        // SAFETY: 呼び出し元で `device_lock` 獲得済み。`array_cb` は 16 バイトの `D3D11_USAGE_DYNAMIC` バッファであり、
        // `Map(WRITE_DISCARD)` 成功時の `mapped.pData` へ `[u32; 4]`（16 バイト）を非重複コピーして直後に `Unmap` する。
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

    fn update_color_cb_if_changed_locked(
        &self,
        uniform: [u8; D3D11_COLOR_PARAMS_SIZE],
    ) -> Result<(), YtbError> {
        let mut last = crate::sync::lock_or_recover(&self.last_uniform_bytes);
        if *last == Some(uniform) {
            return Ok(());
        }
        // SAFETY: 呼び出し元で `device_lock` 獲得済み。`color_cb` は `D3D11_COLOR_PARAMS_SIZE` バイトの
        // `D3D11_USAGE_DYNAMIC` バッファであり、`Map(WRITE_DISCARD)` 成功時の `mapped.pData` へ同サイズを
        // 非重複コピーして直後に `Unmap` する。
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
            std::ptr::copy_nonoverlapping(
                uniform.as_ptr(),
                mapped.pData as *mut u8,
                D3D11_COLOR_PARAMS_SIZE,
            );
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
        let mut cache = crate::sync::lock_or_recover(&self.plane_resources);
        if !cache.contains_key(&key) && cache.len() >= 4 {
            // 解像度切替時に古いキャッシュを滞留させないよう 4 エントリ上限とする。
            cache.clear();
        }
        let entry = match cache.entry(key) {
            std::collections::hash_map::Entry::Occupied(occupied) => occupied.into_mut(),
            std::collections::hash_map::Entry::Vacant(vacant) => {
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
                vacant.insert(PlaneResources {
                    y_texture,
                    y_srv,
                    u_texture,
                    u_srv,
                    v_texture,
                    v_srv,
                    uploaded_frame_id: None,
                    texture_uploads: 0,
                })
            }
        };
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

pub(super) fn create_dynamic_cbuffer(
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
    // SAFETY: `device` は有効な `ID3D11Device`、`desc` は有効な動的定数バッファ記述子。
    // 生成された COM バッファ所有権は `Option` が管理する。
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
    // SAFETY: `device` は有効な `ID3D11Device`、`desc` は有効な動的 2D テクスチャ記述子。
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
    // SAFETY: `device` と直前生成の `texture` は同一デバイス上の有効な COM 参照、`srv_desc` は有効な記述子。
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
    // SAFETY: 呼び出し元で `device_lock` 獲得済みかつ `src.len() >= row_bytes * height` が検証済み。
    // `texture` は `height` 行・1 行あたり `row_bytes` バイト以上の `D3D11_USAGE_DYNAMIC` テクスチャであり、
    // `Map(WRITE_DISCARD)` 成功時の `mapped.pData`（行ピッチ `dst_pitch >= row_bytes`）へ各行コピー後 `Unmap` する。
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

pub(super) fn viewport_covers_target(
    vp: &D3D11_VIEWPORT,
    target_width: u32,
    target_height: u32,
) -> bool {
    vp.TopLeftX <= 0.0
        && vp.TopLeftY <= 0.0
        && (vp.TopLeftX + vp.Width) >= target_width as f32
        && (vp.TopLeftY + vp.Height) >= target_height as f32
}

pub(super) fn make_viewport(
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
