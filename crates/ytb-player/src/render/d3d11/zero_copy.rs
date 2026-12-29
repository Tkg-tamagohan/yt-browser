use std::any::Any;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, ThreadId};

use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D::{
    D3D_SRV_DIMENSION_TEXTURE2D, D3D_SRV_DIMENSION_TEXTURE2DARRAY,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView, ID3D11Texture2D,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_ARRAY_SRV, D3D11_TEX2D_SRV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};

use super::d3d12_share::{
    D3d12CrossApiContext, D3d12CrossApiRingCore, D3d12RingPoolInner, D3d12RingSlotLease,
};
use crate::error::YtbError;
use crate::model::GpuVideoFrameHandle;

/// B-1 自動退避リングのスロット数（`K = 5`）。
/// 単一 `ID3D11Device`・単一即時コンテキスト上で `device_lock` による直列化・SRV 即時解除・
/// `device_generation` 検証が成り立つ限り、`ID3D11Query`/Fence による遅延解放キューなしで
/// GPU 実行順序が保証される。複数デバイスや Deferred Context・クロス API 共有（#598 等）を
/// 導入する場合は、遅延解放キューの要否を再評価すること。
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
    ring_pools: Mutex<Vec<Weak<RingPoolInner>>>,
    d3d12_ring_pools: Mutex<Vec<Weak<D3d12RingPoolInner>>>,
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
        // 意図的フェイルストップ: state は単一 ID3D11DeviceContext の排他と再入深度を保持し、
        // 汚染時に into_inner() で継続すると二重解放・永久デッドロック・データ競合を招く。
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
                    // 意図的フェイルストップ: 同上（D3D11 コンテキスト競合防止のため継続しない）。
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
        // 意図的フェイルストップ: 同上（D3D11 コンテキスト競合防止のため継続しない）。
        let mut state = self.state.lock().expect("d3d11 device lock poisoned");
        if state.0 == Some(current) && state.1 > 0 {
            state.1 -= 1;
            if state.1 == 0 {
                state.0 = None;
                self.released.notify_one();
            }
        }
    }

    fn register_ring_pool(&self, pool: &Arc<RingPoolInner>) {
        let mut pools = crate::sync::lock_or_recover(&self.ring_pools);
        pools.retain(|entry| entry.strong_count() > 0);
        pools.push(Arc::downgrade(pool));
    }

    fn register_d3d12_ring_pool(&self, pool: &Arc<D3d12RingPoolInner>) {
        let mut pools = crate::sync::lock_or_recover(&self.d3d12_ring_pools);
        pools.retain(|entry| entry.strong_count() > 0);
        pools.push(Arc::downgrade(pool));
    }

    /// 停止・キャンセル時に、このデバイスに紐づく全ゼロコピーリング（D3D11 / D3D12 共有）の
    /// 待機スレッドを Mutex バリア経由で起床させる。
    pub fn wake_ring_waiters(&self) {
        let live_pools: Vec<Arc<RingPoolInner>> = {
            let mut pools = crate::sync::lock_or_recover(&self.ring_pools);
            pools.retain(|entry| entry.strong_count() > 0);
            pools.iter().filter_map(Weak::upgrade).collect()
        };
        for pool in live_pools {
            let _free = crate::sync::lock_or_recover(&pool.free_indices);
            drop(_free);
            pool.slot_available.notify_all();
        }
        let live_d3d12_pools: Vec<Arc<D3d12RingPoolInner>> = {
            let mut pools = crate::sync::lock_or_recover(&self.d3d12_ring_pools);
            pools.retain(|entry| entry.strong_count() > 0);
            pools.iter().filter_map(Weak::upgrade).collect()
        };
        for pool in live_d3d12_pools {
            pool.wake_waiters();
        }
    }

    #[cfg(test)]
    pub(super) fn ring_waiter_count(&self) -> usize {
        let d3d11_waiters: usize = {
            let pools = crate::sync::lock_or_recover(&self.ring_pools);
            pools
                .iter()
                .filter_map(Weak::upgrade)
                .map(|pool| pool.waiters.load(Ordering::Acquire))
                .sum()
        };
        let d3d12_waiters: usize = {
            let pools = crate::sync::lock_or_recover(&self.d3d12_ring_pools);
            pools
                .iter()
                .filter_map(Weak::upgrade)
                .map(|pool| pool.waiter_count())
                .sum()
        };
        d3d11_waiters + d3d12_waiters
    }
}

/// デバイスロスト復旧後に新世代の `D3d11SharedDeviceContext` を取得するプロバイダ。
/// 引数は `(失効した旧世代番号, キャンセルフラグ)`。
pub type D3d11DeviceProvider =
    Arc<dyn Fn(u64, &AtomicBool) -> Option<D3d11SharedDeviceContext> + Send + Sync>;

/// FFmpeg D3D11VA と描画器の間で共有する単一 `ID3D11Device` コンテキスト。
#[derive(Clone)]
pub struct D3d11SharedDeviceContext {
    pub(super) device: ID3D11Device,
    pub(super) context: ID3D11DeviceContext,
    pub(super) device_lock: Arc<ReentrantDeviceLock>,
    pub(super) adapter_luid: LUID,
    pub(super) is_warp: bool,
    pub(super) supports_zero_copy: bool,
    pub(super) device_generation: u64,
    pub(super) device_invalidated: Arc<AtomicBool>,
}

// SAFETY: `ID3D11Device` は `ID3D11Multithread::SetMultithreadProtected(TRUE)` 下でスレッド安全、
// `ID3D11DeviceContext` は `device_lock` で直列化されるため別スレッドへの移動は安全。
unsafe impl Send for D3d11SharedDeviceContext {}
// SAFETY: 同上。`ID3D11Device` への読み取り・生成は `SetMultithreadProtected(TRUE)` で保護され、
// `ID3D11DeviceContext` 操作は `device_lock`（`ReentrantDeviceLock`）で直列化されるため共有参照も安全。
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

    pub fn device_generation(&self) -> u64 {
        self.device_generation
    }

    pub fn is_invalidated(&self) -> bool {
        self.device_invalidated.load(Ordering::Acquire)
    }

    pub fn mark_invalidated(&self) {
        self.device_invalidated.store(true, Ordering::Release);
        self.device_lock.wake_ring_waiters();
    }

    pub fn device_removed_reason(&self) -> Result<(), u32> {
        // SAFETY: `self.device` は `SetMultithreadProtected(TRUE)` 下の有効な `ID3D11Device` COM 参照であり、
        // デバイスロスト理由の読み取り照会のみでスレッド安全。
        unsafe { self.device.GetDeviceRemovedReason() }.map_err(|e| e.code().0 as u32)
    }

    /// 与えられた `Texture2DArray` の指定スライスに対して `D3D11_SRV_DIMENSION_TEXTURE2DARRAY`
    /// (`FirstArraySlice = array_slice, ArraySize = 1`) で NV12/P010 の Y/UV SRV を直接生成する（B-2 直接 SRV 経路）。
    pub fn create_direct_array_srvs(
        &self,
        texture: &ID3D11Texture2D,
        array_slice: u32,
        is_10bit: bool,
    ) -> Result<Arc<DirectArraySrvs>, YtbError> {
        if self.is_invalidated() {
            return Err(YtbError::Render(
                "D3D11 デバイスが失効済みのため DirectArray SRV を作成できません".into(),
            ));
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` は有効な `ID3D11Texture2D` COM 参照、`&mut desc` は有効な出力先。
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

pub(super) struct RingSlotEntry {
    texture: ID3D11Texture2D,
    pub(super) y_srv: ID3D11ShaderResourceView,
    pub(super) uv_srv: ID3D11ShaderResourceView,
}

pub(super) struct RingPoolInner {
    width: u32,
    height: u32,
    is_10bit: bool,
    pub(super) slots: Vec<RingSlotEntry>,
    free_indices: Mutex<Vec<usize>>,
    slot_available: Condvar,
    #[cfg(test)]
    waiters: AtomicUsize,
}

// SAFETY: `ID3D11Texture2D` / `ID3D11ShaderResourceView` は生成後不変であり、
// COM 参照カウントはスレッド安全のため別スレッドへの移動・解放は安全。
unsafe impl Send for RingPoolInner {}
// SAFETY: 同上。各スロットの可変利用権は `free_indices`（`Mutex`）による排他貸出で制御され、
// 保持する COM ビュー自体は共有読み取りのみのため Sync は安全。
unsafe impl Sync for RingPoolInner {}

/// B-1 自動退避用: 同一 `ID3D11Device` 上の独立 `NV12` / `P010` テクスチャリング（`K = 5`）。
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
        if self.shared.is_invalidated() {
            return Err(YtbError::Render(
                "D3D11 デバイスが失効済みのためリングコピーを中断しました".into(),
            ));
        }
        let aligned_w = visible_width.next_multiple_of(2).max(2);
        let aligned_h = visible_height.next_multiple_of(2).max(2);
        let pool = match self.pool.as_ref() {
            Some(existing)
                if existing.width == aligned_w
                    && existing.height == aligned_h
                    && existing.is_10bit == is_10bit =>
            {
                Arc::clone(existing)
            }
            _ => {
                let new_pool = Arc::new(create_ring_pool(
                    self.shared.device(),
                    aligned_w,
                    aligned_h,
                    is_10bit,
                )?);
                self.shared.device_lock().register_ring_pool(&new_pool);
                self.pool = Some(Arc::clone(&new_pool));
                new_pool
            }
        };
        let Some(slot_index) = acquire_ring_slot(&pool, cancel, &self.shared.device_invalidated)
        else {
            if self.shared.is_invalidated() && !cancel.load(Ordering::Acquire) {
                return Err(YtbError::Render(
                    "D3D11 デバイスが失効済みのためリング待機を中断しました".into(),
                ));
            }
            return Ok(None);
        };
        if self.shared.is_invalidated() {
            let mut free = crate::sync::lock_or_recover(&pool.free_indices);
            free.push(slot_index);
            pool.slot_available.notify_one();
            return Err(YtbError::Render(
                "D3D11 デバイスが失効済みのためリングコピーを中断しました".into(),
            ));
        }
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
            // SAFETY: 直前で `device_lock` を獲得済みのため `ID3D11DeviceContext` への操作は直列化されている。
            // `slot.texture` と `src_texture` は同一 `ID3D11Device` 上の有効な COM テクスチャ、`&src_box` は有効な参照。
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
            device_generation: self.shared.device_generation,
        })))
    }
}

pub(super) struct D3d11RingSlotLease {
    pub(super) pool: Arc<RingPoolInner>,
    pub(super) slot_index: usize,
}

impl Drop for D3d11RingSlotLease {
    fn drop(&mut self) {
        // 不変条件: 本経路は単一 ID3D11Device・単一即時コンテキストのみを使用し、
        // CopySubresourceRegion / 描画 / ピーク計測のすべてが device_lock で直列化されるうえ、
        // 描画・計測後に SRV バインドが即解除され device_generation 検証も通る。
        // この単一即時コンテキスト前提では GPU コマンドは発行順実行されるため、
        // ID3D11Query/Fence 遅延解放なしで即時返却しても次フレーム上書きレースや UAF は起きない。
        // （複数デバイス / Deferred Context / クロス API 共有導入時は本不変条件を再検討すること。）
        let mut free = crate::sync::lock_or_recover(&self.pool.free_indices);
        free.push(self.slot_index);
        self.pool.slot_available.notify_one();
    }
}

/// D3D12VA → D3D11 クロス API 共有リング（`K = 5`、Issue #598 案 A-2）。
/// 同一アダプタ LUID 上の独立 `ID3D12Resource` 共有スロットと双方向共有フェンスで
/// D3D12 DIRECT キューから D3D11 描画器へゼロコピー受け渡しを行う。
pub struct D3d12ZeroCopyRing {
    shared: D3d11SharedDeviceContext,
    core: D3d12CrossApiRingCore,
}

impl D3d12ZeroCopyRing {
    pub fn new(shared: D3d11SharedDeviceContext, d3d12_ctx: D3d12CrossApiContext) -> Self {
        Self {
            shared,
            core: D3d12CrossApiRingCore::new(d3d12_ctx),
        }
    }

    pub fn d3d12_device(&self) -> &windows::Win32::Graphics::Direct3D12::ID3D12Device {
        self.core.context().d3d12_device()
    }

    pub fn device_removed_reason(&self) -> Result<(), u32> {
        self.core.context().device_removed_reason()
    }

    pub fn completed_copy_value(&self) -> Result<u64, YtbError> {
        self.core.completed_copy_value()
    }

    pub fn has_wait_failed(&self) -> bool {
        self.core.has_wait_failed()
    }

    pub fn mark_aborted(&self) {
        self.core.mark_aborted();
    }

    #[cfg(test)]
    pub(crate) fn aborted_flag_for_test(&self) -> Arc<AtomicBool> {
        self.core.aborted_flag_for_test()
    }

    #[cfg(test)]
    pub(super) fn completed_release_value(&self) -> Result<u64, YtbError> {
        self.core.completed_release_value()
    }

    #[cfg(test)]
    pub(super) fn simulate_unsignaled_signal_failure_for_test(&mut self) -> u64 {
        self.core.simulate_unsignaled_signal_failure_for_test()
    }

    pub fn wait_copy_value(&self, target_value: u64, timeout_ms: u32) -> Result<(), YtbError> {
        self.core.wait_copy_value(target_value, timeout_ms)
    }

    pub fn wait_copy_value_with_diag_lazy(
        &self,
        caller: &'static str,
        target_value: u64,
        timeout_ms: u32,
        on_timeout_src: impl FnOnce() -> (
            Option<windows::Win32::Graphics::Direct3D12::ID3D12Fence>,
            Option<u64>,
        ),
    ) -> Result<(), YtbError> {
        self.core.wait_copy_value_with_diag_lazy(
            caller,
            target_value,
            timeout_ms,
            None,
            on_timeout_src,
        )
    }

    #[cfg(test)]
    pub(super) fn wait_copy_value_with_diag(
        &self,
        caller: &'static str,
        target_value: u64,
        timeout_ms: u32,
        src_sync_fence: Option<&windows::Win32::Graphics::Direct3D12::ID3D12Fence>,
        src_sync_target: Option<u64>,
    ) -> Result<(), YtbError> {
        self.wait_copy_value_with_diag_lazy(caller, target_value, timeout_ms, || {
            (src_sync_fence.cloned(), src_sync_target)
        })
    }

    #[cfg(test)]
    pub(super) fn collect_fence_timeout_diag_for_test(
        &self,
        caller: &'static str,
        target_value: u64,
        timeout_ms: u32,
        src_sync_fence: Option<&windows::Win32::Graphics::Direct3D12::ID3D12Fence>,
        src_sync_target: Option<u64>,
    ) -> super::d3d12_share::D3d12FenceTimeoutDiag {
        self.core.collect_fence_timeout_diag(
            caller,
            target_value,
            timeout_ms,
            None,
            src_sync_fence,
            src_sync_target,
        )
    }

    /// `AVD3D12VAFrame` の `texture` / `subresource_index` / `sync_ctx` を
    /// 共有リングスロットへ GPU コピーし、D3D11 描画用フレームとコピー完了フェンス値を返す。
    #[allow(clippy::too_many_arguments)]
    pub fn copy_from_d3d12_resource(
        &mut self,
        src_texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        array_slice: u32,
        src_sync_fence: Option<&windows::Win32::Graphics::Direct3D12::ID3D12Fence>,
        src_sync_fence_value: u64,
        visible_width: u32,
        visible_height: u32,
        is_10bit: bool,
        cancel: &AtomicBool,
    ) -> Result<Option<(Arc<D3d11ZeroCopyFrame>, u64)>, YtbError> {
        let device_lock = self.shared.device_lock();
        let Some(submission) = self.core.submit_copy_from_d3d12_resource(
            self.shared.device(),
            src_texture,
            array_slice,
            src_sync_fence,
            src_sync_fence_value,
            visible_width,
            visible_height,
            is_10bit,
            cancel,
            &self.shared.device_invalidated,
            |new_pool| device_lock.register_d3d12_ring_pool(new_pool),
        )?
        else {
            return Ok(None);
        };
        let tex_width = submission.lease.pool.width;
        let tex_height = submission.lease.pool.height;
        let copy_fence_value = submission.copy_fence_value;
        let frame = Arc::new(D3d11ZeroCopyFrame {
            inner: D3d11ZeroCopyInner::SharedD3d12Slot {
                lease: submission.lease,
                copy_fence_value,
            },
            tex_width,
            tex_height,
            is_10bit,
            device_generation: self.shared.device_generation,
        });
        Ok(Some((frame, copy_fence_value)))
    }
}

pub(super) enum D3d11ZeroCopyInner {
    /// B-2 一次経路: デコーダ `Texture2DArray` スライスを GPU コピー 0 回で直接 SRV サンプルする。
    /// SRV は `FirstArraySlice = slice, ArraySize = 1` で生成しフレーム／デコーダの `Arc` 寿命に
    /// 紐付けるため、解放と同時に `Texture2DArray` 参照も破棄される。
    DirectArraySlice {
        srvs: Arc<DirectArraySrvs>,
        _owner: Arc<dyn Any + Send + Sync>,
    },
    /// B-1 自動退避経路: 同一デバイス内 `K = 5` 独立リングスロットをサンプルする。
    RingSlot { lease: Arc<D3d11RingSlotLease> },
    /// D3D12VA → D3D11 クロス API 共有経路（Issue #598 案 A-2）:
    /// 独立 `ID3D12Resource` 共有スロット（`K = 5`）と双方向共有フェンスで同期してサンプルする。
    SharedD3d12Slot {
        lease: Arc<D3d12RingSlotLease>,
        copy_fence_value: u64,
    },
}

/// D3D11VA ゼロコピーフレーム（`model::GpuVideoFrameHandle` の Windows 具象実装）。
pub struct D3d11ZeroCopyFrame {
    pub(super) inner: D3d11ZeroCopyInner,
    pub(super) tex_width: u32,
    pub(super) tex_height: u32,
    is_10bit: bool,
    pub(super) device_generation: u64,
}

// SAFETY: 内部の COM ビュー（`DirectArraySrvs`）・`Arc`・`D3d11RingSlotLease` は
// スレッド安全に所有権移動・参照カウント解放できる。
unsafe impl Send for D3d11ZeroCopyFrame {}
// SAFETY: 同上。生成後に内部リソースを書き換える操作はなく、共有参照は読み取りのみのため Sync は安全。
unsafe impl Sync for D3d11ZeroCopyFrame {}

impl std::fmt::Debug for D3d11ZeroCopyFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D3d11ZeroCopyFrame")
            .field("tex_width", &self.tex_width)
            .field("tex_height", &self.tex_height)
            .field("is_10bit", &self.is_10bit)
            .field("device_generation", &self.device_generation)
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
        device_generation: u64,
    ) -> Self {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` は有効な `ID3D11Texture2D` COM 参照、`&mut desc` は有効な出力先。
        unsafe { texture.GetDesc(&mut desc) };
        Self {
            inner: D3d11ZeroCopyInner::DirectArraySlice {
                srvs,
                _owner: owner,
            },
            tex_width: desc.Width.max(1),
            tex_height: desc.Height.max(1),
            is_10bit,
            device_generation,
        }
    }

    pub fn device_generation(&self) -> u64 {
        self.device_generation
    }

    pub(super) fn is_aborted_shared_d3d12(&self) -> bool {
        match &self.inner {
            D3d11ZeroCopyInner::SharedD3d12Slot {
                lease,
                copy_fence_value,
            } => lease
                .pool
                .is_copy_fence_aborted_and_unsignaled(*copy_fence_value),
            _ => false,
        }
    }

    #[cfg(test)]
    pub(super) fn slot_index_for_test(&self) -> usize {
        match &self.inner {
            D3d11ZeroCopyInner::SharedD3d12Slot { lease, .. } => lease.slot_index,
            D3d11ZeroCopyInner::RingSlot { lease } => lease.slot_index,
            D3d11ZeroCopyInner::DirectArraySlice { .. } => {
                panic!("slot_index_for_test requires ring slot frame")
            }
        }
    }

    #[cfg(test)]
    pub(super) fn clone_with_copy_fence_value_for_test(&self, copy_fence_value: u64) -> Self {
        let inner = match &self.inner {
            D3d11ZeroCopyInner::SharedD3d12Slot { lease, .. } => {
                D3d11ZeroCopyInner::SharedD3d12Slot {
                    lease: Arc::clone(lease),
                    copy_fence_value,
                }
            }
            _ => panic!("clone_with_copy_fence_value_for_test requires SharedD3d12Slot"),
        };
        Self {
            inner,
            tex_width: self.tex_width,
            tex_height: self.tex_height,
            is_10bit: self.is_10bit,
            device_generation: self.device_generation,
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

pub(super) fn create_array_nv12_p010_srvs(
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
    // SAFETY: `device` は `SetMultithreadProtected(TRUE)` 下の有効な `ID3D11Device`、`texture` は同デバイス上の
    // 有効な `ID3D11Texture2D`、`y_desc` は有効な SRV 記述子。生成された COM 所有権は `Option` が管理する。
    unsafe { device.CreateShaderResourceView(texture, Some(&y_desc), Some(&mut y_srv)) }
        .map_err(|e| YtbError::Render(format!("DirectArray Y SRV 作成失敗: {e}")))?;
    let mut uv_srv = None;
    // SAFETY: 同上、`uv_desc` で UV プレーン用 SRV を生成し COM 所有権を `Option` へ受け取る。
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
        // SAFETY: `device` は有効な `ID3D11Device`、`desc` は 2 の倍数整合済みの NV12/P010 記述子。
        // 生成された COM テクスチャ所有権は `Option<ID3D11Texture2D>` が管理する。
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| YtbError::Render(format!("ZeroCopy Ring Texture2D 作成失敗: {e}")))?;
        let texture =
            texture.ok_or_else(|| YtbError::Render("ZeroCopy Ring Texture2D が null".into()))?;
        let mut y_srv = None;
        // SAFETY: `device` と直前で生成した `texture` は同一デバイス上の有効な COM 参照であり、
        // `y_srv_desc` で Y プレーン用 SRV を生成して所有権を `Option` へ受け取る。
        unsafe { device.CreateShaderResourceView(&texture, Some(&y_srv_desc), Some(&mut y_srv)) }
            .map_err(|e| YtbError::Render(format!("ZeroCopy Ring Y SRV 作成失敗: {e}")))?;
        let mut uv_srv = None;
        // SAFETY: 同上、`uv_srv_desc` で UV プレーン用 SRV を生成して所有権を `Option` へ受け取る。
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
        #[cfg(test)]
        waiters: AtomicUsize::new(0),
    })
}

fn acquire_ring_slot(
    pool: &RingPoolInner,
    cancel: &AtomicBool,
    invalidated: &AtomicBool,
) -> Option<usize> {
    let mut free = crate::sync::lock_or_recover(&pool.free_indices);
    loop {
        if cancel.load(Ordering::Acquire) || invalidated.load(Ordering::Acquire) {
            return None;
        }
        if let Some(index) = free.pop() {
            return Some(index);
        }
        #[cfg(test)]
        pool.waiters.fetch_add(1, Ordering::Release);
        free = crate::sync::wait_or_recover(&pool.slot_available, free);
        #[cfg(test)]
        pool.waiters.fetch_sub(1, Ordering::Release);
    }
}
