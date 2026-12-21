use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11Device, ID3D11UnorderedAccessView, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BUFFER_DESC, D3D11_BUFFER_UAV, D3D11_BUFFER_UAV_FLAG_RAW, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ,
    D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS, D3D11_UAV_DIMENSION_BUFFER,
    D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS;

use super::zero_copy::{D3d11ZeroCopyFrame, D3d11ZeroCopyInner};
use super::GpuYuvRenderer;
use crate::error::YtbError;
use crate::hdr::{
    hlg_inverse_oetf, normalized_luma, pq_eotf_nits, HdrTransfer, VideoColorMetadata,
};
use crate::model::Yuv420Frame;

pub(super) const HDR_PEAK_CS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/hdr_peak_cs.cso"));
pub(super) const HDR_PEAK_ARRAY_CS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/hdr_peak_array_cs.cso"));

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
pub(super) struct PendingPeakReadback {
    metadata: VideoColorMetadata,
    bit_depth: u8,
    frame_id: u64,
    timeline_generation: (u64, u64, u64),
}

pub(super) struct PeakAsyncReadbackState {
    pub(super) write_slot: usize,
    pub(super) pending: [Option<PendingPeakReadback>; 2],
    pub(super) last_peak_nits: Option<f64>,
    pub(super) last_generation: Option<(u64, u64, u64)>,
}

impl GpuYuvRenderer {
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
        if gpu.device_generation != self.device_generation {
            return None;
        }
        let peak_started = crate::model::perf_stages::start();
        let _guard = self.device_lock.lock();
        self.dispatch_peak_compute_locked(frame, gpu, &self.peak_staging_buf)?;
        // SAFETY: 直前で `device_lock` を獲得済み。`peak_staging_buf` は 4 バイトの
        // `D3D11_USAGE_STAGING`（`CPU_ACCESS_READ`）バッファであり、`Map` 成功時の `mapped.pData` は
        // 4 バイトアライン済みの読み取り可能領域を指す。読み取り直後に必ず `Unmap` する。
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
        crate::model::perf_stages::record_hdr_peak_sync(peak_started);
        quantized_peak_to_nits(max_quantized, metadata, frame.bit_depth)
    }

    /// 連続再生の描画ループ向け: 2 スロットのピンポンステージングバッファと
    /// `D3D11_MAP_FLAG_DO_NOT_WAIT` で 1 フレーム遅延の非ブロッキングピーク輝度計測を行う。
    /// `device_lock` 保持中の GPU 完了待ちストールを回避しつつ、
    /// `frame_id` と `timeline_generation`（再生世代・シーク世代・伝達特性エポック）で完了結果を紐付けることで
    /// シーク直後・一時停止中・HDR↔SDR/PQ↔HLG 切替時に別シーンのピーク値が持ち越されるのを防ぐ。
    /// `flush_if_pending` が `true` の場合は未完了スロット存在時に非同期 `Flush()` を発行する
    /// （直後に `Present()` が走る窓描画では `false` として不要な KMD Flush を削減し、ヘッドレス/テストは `true` を維持）。
    pub fn measure_gpu_peak_nits_async(
        &self,
        frame: &Yuv420Frame,
        metadata: &VideoColorMetadata,
        frame_id: u64,
        timeline_generation: (u64, u64, u64),
        flush_if_pending: bool,
    ) -> AsyncPeakMeasurement {
        if !metadata.is_hdr() {
            let mut state = crate::sync::lock_or_recover(&self.peak_async_state);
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
        if gpu.device_generation != self.device_generation {
            return AsyncPeakMeasurement::default();
        }
        let peak_started = crate::model::perf_stages::start();
        let _guard = self.device_lock.lock();
        let mut state = crate::sync::lock_or_recover(&self.peak_async_state);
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
                // SAFETY: 直前で `device_lock` を獲得済み。`peak_async_staging_bufs[idx]` は 4 バイトの
                // 読み取り用ステージングバッファであり、`Map(..., DO_NOT_WAIT)` 成功時のみ `u32` を読み取って即 `Unmap` する。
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
        if still_drawing && flush_if_pending {
            // Present を伴わないヘッドレス呼び出しでもコマンドが GPU へ確実に送信されるよう非同期 Flush する。
            // SAFETY: 直前で `device_lock` を獲得済みであり、有効な `ID3D11DeviceContext` への非同期 Flush 発行。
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
        crate::model::perf_stages::record_hdr_peak_async(peak_started);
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
        let (y_srv, is_array, array_slice, shared_d3d12_sync) = match &gpu.inner {
            D3d11ZeroCopyInner::DirectArraySlice { srvs, .. } => (srvs.0.clone(), true, 0, None),
            D3d11ZeroCopyInner::RingSlot { lease } => {
                let slot = &lease.pool.slots[lease.slot_index];
                (slot.y_srv.clone(), false, 0, None)
            }
            D3d11ZeroCopyInner::SharedD3d12Slot {
                lease,
                copy_fence_value,
            } => {
                if lease
                    .pool
                    .is_copy_fence_aborted_and_unsignaled(*copy_fence_value)
                {
                    return None;
                }
                let slot = &lease.pool.slots[lease.slot_index];
                (
                    slot.y_srv.clone(),
                    false,
                    0,
                    Some((lease, *copy_fence_value)),
                )
            }
        };
        // `peak_sample_scale` を `array_cb` (b1) で渡すため `color_cb` (b0) の差分キャッシュを壊さない。
        // Wait/Signal 対称性を保つため、D3D12 共有フェンスの `ctx4.Wait` より前に失敗可能な更新を完了する。
        self.update_array_cb_if_changed_locked(
            array_slice,
            frame.width,
            frame.height,
            frame.sample_scale(),
        )
        .ok()?;
        let ctx4_for_sync = if let Some((lease, copy_fence_value)) = shared_d3d12_sync {
            if lease
                .pool
                .is_copy_fence_aborted_and_unsignaled(copy_fence_value)
            {
                return None;
            }
            use windows::core::Interface;
            use windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext4;
            let ctx4: ID3D11DeviceContext4 = self.context.cast().ok()?;
            // SAFETY: 呼び出し元で `device_lock` 獲得済み。D3D12 側のコピー完了を GPU Wait する。
            if unsafe { ctx4.Wait(&lease.pool.d3d11_wait_fence, copy_fence_value) }.is_err() {
                self.invalidate_device();
                return None;
            }
            Some((ctx4, lease))
        } else {
            None
        };
        let groups_x = frame.width.div_ceil(4).div_ceil(16).max(1);
        let groups_y = frame.height.div_ceil(4).div_ceil(16).max(1);
        self.bind_cs_peak_if_changed_locked(is_array);
        // SAFETY: 呼び出し元で `device_lock` 獲得済み（`_locked` 契約）。全 COM リソースは
        // 同一 `ID3D11Device` 上の有効参照であり、`Dispatch` 後に SRV/UAV 束縛を `None` 解除して `CopyResource` する。
        unsafe {
            self.context
                .ClearUnorderedAccessViewUint(&self.peak_uav, &[0, 0, 0, 0]);
            self.context.CSSetShaderResources(0, Some(&[Some(y_srv)]));
            self.context
                .CSSetUnorderedAccessViews(0, 1, Some(&Some(self.peak_uav.clone())), None);
            self.context.Dispatch(groups_x, groups_y, 1);
            self.context.CSSetShaderResources(0, Some(&[None]));
            self.context
                .CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            self.context.CopyResource(staging_buf, &self.peak_uav_buf);
        }
        if let Some((ctx4, lease)) = ctx4_for_sync {
            let slot = &lease.pool.slots[lease.slot_index];
            let release_val = lease
                .pool
                .next_release_value
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            // SAFETY: 呼び出し元で `device_lock` 獲得済み。Compute 読み取り・SRV 解除後に
            // D3D12 スロット再利用許可フェンスを GPU Signal し、Flush でクロス API デッドロックを防ぐ。
            if unsafe { ctx4.Signal(&lease.pool.d3d11_release_fence, release_val) }.is_err() {
                self.invalidate_device();
                return None;
            }
            slot.last_release_value
                .fetch_max(release_val, std::sync::atomic::Ordering::Release);
            // SAFETY: `device_lock` 獲得済み。非同期ピーク計測直後の Flush で Signal を確定させる。
            unsafe { self.context.Flush() };
        }
        Some(())
    }

    #[cfg(test)]
    pub(in crate::render) fn plane_cache_len(&self) -> usize {
        crate::sync::lock_or_recover(&self.plane_resources).len()
    }

    #[cfg(test)]
    pub(in crate::render) fn total_texture_uploads(&self) -> u64 {
        crate::sync::lock_or_recover(&self.plane_resources)
            .values()
            .map(|entry| entry.texture_uploads)
            .sum()
    }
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

pub(super) fn create_peak_compute_buffers(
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
    // SAFETY: `device` は有効な `ID3D11Device`、`uav_desc` は有効な 4 バイト raw UAV バッファ記述子。
    // 生成された COM バッファ所有権は `Option<ID3D11Buffer>` が管理する。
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
    // SAFETY: `device` と `uav_buf` は同一デバイス上の有効な COM 参照、`view_desc` は有効な記述子。
    // 生成された UAV の COM 所有権は `Option` が管理する。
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
        // SAFETY: `device` は有効な `ID3D11Device`、`staging_desc` は有効な 4 バイト読み取り用記述子。
        // 生成された COM バッファ所有権は `Option` が管理する。
        unsafe { device.CreateBuffer(&staging_desc, None, Some(&mut staging_buf)) }
            .map_err(|e| YtbError::Render(format!("HDR peak staging buffer 作成失敗: {e}")))?;
        staging_buf.ok_or_else(|| YtbError::Render("HDR peak staging buffer が null".into()))
    };
    let staging_buf = create_staging()?;
    let async_buf0 = create_staging()?;
    let async_buf1 = create_staging()?;

    Ok((uav_buf, uav, staging_buf, [async_buf0, async_buf1]))
}
