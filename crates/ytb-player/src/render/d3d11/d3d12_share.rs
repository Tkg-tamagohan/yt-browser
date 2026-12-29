use std::collections::VecDeque;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, LUID, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_11_0, D3D_SRV_DIMENSION_TEXTURE2D};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Device1, ID3D11Device5, ID3D11DeviceContext4, ID3D11Fence,
    ID3D11ShaderResourceView, ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEXTURE2D_DESC,
};
use windows::Win32::Graphics::Direct3D12::{
    D3D12CreateDevice, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12Device,
    ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Resource, D3D12_BOX,
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_COMMAND_QUEUE_PRIORITY_NORMAL, D3D12_FENCE_FLAG_SHARED, D3D12_HEAP_FLAG_SHARED,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_BARRIER,
    D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_TRANSITION_BARRIER,
    D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, D3D12_TEXTURE_LAYOUT_UNKNOWN,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::error::YtbError;

/// D3D12VA → D3D11 クロス API 共有リングのスロット数（`K = 5`、Issue #598 案 A-2）。
pub(crate) const D3D12_ZERO_COPY_RING_SLOTS: usize = 5;

/// D3D12 コピー完了フェンス待機の上限時間（ミリ秒）。
/// デバイスロストやドライバ停止時に永久ハングせずフェイルクローズ退避できるよう有界にする。
pub const D3D12_FENCE_WAIT_TIMEOUT_MS: u32 = 2_000;

/// Win32 NT ハンドル（`CreateSharedHandle` / `CreateEventW`）の RAII ラッパ。
pub(super) struct OwnedHandle(HANDLE);

impl OwnedHandle {
    pub(super) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            // SAFETY: `self.0` は本構造体が独占所有する有効な Win32 カーネルハンドル。
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

// SAFETY: Win32 NT ハンドル（共有リソース・イベントハンドル）はスレッド間で所有権移転・クローズ安全。
unsafe impl Send for OwnedHandle {}
// SAFETY: 同上。`raw()` は読み取り専用コピーのみを返す。
unsafe impl Sync for OwnedHandle {}

fn luids_equal(a: LUID, b: LUID) -> bool {
    a.LowPart == b.LowPart && a.HighPart == b.HighPart
}

pub(crate) fn verify_d3d12_adapter_luid(
    d3d12_luid: LUID,
    target_luid: LUID,
) -> Result<(), YtbError> {
    if !luids_equal(d3d12_luid, target_luid) {
        return Err(YtbError::Render(format!(
            "D3D12 アダプタ LUID ({:08x}:{:08x}) が D3D11 アダプタ LUID ({:08x}:{:08x}) と一致しません",
            d3d12_luid.HighPart as u32,
            d3d12_luid.LowPart,
            target_luid.HighPart as u32,
            target_luid.LowPart
        )));
    }
    Ok(())
}

fn is_software_dxgi_adapter(desc: &windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_DESC1) -> bool {
    const MICROSOFT_VENDOR_ID: u32 = 0x1414;
    (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0
        || desc.VendorId == MICROSOFT_VENDOR_ID
}

fn create_luid_matched_d3d12_device(target_luid: LUID) -> Result<ID3D12Device, YtbError> {
    // SAFETY: `CreateDXGIFactory1` はスレッド安全に新規 DXGI ファクトリを生成し、COM 所有権を返す。
    let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1() }
        .map_err(|e| YtbError::Render(format!("DXGIFactory4 作成失敗: {e}")))?;
    // SAFETY: `factory` は有効な `IDXGIFactory4`。LUID 指定で対応アダプタを検索する。
    let adapter: IDXGIAdapter1 =
        unsafe { factory.EnumAdapterByLuid(target_luid) }.map_err(|e| {
            YtbError::Render(format!(
                "LUID ({:08x}:{:08x}) に一致する DXGI アダプタを取得できません: {e}",
                target_luid.HighPart as u32, target_luid.LowPart
            ))
        })?;
    // SAFETY: `adapter` は有効な `IDXGIAdapter1`（読み取り専用記述子取得）。
    let desc = unsafe { adapter.GetDesc1() }
        .map_err(|e| YtbError::Render(format!("DXGI アダプタ記述子の取得に失敗: {e}")))?;
    if is_software_dxgi_adapter(&desc) {
        return Err(YtbError::Render(
            "ソフトウェアアダプタ (WARP/Basic Render Driver) では D3D12 ゼロコピーを無効化します"
                .into(),
        ));
    }
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: `adapter` は有効なハードウェア `IDXGIAdapter1`。生成された `ID3D12Device` 所有権は `Option` が管理する。
    unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device) }
        .map_err(|e| YtbError::Render(format!("D3D12CreateDevice 失敗: {e}")))?;
    let device =
        device.ok_or_else(|| YtbError::Render("D3D12CreateDevice が null を返しました".into()))?;
    // SAFETY: `device` は直前に生成した有効な `ID3D12Device`（読み取り専用 LUID 照会）。
    let actual_luid = unsafe { device.GetAdapterLuid() };
    verify_d3d12_adapter_luid(actual_luid, target_luid)?;
    Ok(device)
}

fn create_shared_fence_pair(
    d3d12_device: &ID3D12Device,
    d3d11_device5: &ID3D11Device5,
    label: &str,
) -> Result<(ID3D12Fence, ID3D11Fence), YtbError> {
    // SAFETY: `d3d12_device` は有効な `ID3D12Device`。共有フラグ付きフェンスを初期値 0 で生成する。
    let d3d12_fence: ID3D12Fence = unsafe { d3d12_device.CreateFence(0, D3D12_FENCE_FLAG_SHARED) }
        .map_err(|e| YtbError::Render(format!("D3D12 共有フェンス({label})作成失敗: {e}")))?;
    // SAFETY: `d3d12_fence` は同一デバイス上の共有可能フェンスであり、NT ハンドルは `OwnedHandle` で必ず解放する。
    let handle = unsafe {
        d3d12_device.CreateSharedHandle(&d3d12_fence, None, GENERIC_ALL.0, PCWSTR::null())
    }
    .map_err(|e| {
        YtbError::Render(format!(
            "D3D12 フェンス({label}) CreateSharedHandle 失敗: {e}"
        ))
    })?;
    let owned_handle = OwnedHandle(handle);
    let mut d3d11_fence: Option<ID3D11Fence> = None;
    // SAFETY: `owned_handle` は直前の `CreateSharedHandle` 由来 NT ハンドル。`OpenSharedFence` 完了後に
    // `owned_handle` が Drop されても D3D11 側のカーネルオブジェクト参照は保持される。
    unsafe { d3d11_device5.OpenSharedFence(owned_handle.raw(), &mut d3d11_fence) }
        .map_err(|e| YtbError::Render(format!("D3D11 OpenSharedFence({label}) 失敗: {e}")))?;
    let d3d11_fence = d3d11_fence
        .ok_or_else(|| YtbError::Render(format!("D3D11 OpenSharedFence({label}) が null")))?;
    Ok((d3d12_fence, d3d11_fence))
}

pub(super) fn create_event_handle() -> Result<OwnedHandle, YtbError> {
    // SAFETY: 引数はすべて既定の自動リセット・非シグナル匿名イベント作成。ハンドルは `OwnedHandle` で解放する。
    let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
        .map_err(|e| YtbError::Render(format!("D3D12 フェンス待機イベント作成失敗: {e}")))?;
    Ok(OwnedHandle(handle))
}

pub(super) fn wait_fence_event_bounded(
    fence: &ID3D12Fence,
    target_value: u64,
    event: HANDLE,
    timeout_ms: u32,
) -> Result<(), YtbError> {
    if target_value == 0 {
        return Ok(());
    }
    // SAFETY: `fence` は有効な `ID3D12Fence`。`u64::MAX` はデバイスロストを示すセンチネル値。
    let initial_completed = unsafe { fence.GetCompletedValue() };
    if initial_completed == u64::MAX {
        return Err(YtbError::Render(
            "D3D12 フェンスがデバイスロスト状態 (u64::MAX) です".into(),
        ));
    }
    if initial_completed >= target_value {
        return Ok(());
    }
    if timeout_ms == 0 {
        return Err(YtbError::Render(format!(
            "D3D12 フェンス待機がタイムアウトしました (target={target_value}, completed={initial_completed})"
        )));
    }
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    // SAFETY: `fence` と `event` は有効。擬似起床（遅延到着した過去イベント等）時の再待機で
    // 同じ `(target_value, event)` を二重登録すると到達時に余分なシグナルが自動リセットイベントへ
    // 残留するため、1 回の待機につき 1 回だけ登録する（未到達の登録は擬似起床後も D3D12 側に維持される）。
    unsafe { fence.SetEventOnCompletion(target_value, event) }
        .map_err(|e| YtbError::Render(format!("D3D12 SetEventOnCompletion 失敗: {e}")))?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // SAFETY: タイムアウト確定前の最終完了確認。
            let completed = unsafe { fence.GetCompletedValue() };
            if completed == u64::MAX {
                return Err(YtbError::Render(
                    "D3D12 フェンスがデバイスロスト状態 (u64::MAX) です".into(),
                ));
            }
            if completed >= target_value {
                return Ok(());
            }
            return Err(YtbError::Render(format!(
                "D3D12 フェンス待機がタイムアウトしました (target={target_value}, completed={completed})"
            )));
        }
        let remaining_ms = remaining.as_millis().clamp(1, u128::from(u32::MAX)) as u32;
        // SAFETY: `event` は有効な Win32 自動リセットイベントハンドルであり、有界タイムアウトで待機する。
        let wait_res = unsafe { WaitForSingleObject(event, remaining_ms) };
        if wait_res != WAIT_OBJECT_0 {
            return Err(YtbError::Render(format!(
                "D3D12 フェンス待機が失敗またはタイムアウトしました (target={target_value}, wait_res={})",
                wait_res.0
            )));
        }
        // SAFETY: `fence` は有効な `ID3D12Fence`。`WAIT_OBJECT_0` 起床後に到達を必ず検証する。
        let completed = unsafe { fence.GetCompletedValue() };
        if completed == u64::MAX {
            return Err(YtbError::Render(
                "D3D12 フェンスがデバイスロスト状態 (u64::MAX) です".into(),
            ));
        }
        if completed >= target_value {
            return Ok(());
        }
    }
}

#[cfg(test)]
pub(super) fn wait_fence_event_bounded_for_test(
    fence: &ID3D12Fence,
    target_value: u64,
    event: HANDLE,
    timeout_ms: u32,
) -> Result<(), YtbError> {
    wait_fence_event_bounded(fence, target_value, event, timeout_ms)
}

/// D3D12VA と D3D11 描画器の間で共有するクロス API 同期コンテキスト。
/// `d3d12_to_d3d11_fence`（D3D12 コピー完了 → D3D11 読み取り許可）と
/// `d3d11_to_d3d12_fence`（D3D11 読み取り完了 → D3D12 スロット再利用許可）の
/// 2 本の単方向共有フェンスで双方向 GPU 順序を保証する。
pub struct D3d12CrossApiContext {
    device: ID3D12Device,
    copy_queue: ID3D12CommandQueue,
    d3d12_to_d3d11_fence: ID3D12Fence,
    d3d11_wait_fence: ID3D11Fence,
    d3d11_to_d3d12_fence: ID3D12Fence,
    d3d11_release_fence: ID3D11Fence,
    /// 同一 `D3d12CrossApiContext` が生成する全共有リングプール間で単調増加させるリリースフェンス値。
    /// 解像度・ビット深度切替で新プールを作っても値が巻き戻らないようにコンテキスト側で共有する。
    next_release_value: Arc<AtomicU64>,
    /// D3D12 側でコピー失敗・デバイスロスト・途中退避が発生したことを D3D11 描画・計算経路へ伝える共有フラグ。
    aborted: Arc<AtomicBool>,
    copy_event: OwnedHandle,
    adapter_luid: LUID,
}

// SAFETY: `ID3D12Device` / `ID3D12CommandQueue` / `ID3D12Fence` / `ID3D11Fence` / `OwnedHandle` は
// いずれも生成後不変または COM/OS レベルでスレッド安全であり、別スレッドへの所有権移動は安全。
unsafe impl Send for D3d12CrossApiContext {}
// SAFETY: 同上。`copy_queue` の提出は単一デコードスレッド（`&mut D3d12CrossApiRingCore`）に限定される。
unsafe impl Sync for D3d12CrossApiContext {}

impl D3d12CrossApiContext {
    pub(crate) fn create_for_d3d11(
        target_luid: LUID,
        d3d11_device: &ID3D11Device,
    ) -> Result<Self, YtbError> {
        // D3D11 側で OpenSharedResource1 / OpenSharedFence / Context4::Wait+Signal が使えるか先行検証する。
        let _d3d11_device1: ID3D11Device1 = d3d11_device.cast().map_err(|e| {
            YtbError::Render(format!(
                "ID3D11Device1 を取得できません (OpenSharedResource1 不可): {e}"
            ))
        })?;
        let d3d11_device5: ID3D11Device5 = d3d11_device.cast().map_err(|e| {
            YtbError::Render(format!(
                "ID3D11Device5 を取得できません (OpenSharedFence 不可): {e}"
            ))
        })?;
        // SAFETY: `d3d11_device` は有効な `ID3D11Device`。即座に `ID3D11DeviceContext4` 対応のみ検証する。
        let d3d11_ctx = unsafe { d3d11_device.GetImmediateContext() }
            .map_err(|e| YtbError::Render(format!("ID3D11DeviceContext 取得失敗: {e}")))?;
        let _d3d11_ctx4: ID3D11DeviceContext4 = d3d11_ctx.cast().map_err(|e| {
            YtbError::Render(format!(
                "ID3D11DeviceContext4 を取得できません (Wait/Signal 不可): {e}"
            ))
        })?;

        let device = create_luid_matched_d3d12_device(target_luid)?;
        let queue_desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
            Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
            NodeMask: 0,
        };
        // SAFETY: `device` は有効な `ID3D12Device`、`queue_desc` は有効な DIRECT キュー記述子。
        let copy_queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&queue_desc) }
            .map_err(|e| YtbError::Render(format!("D3D12 DIRECT CommandQueue 作成失敗: {e}")))?;
        let (d3d12_to_d3d11_fence, d3d11_wait_fence) =
            create_shared_fence_pair(&device, &d3d11_device5, "d3d12_to_d3d11")?;
        let (d3d11_to_d3d12_fence, d3d11_release_fence) =
            create_shared_fence_pair(&device, &d3d11_device5, "d3d11_to_d3d12")?;
        let copy_event = create_event_handle()?;

        Ok(Self {
            device,
            copy_queue,
            d3d12_to_d3d11_fence,
            d3d11_wait_fence,
            d3d11_to_d3d12_fence,
            d3d11_release_fence,
            next_release_value: Arc::new(AtomicU64::new(1)),
            aborted: Arc::new(AtomicBool::new(false)),
            copy_event,
            adapter_luid: target_luid,
        })
    }

    pub(crate) fn d3d12_device(&self) -> &ID3D12Device {
        &self.device
    }

    #[allow(dead_code)]
    pub(crate) fn adapter_luid(&self) -> LUID {
        self.adapter_luid
    }

    pub(crate) fn device_removed_reason(&self) -> Result<(), u32> {
        // SAFETY: `self.device` は有効な `ID3D12Device`（読み取り専用デバイスロスト照会）。
        unsafe { self.device.GetDeviceRemovedReason() }.map_err(|e| e.code().0 as u32)
    }
}

pub(super) struct D3d12RingSlotEntry {
    _d3d12_resource: ID3D12Resource,
    cmd_allocator: ID3D12CommandAllocator,
    _d3d11_texture: ID3D11Texture2D,
    pub(super) y_srv: ID3D11ShaderResourceView,
    pub(super) uv_srv: ID3D11ShaderResourceView,
    copy_done_value: AtomicU64,
    last_copy_d3d11_wait_target: AtomicU64,
    last_copy_src_sync_target: AtomicU64,
    pub(super) last_release_value: AtomicU64,
}

pub(super) struct D3d12RingPoolInner {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) is_10bit: bool,
    pub(super) slots: Vec<D3d12RingSlotEntry>,
    pub(super) d3d11_wait_fence: ID3D11Fence,
    pub(super) d3d11_release_fence: ID3D11Fence,
    d3d12_to_d3d11_fence: ID3D12Fence,
    pub(super) next_release_value: Arc<AtomicU64>,
    aborted: Arc<AtomicBool>,
    free_indices: Mutex<VecDeque<usize>>,
    slot_available: Condvar,
    #[cfg(test)]
    waiters: AtomicUsize,
}

// SAFETY: 保持する COM リソース・SRV・フェンスはいずれも参照カウントがスレッド安全であり、
// 各スロットの再利用排他は `free_indices`（`Mutex`）と双方向共有フェンスで保護される。
unsafe impl Send for D3d12RingPoolInner {}
// SAFETY: 同上。D3D11 側の `Wait`/`Signal`/描画は `device_lock` 下で直列化される。
unsafe impl Sync for D3d12RingPoolInner {}

impl D3d12RingPoolInner {
    pub(super) fn wake_waiters(&self) {
        let _free = crate::sync::lock_or_recover(&self.free_indices);
        drop(_free);
        self.slot_available.notify_all();
    }

    pub(super) fn is_copy_fence_aborted_and_unsignaled(&self, copy_fence_value: u64) -> bool {
        if !self.aborted.load(Ordering::Acquire) {
            return false;
        }
        // SAFETY: `d3d12_to_d3d11_fence` は有効な `ID3D12Fence`。
        let completed = unsafe { self.d3d12_to_d3d11_fence.GetCompletedValue() };
        completed == u64::MAX || completed < copy_fence_value
    }

    #[cfg(test)]
    pub(super) fn waiter_count(&self) -> usize {
        self.waiters.load(Ordering::Acquire)
    }
}

pub(super) struct D3d12RingSlotLease {
    pub(super) pool: Arc<D3d12RingPoolInner>,
    pub(super) slot_index: usize,
}

impl Drop for D3d12RingSlotLease {
    fn drop(&mut self) {
        // D3D11 側は `draw_gpu_frame_locked` / `dispatch_peak_compute_locked` 内で
        // `Signal(d3d11_release_fence, release_val)` と `last_release_value.fetch_max(...)` を
        // 完了してから `&D3d11ZeroCopyFrame`（本 lease を所有）を手放す。
        // D3D12 側はそのスロットを再利用する前に `copy_queue.Wait(d3d11_to_d3d12_fence, last_release_value)`
        // を GPU 発行するため、即時返却しても GPU 上書きレースは起きない。
        let mut free = crate::sync::lock_or_recover(&self.pool.free_indices);
        free.push_back(self.slot_index);
        self.pool.slot_available.notify_one();
    }
}

struct SlotReturnGuard<'a> {
    pool: &'a D3d12RingPoolInner,
    slot_index: usize,
    armed: bool,
}

impl Drop for SlotReturnGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut free = crate::sync::lock_or_recover(&self.pool.free_indices);
            free.push_back(self.slot_index);
            self.pool.slot_available.notify_one();
        }
    }
}

pub(super) struct D3d12CopySubmission {
    pub(super) lease: Arc<D3d12RingSlotLease>,
    pub(super) copy_fence_value: u64,
}

/// D3D12 クロス API フェンス待機失敗／タイムアウト時の構造化診断スナップショット（Issue #626 Wave 2C）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct D3d12FenceTimeoutDiag {
    pub caller: &'static str,
    pub timeout_ms: u32,
    pub d3d12_to_d3d11_target: u64,
    pub d3d12_to_d3d11_completed: u64,
    pub d3d12_last_signaled: u64,
    pub d3d11_to_d3d12_target: u64,
    pub d3d11_to_d3d12_completed: u64,
    pub src_sync_target: Option<u64>,
    pub src_sync_completed: Option<u64>,
    pub d3d12_device_removed_hr: u32,
}

impl D3d12FenceTimeoutDiag {
    pub(super) fn log_warn(&self, err: &YtbError) {
        tracing::warn!(
            caller = self.caller,
            timeout_ms = self.timeout_ms,
            d3d12_to_d3d11_target = self.d3d12_to_d3d11_target,
            d3d12_to_d3d11_completed = self.d3d12_to_d3d11_completed,
            d3d12_last_signaled = self.d3d12_last_signaled,
            d3d11_to_d3d12_target = self.d3d11_to_d3d12_target,
            d3d11_to_d3d12_completed = self.d3d11_to_d3d12_completed,
            src_sync_target = ?self.src_sync_target,
            src_sync_completed = ?self.src_sync_completed,
            d3d12_device_removed_hr = %format_args!("0x{:08x}", self.d3d12_device_removed_hr),
            error = %err,
            "D3D12 フェンス完了待機が失敗またはタイムアウトしました"
        );
    }
}

pub(super) struct D3d12CrossApiRingCore {
    ctx: D3d12CrossApiContext,
    cmd_list: Option<ID3D12GraphicsCommandList>,
    pool: Option<Arc<D3d12RingPoolInner>>,
    next_copy_fence_value: u64,
    last_d3d11_release_target: AtomicU64,
    last_src_sync_target: AtomicU64,
    fence_wait_failed: AtomicBool,
}

// SAFETY: `D3d12CrossApiRingCore` は単一デコードスレッドが独占所有（`&mut self`）して操作し、
// 別スレッドへの移動のみを行う。
unsafe impl Send for D3d12CrossApiRingCore {}

impl D3d12CrossApiRingCore {
    pub(super) fn new(ctx: D3d12CrossApiContext) -> Self {
        Self {
            ctx,
            cmd_list: None,
            pool: None,
            next_copy_fence_value: 1,
            last_d3d11_release_target: AtomicU64::new(0),
            last_src_sync_target: AtomicU64::new(0),
            fence_wait_failed: AtomicBool::new(false),
        }
    }

    pub(super) fn has_wait_failed(&self) -> bool {
        self.fence_wait_failed.load(Ordering::Acquire)
    }

    pub(super) fn mark_aborted(&self) {
        self.fence_wait_failed.store(true, Ordering::Release);
        self.ctx.aborted.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(super) fn aborted_flag_for_test(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.ctx.aborted)
    }

    #[cfg(test)]
    pub(super) fn completed_release_value(&self) -> Result<u64, YtbError> {
        // SAFETY: `d3d11_to_d3d12_fence` は有効な `ID3D12Fence`。
        let completed = unsafe { self.ctx.d3d11_to_d3d12_fence.GetCompletedValue() };
        if completed == u64::MAX {
            return Err(YtbError::Render(
                "D3D11→D3D12 共有フェンスがデバイスロスト状態です".into(),
            ));
        }
        Ok(completed)
    }

    #[cfg(test)]
    pub(super) fn simulate_unsignaled_signal_failure_for_test(&mut self) -> u64 {
        let unsignaled = self.next_copy_fence_value;
        self.next_copy_fence_value = unsignaled + 1;
        self.mark_aborted();
        unsignaled
    }

    pub(super) fn context(&self) -> &D3d12CrossApiContext {
        &self.ctx
    }

    pub(super) fn completed_copy_value(&self) -> Result<u64, YtbError> {
        // SAFETY: `d3d12_to_d3d11_fence` は有効な `ID3D12Fence`。
        let completed = unsafe { self.ctx.d3d12_to_d3d11_fence.GetCompletedValue() };
        if completed == u64::MAX {
            self.mark_aborted();
            return Err(YtbError::Render(
                "D3D12 コピー完了フェンスがデバイスロスト状態 (u64::MAX) です".into(),
            ));
        }
        Ok(completed)
    }

    pub(super) fn collect_fence_timeout_diag(
        &self,
        caller: &'static str,
        target_value: u64,
        timeout_ms: u32,
        d3d11_release_target_override: Option<u64>,
        src_sync_fence: Option<&ID3D12Fence>,
        src_sync_target_override: Option<u64>,
    ) -> D3d12FenceTimeoutDiag {
        // SAFETY: 各フェンスは有効な `ID3D12Fence`（読み取り専用完了値照会）。
        let d3d12_to_d3d11_completed = unsafe { self.ctx.d3d12_to_d3d11_fence.GetCompletedValue() };
        // SAFETY: `d3d11_to_d3d12_fence` は有効な `ID3D12Fence`。
        let d3d11_to_d3d12_completed = unsafe { self.ctx.d3d11_to_d3d12_fence.GetCompletedValue() };
        // タイムアウト時のみ現在のプール（5 スロット）から `copy_done_value == target_value` を探索し、
        // 対象コピーに紐づく正確な `d3d11_to_d3d12` / `src_sync` 待機値を復元する。
        let matched_slot = self.pool.as_ref().and_then(|pool| {
            pool.slots
                .iter()
                .find(|s| s.copy_done_value.load(Ordering::Acquire) == target_value)
        });
        let d3d11_to_d3d12_target = d3d11_release_target_override
            .or_else(|| matched_slot.map(|s| s.last_copy_d3d11_wait_target.load(Ordering::Acquire)))
            .unwrap_or_else(|| self.last_d3d11_release_target.load(Ordering::Acquire));
        let resolved_slot_src_target = matched_slot
            .map(|s| s.last_copy_src_sync_target.load(Ordering::Acquire))
            .map(|v| (v > 0).then_some(v));
        let (src_sync_target, src_sync_completed) = match (src_sync_fence, src_sync_target_override)
        {
            (Some(fence), target_opt) => {
                // SAFETY: `fence` は呼出元が保持する有効な `ID3D12Fence` 参照。
                let completed = unsafe { fence.GetCompletedValue() };
                (target_opt, Some(completed))
            }
            (None, Some(target)) => (Some(target), None),
            (None, None) => {
                let target = match resolved_slot_src_target {
                    Some(slot_val) => slot_val,
                    None => {
                        let last = self.last_src_sync_target.load(Ordering::Acquire);
                        (last > 0).then_some(last)
                    }
                };
                (target, None)
            }
        };
        let d3d12_device_removed_hr = match self.ctx.device_removed_reason() {
            Ok(()) => 0,
            Err(hr) => hr,
        };
        D3d12FenceTimeoutDiag {
            caller,
            timeout_ms,
            d3d12_to_d3d11_target: target_value,
            d3d12_to_d3d11_completed,
            d3d12_last_signaled: self.next_copy_fence_value.saturating_sub(1),
            d3d11_to_d3d12_target,
            d3d11_to_d3d12_completed,
            src_sync_target,
            src_sync_completed,
            d3d12_device_removed_hr,
        }
    }

    pub(super) fn wait_copy_value(
        &self,
        target_value: u64,
        timeout_ms: u32,
    ) -> Result<(), YtbError> {
        self.wait_copy_value_with_diag_lazy(
            "d3d12_share::wait_copy_value",
            target_value,
            timeout_ms,
            None,
            || (None, None),
        )
    }

    pub(super) fn wait_copy_value_with_diag_lazy(
        &self,
        caller: &'static str,
        target_value: u64,
        timeout_ms: u32,
        d3d11_release_target_override: Option<u64>,
        on_timeout_src: impl FnOnce() -> (Option<ID3D12Fence>, Option<u64>),
    ) -> Result<(), YtbError> {
        if self.has_wait_failed() {
            return Err(YtbError::Render(
                "D3D12 フェンスが既に失敗状態のため完了待機を中断しました".into(),
            ));
        }
        wait_fence_event_bounded(
            &self.ctx.d3d12_to_d3d11_fence,
            target_value,
            self.ctx.copy_event.raw(),
            timeout_ms,
        )
        .inspect_err(|err| {
            let (src_sync_fence, src_sync_target_override) = on_timeout_src();
            let diag = self.collect_fence_timeout_diag(
                caller,
                target_value,
                timeout_ms,
                d3d11_release_target_override,
                src_sync_fence.as_ref(),
                src_sync_target_override,
            );
            self.mark_aborted();
            diag.log_warn(err);
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn submit_copy_from_d3d12_resource(
        &mut self,
        d3d11_device: &ID3D11Device,
        src_texture: &ID3D12Resource,
        array_slice: u32,
        src_sync_fence: Option<&ID3D12Fence>,
        src_sync_fence_value: u64,
        visible_width: u32,
        visible_height: u32,
        is_10bit: bool,
        cancel: &AtomicBool,
        invalidated: &AtomicBool,
        on_new_pool: impl FnOnce(&Arc<D3d12RingPoolInner>),
    ) -> Result<Option<D3d12CopySubmission>, YtbError> {
        if invalidated.load(Ordering::Acquire) {
            return Err(YtbError::Render(
                "D3D11 デバイスが失効済みのため D3D12 共有コピーを中断しました".into(),
            ));
        }
        if self.has_wait_failed() {
            return Err(YtbError::Render(
                "D3D12 フェンスが既に失敗状態のため共有コピーを中断しました".into(),
            ));
        }
        self.ctx.device_removed_reason().map_err(|hr| {
            self.mark_aborted();
            YtbError::Render(format!("D3D12 デバイスがロストしています (0x{hr:08x})"))
        })?;

        if visible_width == 0 || visible_height == 0 {
            return Err(YtbError::Render(format!(
                "D3D12VA ソース可視寸法 ({visible_width}x{visible_height}) が 0 です"
            )));
        }
        let aligned_w = visible_width.checked_next_multiple_of(2).ok_or_else(|| {
            YtbError::Render(format!(
                "D3D12VA ソース可視幅 ({visible_width}) の 2 バイト整列がオーバーフローしました"
            ))
        })?;
        let aligned_h = visible_height.checked_next_multiple_of(2).ok_or_else(|| {
            YtbError::Render(format!(
                "D3D12VA ソース可視高 ({visible_height}) の 2 バイト整列がオーバーフローしました"
            ))
        })?;

        // SAFETY: `src_texture` は有効な `ID3D12Resource` COM 参照（読み取り専用記述子取得）。
        let src_desc = unsafe { src_texture.GetDesc() };
        if src_desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D {
            return Err(YtbError::Render(
                "D3D12VA ソースリソースが Texture2D ではありません".into(),
            ));
        }
        let array_size = u32::from(src_desc.DepthOrArraySize.max(1));
        if array_slice >= array_size {
            return Err(YtbError::Render(format!(
                "D3D12VA subresource_index={array_slice} が DepthOrArraySize={array_size} を超えています"
            )));
        }
        let expected_fmt = if is_10bit {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        };
        if src_desc.Format != expected_fmt {
            return Err(YtbError::Render(format!(
                "D3D12VA ソースフォーマット ({:?}) が期待値 ({expected_fmt:?}) と一致しません",
                src_desc.Format
            )));
        }
        if u64::from(aligned_w) > src_desc.Width || aligned_h > src_desc.Height {
            return Err(YtbError::Render(format!(
                "D3D12VA 可視寸法 ({aligned_w}x{aligned_h}) がソーステクスチャ寸法 ({}x{}) を超えています",
                src_desc.Width, src_desc.Height
            )));
        }
        let copy_w = aligned_w;
        let copy_h = aligned_h;

        let pool = match self.pool.as_ref() {
            Some(existing)
                if existing.width == aligned_w
                    && existing.height == aligned_h
                    && existing.is_10bit == is_10bit =>
            {
                Arc::clone(existing)
            }
            _ => {
                // 解像度・ビット深度切替時は旧プールの最後のコピー完了を有界待機してから差し替える。
                // 失敗・タイムアウト時はフェイルクローズして新プール確保やコマンドリスト再利用を行わない。
                if self.next_copy_fence_value > 1 {
                    self.wait_copy_value_with_diag_lazy(
                        "d3d12_share::submit_copy_pool_drain",
                        self.next_copy_fence_value - 1,
                        D3D12_FENCE_WAIT_TIMEOUT_MS,
                        None,
                        || (None, None),
                    )?;
                }
                let new_pool = Arc::new(create_d3d12_shared_ring_pool(
                    &self.ctx,
                    d3d11_device,
                    aligned_w,
                    aligned_h,
                    is_10bit,
                )?);
                if self.cmd_list.is_none() {
                    // SAFETY: `device` と先頭スロットの `cmd_allocator` は有効。作成直後に Close し再利用可能にする。
                    let list: ID3D12GraphicsCommandList = unsafe {
                        self.ctx.device.CreateCommandList(
                            0,
                            D3D12_COMMAND_LIST_TYPE_DIRECT,
                            &new_pool.slots[0].cmd_allocator,
                            None,
                        )
                    }
                    .map_err(|e| YtbError::Render(format!("D3D12 CommandList 作成失敗: {e}")))?;
                    // SAFETY: 作成直後の開状態コマンドリストを閉じる。
                    unsafe { list.Close() }.map_err(|e| {
                        YtbError::Render(format!("D3D12 CommandList 初期 Close 失敗: {e}"))
                    })?;
                    self.cmd_list = Some(list);
                }
                on_new_pool(&new_pool);
                self.pool = Some(Arc::clone(&new_pool));
                new_pool
            }
        };

        let Some(slot_index) = acquire_d3d12_slot(&pool, cancel, invalidated) else {
            if invalidated.load(Ordering::Acquire) && !cancel.load(Ordering::Acquire) {
                return Err(YtbError::Render(
                    "D3D11 デバイスが失効済みのため D3D12 リング待機を中断しました".into(),
                ));
            }
            return Ok(None);
        };
        let mut return_guard = SlotReturnGuard {
            pool: &pool,
            slot_index,
            armed: true,
        };
        if invalidated.load(Ordering::Acquire) {
            return Err(YtbError::Render(
                "D3D11 デバイスが失効済みのため D3D12 共有コピーを中断しました".into(),
            ));
        }

        let slot = &pool.slots[slot_index];
        let prev_copy_val = slot.copy_done_value.load(Ordering::Acquire);
        if prev_copy_val > 0 {
            let slot_d3d11_wait_val = slot.last_copy_d3d11_wait_target.load(Ordering::Acquire);
            let slot_src_val = slot.last_copy_src_sync_target.load(Ordering::Acquire);
            self.wait_copy_value_with_diag_lazy(
                "d3d12_share::submit_copy_slot_reuse",
                prev_copy_val,
                D3D12_FENCE_WAIT_TIMEOUT_MS,
                Some(slot_d3d11_wait_val),
                || (None, (slot_src_val > 0).then_some(slot_src_val)),
            )?;
        }

        let cmd_list = self
            .cmd_list
            .as_ref()
            .ok_or_else(|| YtbError::Render("D3D12 CommandList が未初期化です".into()))?;

        // SAFETY: 直前で `prev_copy_val` の GPU 完了を確認済みのため `cmd_allocator.Reset()` は安全。
        unsafe { slot.cmd_allocator.Reset() }
            .map_err(|e| YtbError::Render(format!("D3D12 CommandAllocator Reset 失敗: {e}")))?;
        // SAFETY: `cmd_list` は直近で Close 済み、`cmd_allocator` は直前で Reset 済み。
        unsafe { cmd_list.Reset(&slot.cmd_allocator, None) }
            .map_err(|e| YtbError::Render(format!("D3D12 CommandList Reset 失敗: {e}")))?;

        let mip_levels = u32::from(src_desc.MipLevels.max(1));
        let src_y_sub = array_slice * mip_levels;
        let src_uv_sub = src_y_sub + mip_levels * array_size;

        // Plane 0 (Y プレーン) の可視領域コピー。
        let mut dst_y_loc = texture_copy_subresource(&slot._d3d12_resource, 0);
        let mut src_y_loc = texture_copy_subresource(src_texture, src_y_sub);
        let y_box = D3D12_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: copy_w,
            bottom: copy_h,
            back: 1,
        };
        // Plane 1 (UV プレーン: 4:2:0 なので縦横 1/2 テクセル寸法)。
        let mut dst_uv_loc = texture_copy_subresource(&slot._d3d12_resource, 1);
        let mut src_uv_loc = texture_copy_subresource(src_texture, src_uv_sub);
        let uv_box = D3D12_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: copy_w / 2,
            bottom: copy_h / 2,
            back: 1,
        };
        // 書き込み先の `slot._d3d12_resource`（サブリソース 0, 1）のみ明示 Transition バリアで遷移する。
        // `D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES` は使わず、また読み取り専用の `src_texture` には
        // 明示バリアを発行しない。非 `ALLOW_SIMULTANEOUS_ACCESS` の FFmpeg `AVD3D12VAFrame` に対して
        // `DIRECT` キューで `COMMON` ⇔ `COPY_SOURCE` を明示遷移すると、非 `REFERENCE_ONLY` GPU 上で
        // FFmpeg `VIDEO_DECODE` キューの `COMMON` ⇔ `VIDEO_DECODE_READ` と同時遷移競合し得るため、
        // D3D12 仕様の暗黙昇格（`COMMON -> COPY_SOURCE`）と `ExecuteCommandLists` 完了時の
        // 暗黙減衰（読み取り専用状態 → `COMMON`）へ委ねる。
        let mut pre_barriers = [
            transition_barrier(
                &slot._d3d12_resource,
                0,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            ),
            transition_barrier(
                &slot._d3d12_resource,
                1,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            ),
        ];
        let mut post_barriers = [
            transition_barrier(
                &slot._d3d12_resource,
                0,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COMMON,
            ),
            transition_barrier(
                &slot._d3d12_resource,
                1,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COMMON,
            ),
        ];
        // SAFETY: `cmd_list` は開状態。`src_texture` と `slot._d3d12_resource` は同一 `ID3D12Device` 上の
        // 有効な NV12/P010 リソースであり、両プレーンのサブリソース番号と `D3D12_BOX` 範囲を事前検証済み。
        // AMD Radeon SDMA (`COPY` キュー) での NV12/P010 Plane 1 破損を避けるため `DIRECT` キューを使い、
        // `src_texture` は読み取り専用 `COPY_SOURCE` への暗黙昇格・完了時 `COMMON` 減衰に委ね、
        // `slot._d3d12_resource` のサブリソース 0/1 のみ `COMMON` ⇔ `COPY_DEST` を明示遷移する。
        // `drop_transition_barriers` と `ManuallyDrop::drop` で加算済み COM 参照カウントを確実に解放する。
        let close_res = unsafe {
            cmd_list.ResourceBarrier(&pre_barriers);
            cmd_list.CopyTextureRegion(&dst_y_loc, 0, 0, 0, &src_y_loc, Some(&y_box));
            cmd_list.CopyTextureRegion(&dst_uv_loc, 0, 0, 0, &src_uv_loc, Some(&uv_box));
            cmd_list.ResourceBarrier(&post_barriers);
            drop_transition_barriers(&mut pre_barriers);
            drop_transition_barriers(&mut post_barriers);
            std::mem::ManuallyDrop::drop(&mut dst_y_loc.pResource);
            std::mem::ManuallyDrop::drop(&mut src_y_loc.pResource);
            std::mem::ManuallyDrop::drop(&mut dst_uv_loc.pResource);
            std::mem::ManuallyDrop::drop(&mut src_uv_loc.pResource);
            cmd_list.Close()
        };
        close_res.map_err(|e| YtbError::Render(format!("D3D12 CommandList Close 失敗: {e}")))?;

        // D3D11 → D3D12: 前回このスロットを参照していた D3D11 描画・計算の完了を GPU Wait する。
        let release_val = slot.last_release_value.load(Ordering::Acquire);
        if release_val > 0 {
            // SAFETY: `d3d11_to_d3d12_fence` は有効な `ID3D12Fence`。
            let completed_release = unsafe { self.ctx.d3d11_to_d3d12_fence.GetCompletedValue() };
            if completed_release == u64::MAX {
                self.mark_aborted();
                return Err(YtbError::Render(
                    "D3D11→D3D12 共有フェンスがデバイスロスト状態です".into(),
                ));
            }
            if completed_release < release_val {
                // SAFETY: `copy_queue` と `d3d11_to_d3d12_fence` は同一デバイス上の有効な COM 参照。
                unsafe {
                    self.ctx
                        .copy_queue
                        .Wait(&self.ctx.d3d11_to_d3d12_fence, release_val)
                }
                .map_err(|e| {
                    self.mark_aborted();
                    YtbError::Render(format!("D3D12 Queue Wait(D3D11 release) 失敗: {e}"))
                })?;
            }
        }

        // FFmpeg デコーダ → D3D12 DIRECT キュー: `AVD3D12VAFrame::sync_ctx` を GPU Wait する。
        let committed_src_sync_val = if let Some(src_fence) = src_sync_fence {
            if src_sync_fence_value > 0 {
                // SAFETY: `copy_queue` と FFmpeg 由来の `src_fence` は同一 `ID3D12Device` 上の有効な COM 参照。
                unsafe { self.ctx.copy_queue.Wait(src_fence, src_sync_fence_value) }.map_err(
                    |e| {
                        self.mark_aborted();
                        YtbError::Render(format!("D3D12 Queue Wait(AVD3D12VA) 失敗: {e}"))
                    },
                )?;
            }
            src_sync_fence_value
        } else {
            0
        };

        let cmd_list_base: ID3D12CommandList = cmd_list
            .cast()
            .map_err(|e| YtbError::Render(format!("ID3D12CommandList cast 失敗: {e}")))?;
        let copy_fence_value = self.next_copy_fence_value;
        self.next_copy_fence_value =
            self.next_copy_fence_value.checked_add(1).ok_or_else(|| {
                YtbError::Render("D3D12 コピーフェンス値がオーバーフローしました".into())
            })?;
        // SAFETY: `cmd_list_base` は Close 済みの有効なコマンドリスト、`d3d12_to_d3d11_fence` は有効。
        unsafe {
            self.ctx
                .copy_queue
                .ExecuteCommandLists(&[Some(cmd_list_base)]);
            self.ctx
                .copy_queue
                .Signal(&self.ctx.d3d12_to_d3d11_fence, copy_fence_value)
        }
        .map_err(|e| {
            // `ExecuteCommandLists` 後に `Signal` が失敗した場合、`next_copy_fence_value - 1` は
            // 未シグナルのまま残るため、以降の Drop / プール再作成で 2 秒待機しないよう記録する。
            self.mark_aborted();
            YtbError::Render(format!("D3D12 Queue Signal(copy done) 失敗: {e}"))
        })?;
        // `Signal` 成功後にのみ診断メタデータをコミットし、未コミット失敗や別スロット投入による汚染を防ぐ。
        slot.last_copy_d3d11_wait_target
            .store(release_val, Ordering::Release);
        slot.last_copy_src_sync_target
            .store(committed_src_sync_val, Ordering::Release);
        self.last_d3d11_release_target
            .store(release_val, Ordering::Release);
        self.last_src_sync_target
            .store(committed_src_sync_val, Ordering::Release);
        slot.copy_done_value
            .store(copy_fence_value, Ordering::Release);

        return_guard.armed = false;
        let lease = Arc::new(D3d12RingSlotLease {
            pool: Arc::clone(&pool),
            slot_index,
        });
        Ok(Some(D3d12CopySubmission {
            lease,
            copy_fence_value,
        }))
    }
}

fn transition_barrier(
    resource: &ID3D12Resource,
    subresource: u32,
    state_before: D3D12_RESOURCE_STATES,
    state_after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: std::mem::ManuallyDrop::new(Some(resource.clone())),
                Subresource: subresource,
                StateBefore: state_before,
                StateAfter: state_after,
            }),
        },
    }
}

/// `transition_barrier` で生成した全 `Transition` バリアの `pResource` COM 参照を解放する。
///
/// # Safety
/// `barriers` の全要素が `D3D12_RESOURCE_BARRIER_TYPE_TRANSITION` であり、呼び出し後は
/// 同要素を再利用しない（二重解放しない）こと。
unsafe fn drop_transition_barriers(barriers: &mut [D3D12_RESOURCE_BARRIER]) {
    for barrier in barriers {
        debug_assert_eq!(barrier.Type, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION);
        // SAFETY: 呼び出し元契約により `barrier.Anonymous.Transition` がアクティブバリアント。
        // `transition_barrier` で `ManuallyDrop` に包んだ `pResource` をここで 1 回だけ解放する。
        unsafe {
            std::mem::ManuallyDrop::drop(&mut (*barrier.Anonymous.Transition).pResource);
        }
    }
}

pub(super) fn texture_copy_subresource(
    resource: &ID3D12Resource,
    subresource_index: u32,
) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(resource.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: subresource_index,
        },
    }
}

fn create_d3d12_shared_ring_pool(
    ctx: &D3d12CrossApiContext,
    d3d11_device: &ID3D11Device,
    width: u32,
    height: u32,
    is_10bit: bool,
) -> Result<D3d12RingPoolInner, YtbError> {
    let d3d11_device1: ID3D11Device1 = d3d11_device.cast().map_err(|e| {
        YtbError::Render(format!(
            "ID3D11Device1 cast 失敗 (OpenSharedResource1 不可): {e}"
        ))
    })?;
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
    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(width),
        Height: height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: tex_fmt,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        // D3D11 の OpenSharedResource1 は ALLOW_SIMULTANEOUS_ACCESS 単独では E_INVALIDARG を返すため、
        // ALLOW_RENDER_TARGET を併用して D3D11 側の SRV/RTV バインド互換性を満たす。
        Flags: D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS
            | D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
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

    let mut slots = Vec::with_capacity(D3D12_ZERO_COPY_RING_SLOTS);
    for slot_idx in 0..D3D12_ZERO_COPY_RING_SLOTS {
        let mut d3d12_resource: Option<ID3D12Resource> = None;
        // SAFETY: `ctx.device` は有効な `ID3D12Device`。`D3D12_HEAP_FLAG_SHARED` と
        // `D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS` を付与した NV12/P010 テクスチャを生成する。
        unsafe {
            ctx.device.CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_SHARED,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut d3d12_resource,
            )
        }
        .map_err(|e| {
            YtbError::Render(format!(
                "D3D12 共有リングテクスチャ (slot={slot_idx}, {width}x{height}) 作成失敗: {e}"
            ))
        })?;
        let d3d12_resource = d3d12_resource
            .ok_or_else(|| YtbError::Render("D3D12 共有リングテクスチャが null".into()))?;
        // SAFETY: `ctx.device` と直前で生成した共有可能 `d3d12_resource` は有効。NT ハンドルは `OwnedHandle` が解放する。
        let shared_handle = unsafe {
            ctx.device
                .CreateSharedHandle(&d3d12_resource, None, GENERIC_ALL.0, PCWSTR::null())
        }
        .map_err(|e| {
            YtbError::Render(format!(
                "D3D12 共有リング CreateSharedHandle (slot={slot_idx}) 失敗: {e}"
            ))
        })?;
        let owned_handle = OwnedHandle(shared_handle);
        // SAFETY: `owned_handle` は直前の `CreateSharedHandle` 由来 NT ハンドル。
        // `OpenSharedResource1` 完了後は D3D11 が独立参照を持つため `owned_handle` は即時解放可能。
        let d3d11_texture: ID3D11Texture2D =
            unsafe { d3d11_device1.OpenSharedResource1(owned_handle.raw()) }.map_err(|e| {
                YtbError::Render(format!(
                    "D3D11 OpenSharedResource1 (slot={slot_idx}) 失敗: {e}"
                ))
            })?;

        let mut d3d11_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `d3d11_texture` は有効な `ID3D11Texture2D`（読み取り専用記述子検証）。
        unsafe { d3d11_texture.GetDesc(&mut d3d11_desc) };
        if (d3d11_desc.BindFlags & (D3D11_BIND_SHADER_RESOURCE.0 as u32)) == 0
            || d3d11_desc.Format != tex_fmt
            || d3d11_desc.Width != width
            || d3d11_desc.Height != height
        {
            return Err(YtbError::Render(format!(
                "OpenSharedResource1 後の D3D11 テクスチャ属性が期待値と不一致 (slot={slot_idx})"
            )));
        }

        let mut y_srv = None;
        // SAFETY: `d3d11_device` と `d3d11_texture` は同一デバイス上の有効な COM 参照。
        unsafe {
            d3d11_device.CreateShaderResourceView(
                &d3d11_texture,
                Some(&y_srv_desc),
                Some(&mut y_srv),
            )
        }
        .map_err(|e| YtbError::Render(format!("D3D12 共有リング Y SRV 作成失敗: {e}")))?;
        let mut uv_srv = None;
        // SAFETY: 同上、`uv_srv_desc` で UV プレーン用 SRV を生成する。
        unsafe {
            d3d11_device.CreateShaderResourceView(
                &d3d11_texture,
                Some(&uv_srv_desc),
                Some(&mut uv_srv),
            )
        }
        .map_err(|e| YtbError::Render(format!("D3D12 共有リング UV SRV 作成失敗: {e}")))?;

        // SAFETY: `ctx.device` は有効な `ID3D12Device`。スロットごとに独立した DIRECT 用アロケータを持つ。
        let cmd_allocator: ID3D12CommandAllocator = unsafe {
            ctx.device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
        }
        .map_err(|e| {
            YtbError::Render(format!(
                "D3D12 CommandAllocator (slot={slot_idx}) 作成失敗: {e}"
            ))
        })?;

        slots.push(D3d12RingSlotEntry {
            _d3d12_resource: d3d12_resource,
            cmd_allocator,
            _d3d11_texture: d3d11_texture,
            y_srv: y_srv
                .ok_or_else(|| YtbError::Render("D3D12 共有リング Y SRV が null".into()))?,
            uv_srv: uv_srv
                .ok_or_else(|| YtbError::Render("D3D12 共有リング UV SRV が null".into()))?,
            copy_done_value: AtomicU64::new(0),
            last_copy_d3d11_wait_target: AtomicU64::new(0),
            last_copy_src_sync_target: AtomicU64::new(0),
            last_release_value: AtomicU64::new(0),
        });
    }

    let free_indices: VecDeque<usize> = (0..D3D12_ZERO_COPY_RING_SLOTS).collect();
    Ok(D3d12RingPoolInner {
        width,
        height,
        is_10bit,
        slots,
        d3d11_wait_fence: ctx.d3d11_wait_fence.clone(),
        d3d11_release_fence: ctx.d3d11_release_fence.clone(),
        d3d12_to_d3d11_fence: ctx.d3d12_to_d3d11_fence.clone(),
        next_release_value: Arc::clone(&ctx.next_release_value),
        aborted: Arc::clone(&ctx.aborted),
        free_indices: Mutex::new(free_indices),
        slot_available: Condvar::new(),
        #[cfg(test)]
        waiters: AtomicUsize::new(0),
    })
}

fn acquire_d3d12_slot(
    pool: &D3d12RingPoolInner,
    cancel: &AtomicBool,
    invalidated: &AtomicBool,
) -> Option<usize> {
    let mut free = crate::sync::lock_or_recover(&pool.free_indices);
    loop {
        if cancel.load(Ordering::Acquire) || invalidated.load(Ordering::Acquire) {
            return None;
        }
        if let Some(index) = free.pop_front() {
            return Some(index);
        }
        #[cfg(test)]
        pool.waiters.fetch_add(1, Ordering::Release);
        free = crate::sync::wait_or_recover(&pool.slot_available, free);
        #[cfg(test)]
        pool.waiters.fetch_sub(1, Ordering::Release);
    }
}
