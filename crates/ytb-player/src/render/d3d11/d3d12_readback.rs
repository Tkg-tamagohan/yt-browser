//! Windows `AV_PIX_FMT_D3D12`（`NV12` / `P010LE`）専用の DIRECT キュー CPU 読み戻し経路（Issue #627）。
//!
//! 同梱 FFmpeg 9.1 の `av_hwframe_transfer_data`（`d3d12va-copy`）が `D3D12_COMMAND_LIST_TYPE_COPY` 上で
//! 毎フレーム `COMMON <-> COPY_SOURCE` 明示 `ResourceBarrier` を発行し、Debug Layer `id=1334`
//! (`D3D12_MESSAGE_ID_INCOMPATIBLE_BARRIER_LAYOUT`)・`INFINITE` 待機・配列スライス誤読を起こす問題を
//! 解消するため、以下を不変条件として読み戻しを行う:
//!
//! - コマンドキュー / アロケータ / コマンドリストはすべて `D3D12_COMMAND_LIST_TYPE_DIRECT` を使用する。
//! - `src_texture` へ明示 `ResourceBarrier` を発行せず、`COMMON -> COPY_SOURCE` 暗黙昇格と
//!   `ExecuteCommandLists` 完了後の `COMMON` 暗黙減衰に委ねる。
//! - `staging` バッファは `D3D12_HEAP_TYPE_READBACK` かつ初期状態 `D3D12_RESOURCE_STATE_COPY_DEST` 固定とし、
//!   明示バリアを発行しない。
//! - フェンス待機は `D3D12_FENCE_WAIT_TIMEOUT_MS`（2,000 ms）の有界待機とし、タイムアウトまたは
//!   デバイスロスト（`u64::MAX`）時は `aborted = true` を立てて未完了アロケータ・ステージング再利用を禁止し、
//!   構造化ログを出力してフェイルクローズする。

use std::mem::ManuallyDrop;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D12::{
    ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12Device, ID3D12Fence,
    ID3D12GraphicsCommandList, ID3D12Resource, D3D12_BOX, D3D12_COMMAND_LIST_TYPE_DIRECT,
    D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE, D3D12_COMMAND_QUEUE_PRIORITY_NORMAL,
    D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_READBACK,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RANGE, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_LAYOUT_UNKNOWN,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};

use super::d3d12_share::{
    create_event_handle, texture_copy_subresource, wait_fence_event_bounded, OwnedHandle,
    D3D12_FENCE_WAIT_TIMEOUT_MS,
};
use crate::error::YtbError;

/// `D3d12DirectReadback` が対応する 4:2:0 2 プレーン形式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum D3d12ReadbackFormat {
    /// 8-bit NV12（Y=`R8_UNORM`, UV=`R8G8_UNORM`）。
    Nv12,
    /// 10-bit P010LE（上位 10bit 格納、Y=`R16_UNORM`, UV=`R16G16_UNORM`）。
    P010,
}

impl D3d12ReadbackFormat {
    /// 1 サンプル当たりのバイト幅（NV12=1, P010=2）。
    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }

    /// 対応する `DXGI_FORMAT` を返す。
    pub fn dxgi_format(self) -> DXGI_FORMAT {
        match self {
            Self::Nv12 => DXGI_FORMAT_NV12,
            Self::P010 => DXGI_FORMAT_P010,
        }
    }

    /// `DXGI_FORMAT` から対応形式へ変換する。
    pub fn from_dxgi_format(format: DXGI_FORMAT) -> Option<Self> {
        if format == DXGI_FORMAT_NV12 {
            Some(Self::Nv12)
        } else if format == DXGI_FORMAT_P010 {
            Some(Self::P010)
        } else {
            None
        }
    }
}

/// 読み戻し対象テクスチャと同期フェンス情報。
pub struct D3d12ReadbackSource<'a> {
    pub texture: &'a ID3D12Resource,
    pub array_slice: u32,
    pub sync_fence: Option<&'a ID3D12Fence>,
    pub sync_fence_value: u64,
    pub display_w: u32,
    pub display_h: u32,
    pub format: D3d12ReadbackFormat,
}

/// `staging.Map` 完了後に RAII で必ず `Unmap(0, &empty_range)` を実行するガード。
struct UnmapGuard<'a> {
    resource: &'a ID3D12Resource,
}

impl Drop for UnmapGuard<'_> {
    fn drop(&mut self) {
        let written = D3D12_RANGE { Begin: 0, End: 0 };
        // SAFETY: `self.resource` は `Map(0, ...)` が成功した有効な READBACK バッファであり、
        // CPU 側は読み取り専用（書込範囲 0..0）で解放する。
        unsafe {
            self.resource.Unmap(0, Some(&written));
        }
    }
}

/// `staging.Map` 中に借り受けた 2 プレーン（Y / UV）の読み取り専用ビュー。
pub struct D3d12MappedPlanes<'a> {
    data: &'a [u8],
    format: D3d12ReadbackFormat,
    display_w: u32,
    display_h: u32,
    copy_w: u32,
    copy_h: u32,
    y_offset: usize,
    y_pitch: usize,
    uv_offset: usize,
    uv_pitch: usize,
}

impl<'a> D3d12MappedPlanes<'a> {
    /// 表示幅（ピクセル）。
    pub fn display_w(&self) -> u32 {
        self.display_w
    }

    /// 表示高さ（ピクセル）。
    pub fn display_h(&self) -> u32 {
        self.display_h
    }

    /// 読み戻し先の Y プレーン有効行バイト長（`display_w * bytes_per_sample`）。
    pub fn y_row_bytes(&self) -> usize {
        (self.display_w as usize) * self.format.bytes_per_sample()
    }

    /// 読み戻し先の UV プレーン有効行バイト長（4:2:0 なので `copy_w * bytes_per_sample`）。
    pub fn uv_row_bytes(&self) -> usize {
        (self.copy_w as usize) * self.format.bytes_per_sample()
    }

    /// 読み戻し先の Y プレーン行数（`display_h`）。
    pub fn y_rows(&self) -> usize {
        self.display_h as usize
    }

    /// 読み戻し先の UV プレーン行数（`copy_h / 2`）。
    pub fn uv_rows(&self) -> usize {
        (self.copy_h as usize) / 2
    }

    /// マップ済み READBACK バッファから指定の Y / UV プレーンスライスへ境界検査付きで行コピーする。
    pub fn copy_into_planes(
        &self,
        dst_y: &mut [u8],
        dst_y_pitch: usize,
        dst_uv: &mut [u8],
        dst_uv_pitch: usize,
    ) -> Result<(), YtbError> {
        copy_plane_rows(
            self.data,
            self.y_offset,
            self.y_pitch,
            dst_y,
            dst_y_pitch,
            self.y_row_bytes(),
            self.y_rows(),
        )?;
        copy_plane_rows(
            self.data,
            self.uv_offset,
            self.uv_pitch,
            dst_uv,
            dst_uv_pitch,
            self.uv_row_bytes(),
            self.uv_rows(),
        )
    }
}

/// 4:2:0 偶数切り上げコピー寸法を計算し、ソーステクスチャ範囲内に収まることを検証する。
pub(crate) fn compute_readback_copy_dimensions(
    display_w: u32,
    display_h: u32,
    tex_w: u32,
    tex_h: u32,
) -> Result<(u32, u32), YtbError> {
    if display_w == 0 || display_h == 0 {
        return Err(YtbError::Render(format!(
            "D3D12 読み戻しの表示寸法が無効です ({display_w}x{display_h})"
        )));
    }
    let copy_w = display_w
        .checked_add(1)
        .ok_or_else(|| YtbError::Render("D3D12 読み戻し幅がオーバーフローしました".into()))?
        & !1;
    let copy_h = display_h
        .checked_add(1)
        .ok_or_else(|| YtbError::Render("D3D12 読み戻し高さがオーバーフローしました".into()))?
        & !1;
    if copy_w > tex_w || copy_h > tex_h {
        return Err(YtbError::Render(format!(
            "D3D12 読み戻しコピー寸法 ({copy_w}x{copy_h}) がテクスチャ寸法 ({tex_w}x{tex_h}) を超過しています"
        )));
    }
    Ok((copy_w, copy_h))
}

/// NV12/P010 `Texture2D`（配列含む）の Y / UV サブリソース番号を算出・検証する。
pub(crate) fn compute_nv12_p010_subresources(
    array_slice: u32,
    array_size: u32,
    mip_levels: u32,
) -> Result<(u32, u32), YtbError> {
    if array_size == 0 || array_slice >= array_size {
        return Err(YtbError::Render(format!(
            "D3D12 読み戻しの配列スライスが範囲外です (slice={array_slice}, array_size={array_size})"
        )));
    }
    let mip = mip_levels.max(1);
    let src_y_sub = array_slice.checked_mul(mip).ok_or_else(|| {
        YtbError::Render("D3D12 読み戻し Y サブリソース計算がオーバーフローしました".into())
    })?;
    let plane_stride = mip.checked_mul(array_size).ok_or_else(|| {
        YtbError::Render("D3D12 読み戻しプレーン間隔計算がオーバーフローしました".into())
    })?;
    let src_uv_sub = src_y_sub.checked_add(plane_stride).ok_or_else(|| {
        YtbError::Render("D3D12 読み戻し UV サブリソース計算がオーバーフローしました".into())
    })?;
    Ok((src_y_sub, src_uv_sub))
}

/// ソース `D3D12_RESOURCE_DESC` を検証し、`(copy_w, copy_h, src_y_sub, src_uv_sub)` を返す。
pub(crate) fn validate_readback_source_desc(
    desc: &D3D12_RESOURCE_DESC,
    expected_format: D3d12ReadbackFormat,
    array_slice: u32,
    display_w: u32,
    display_h: u32,
) -> Result<(u32, u32, u32, u32), YtbError> {
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D {
        return Err(YtbError::Render(format!(
            "D3D12 読み戻しソースが Texture2D ではありません (dimension={})",
            desc.Dimension.0
        )));
    }
    let actual_format = D3d12ReadbackFormat::from_dxgi_format(desc.Format);
    if actual_format != Some(expected_format) {
        return Err(YtbError::Render(format!(
            "D3D12 読み戻しソースの DXGI フォーマットが一致しません (expected={:?}, actual={})",
            expected_format, desc.Format.0
        )));
    }
    let tex_w = u32::try_from(desc.Width).map_err(|_| {
        YtbError::Render(format!(
            "D3D12 読み戻しソース幅が u32 範囲外です ({})",
            desc.Width
        ))
    })?;
    let (copy_w, copy_h) =
        compute_readback_copy_dimensions(display_w, display_h, tex_w, desc.Height)?;
    let (src_y_sub, src_uv_sub) = compute_nv12_p010_subresources(
        array_slice,
        u32::from(desc.DepthOrArraySize),
        u32::from(desc.MipLevels),
    )?;
    Ok((copy_w, copy_h, src_y_sub, src_uv_sub))
}

/// 境界・オーバーフロー検査付きで 1 プレーン分を行単位コピーする。
pub(crate) fn copy_plane_rows(
    src: &[u8],
    src_offset: usize,
    src_pitch: usize,
    dst: &mut [u8],
    dst_pitch: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<(), YtbError> {
    if rows == 0 || row_bytes == 0 {
        return Ok(());
    }
    if src_pitch < row_bytes {
        return Err(YtbError::Render(format!(
            "D3D12 読み戻し元ストライドが不足しています (src_pitch={src_pitch}, row_bytes={row_bytes})"
        )));
    }
    if dst_pitch < row_bytes {
        return Err(YtbError::Render(format!(
            "D3D12 読み戻し先ストライドが不足しています (dst_pitch={dst_pitch}, row_bytes={row_bytes})"
        )));
    }
    let src_end = (rows - 1)
        .checked_mul(src_pitch)
        .and_then(|v| v.checked_add(row_bytes))
        .and_then(|v| v.checked_add(src_offset))
        .ok_or_else(|| YtbError::Render("D3D12 読み戻し元範囲がオーバーフローしました".into()))?;
    if src_end > src.len() {
        return Err(YtbError::Render(format!(
            "D3D12 読み戻し元バッファ長が不足しています (required={src_end}, len={})",
            src.len()
        )));
    }
    let dst_end = (rows - 1)
        .checked_mul(dst_pitch)
        .and_then(|v| v.checked_add(row_bytes))
        .ok_or_else(|| YtbError::Render("D3D12 読み戻し先範囲がオーバーフローしました".into()))?;
    if dst_end > dst.len() {
        return Err(YtbError::Render(format!(
            "D3D12 読み戻し先バッファ長が不足しています (required={dst_end}, len={})",
            dst.len()
        )));
    }
    for row in 0..rows {
        let s_start = src_offset + row * src_pitch;
        let d_start = row * dst_pitch;
        dst[d_start..d_start + row_bytes].copy_from_slice(&src[s_start..s_start + row_bytes]);
    }
    Ok(())
}

struct ReadbackFootprints {
    footprints: [D3D12_PLACED_SUBRESOURCE_FOOTPRINT; 2],
    total_bytes: u64,
    y_offset: usize,
    y_pitch: usize,
    uv_offset: usize,
    uv_pitch: usize,
}

fn query_readback_footprints(
    device: &ID3D12Device,
    format: D3d12ReadbackFormat,
    copy_w: u32,
    copy_h: u32,
) -> Result<ReadbackFootprints, YtbError> {
    let staging_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(copy_w),
        Height: copy_h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format.dxgi_format(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut footprints = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 2];
    let mut num_rows = [0u32; 2];
    let mut row_size_bytes = [0u64; 2];
    let mut total_bytes: u64 = 0;
    // SAFETY: `device` は有効な `ID3D12Device`。`staging_desc` は 2 プレーン形式（NV12/P010）であり、
    // 長さ 2 の各出力配列は `NumSubresources = 2` と一致する。
    unsafe {
        device.GetCopyableFootprints(
            &staging_desc,
            0,
            2,
            0,
            Some(footprints.as_mut_ptr()),
            Some(num_rows.as_mut_ptr()),
            Some(row_size_bytes.as_mut_ptr()),
            Some(&mut total_bytes),
        );
    }
    if total_bytes == 0 || total_bytes == u64::MAX {
        return Err(YtbError::Render(format!(
            "D3D12 GetCopyableFootprints が失敗しました (format={format:?}, {copy_w}x{copy_h}, total={total_bytes})"
        )));
    }
    let min_row_bytes = u64::from(copy_w) * (format.bytes_per_sample() as u64);
    if num_rows[0] < copy_h
        || num_rows[1] < copy_h / 2
        || row_size_bytes[0] < min_row_bytes
        || row_size_bytes[1] < min_row_bytes
    {
        return Err(YtbError::Render(format!(
            "D3D12 GetCopyableFootprints の寸法が不足しています (rows={num_rows:?}, row_sizes={row_size_bytes:?}, copy={copy_w}x{copy_h})"
        )));
    }
    let y_offset = usize::try_from(footprints[0].Offset).map_err(|_| {
        YtbError::Render("D3D12 Y フットプリント offset が usize 範囲外です".into())
    })?;
    let uv_offset = usize::try_from(footprints[1].Offset).map_err(|_| {
        YtbError::Render("D3D12 UV フットプリント offset が usize 範囲外です".into())
    })?;
    let y_pitch = usize::try_from(footprints[0].Footprint.RowPitch).map_err(|_| {
        YtbError::Render("D3D12 Y フットプリント RowPitch が usize 範囲外です".into())
    })?;
    let uv_pitch = usize::try_from(footprints[1].Footprint.RowPitch).map_err(|_| {
        YtbError::Render("D3D12 UV フットプリント RowPitch が usize 範囲外です".into())
    })?;
    Ok(ReadbackFootprints {
        footprints,
        total_bytes,
        y_offset,
        y_pitch,
        uv_offset,
        uv_pitch,
    })
}

fn placed_copy_location(
    resource: &ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        pResource: ManuallyDrop::new(Some(resource.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: footprint,
        },
    }
}

fn create_readback_buffer(
    device: &ID3D12Device,
    total_bytes: u64,
) -> Result<ID3D12Resource, YtbError> {
    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let buf_desc = D3D12_RESOURCE_DESC {
        Dimension: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: total_bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: windows::Win32::Graphics::Direct3D12::D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: `device` は有効な `ID3D12Device`。READBACK ヒープバッファは
    // `D3D12_RESOURCE_STATE_COPY_DEST` 固定で作成し、COM 所有権は `Option` が管理する。
    unsafe {
        device.CreateCommittedResource(
            &heap_props,
            D3D12_HEAP_FLAG_NONE,
            &buf_desc,
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut resource,
        )
    }
    .map_err(|e| YtbError::Render(format!("D3D12 READBACK バッファ作成失敗: {e}")))?;
    resource.ok_or_else(|| YtbError::Render("D3D12 READBACK バッファが null を返しました".into()))
}

fn log_readback_failure(
    device: &ID3D12Device,
    reason: &str,
    sync_fence: Option<&ID3D12Fence>,
    sync_fence_value: u64,
    readback_fence: &ID3D12Fence,
    readback_target: u64,
) {
    // SAFETY: `sync_fence` / `readback_fence` / `device` はいずれも本コンテキストで有効な COM 参照。
    let (sync_completed, readback_completed, removed_reason) = unsafe {
        let sc = sync_fence.map(|f| f.GetCompletedValue());
        let rc = readback_fence.GetCompletedValue();
        let rr = device.GetDeviceRemovedReason();
        (sc, rc, rr)
    };
    tracing::error!(
        reason,
        sync_fence_value,
        sync_fence_completed = ?sync_completed,
        readback_fence_target = readback_target,
        readback_fence_completed = readback_completed,
        device_removed_reason = ?removed_reason,
        "D3D12 DIRECT CPU 読み戻しが失敗し、フェイルクローズしました"
    );
}

/// D3D12VA ソーステクスチャから CPU メモリへ直接読み戻す再利用可能な DIRECT キュー実行器。
#[derive(Default)]
pub struct D3d12DirectReadback {
    /// COM 参照を保持したまま `as_raw()` 比較することでデバイス再利用 ABA を防ぐ。
    device: Option<ID3D12Device>,
    queue: Option<ID3D12CommandQueue>,
    cmd_allocator: Option<ID3D12CommandAllocator>,
    cmd_list: Option<ID3D12GraphicsCommandList>,
    fence: Option<ID3D12Fence>,
    fence_value: u64,
    event: Option<OwnedHandle>,
    staging: Option<ID3D12Resource>,
    staging_bytes: u64,
    /// 未完了コマンドが残存し得る状態。true の間は `reset()` まで再利用を禁止してフェイルクローズする。
    aborted: bool,
    /// `ExecuteCommandLists` 後に `Signal` 失敗または待機タイムアウトしたソーステクスチャ。
    /// フィールド宣言順により `queue` より後ろに置き、`queue` 破棄後にのみ解放する。
    aborted_in_flight_source: Option<ID3D12Resource>,
}

impl D3d12DirectReadback {
    /// 空状態の `D3d12DirectReadback` を作成する。
    pub fn new() -> Self {
        Self::default()
    }

    /// 保持する D3D12 GPU オブジェクト・ステージングバッファ・異常停止フラグをすべて解放する。
    pub fn reset(&mut self) {
        self.device = None;
        self.queue = None;
        self.cmd_allocator = None;
        self.cmd_list = None;
        self.fence = None;
        self.fence_value = 0;
        self.event = None;
        self.staging = None;
        self.staging_bytes = 0;
        self.aborted = false;
        // `queue` を先に解放した後で未完了ソースの COM 参照を解放する。
        self.aborted_in_flight_source = None;
    }

    /// タイムアウトまたはデバイスロストにより再利用禁止状態か返す。
    pub fn is_aborted(&self) -> bool {
        self.aborted
    }

    fn ensure_initialized_for(&mut self, src_device: &ID3D12Device) -> Result<(), YtbError> {
        if let Some(existing) = self.device.as_ref() {
            if existing.as_raw() == src_device.as_raw() {
                if self.aborted {
                    return Err(YtbError::Render(
                        "D3D12 DIRECT 読み戻しは異常停止中のため再利用を拒否しました".into(),
                    ));
                }
                return Ok(());
            }
            // デバイス実体が切り替わった場合は旧デバイスのアロケータ等をすべて破棄して作り直す。
            self.reset();
        }
        let queue_desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
            Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
            NodeMask: 0,
        };
        // SAFETY: `src_device` は有効な `ID3D12Device`。DIRECT キューを作成する。
        let queue: ID3D12CommandQueue = unsafe { src_device.CreateCommandQueue(&queue_desc) }
            .map_err(|e| YtbError::Render(format!("D3D12 DIRECT 読み戻しキュー作成失敗: {e}")))?;
        let cmd_allocator: ID3D12CommandAllocator =
            // SAFETY: `src_device` は有効な `ID3D12Device`。DIRECT コマンドアロケータを作成する。
            unsafe { src_device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.map_err(
                |e| YtbError::Render(format!("D3D12 DIRECT 読み戻しアロケータ作成失敗: {e}")),
            )?;
        // SAFETY: `src_device` と `cmd_allocator` は有効な同一デバイス上の COM 参照。
        let cmd_list: ID3D12GraphicsCommandList = unsafe {
            src_device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &cmd_allocator, None)
        }
        .map_err(|e| {
            YtbError::Render(format!("D3D12 DIRECT 読み戻しコマンドリスト作成失敗: {e}"))
        })?;
        // 初期状態は Open なので、次の Reset 契約に合わせるため一度 Close しておく。
        // SAFETY: `cmd_list` は直前に作成した Open 状態の有効な `ID3D12GraphicsCommandList`。
        unsafe { cmd_list.Close() }.map_err(|e| {
            YtbError::Render(format!("D3D12 読み戻しコマンドリスト初期 Close 失敗: {e}"))
        })?;
        // SAFETY: `src_device` は有効な `ID3D12Device`。初期値 0 の非共有フェンスを作成する。
        let fence: ID3D12Fence = unsafe { src_device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .map_err(|e| YtbError::Render(format!("D3D12 読み戻しフェンス作成失敗: {e}")))?;
        let event = create_event_handle()?;

        self.device = Some(src_device.clone());
        self.queue = Some(queue);
        self.cmd_allocator = Some(cmd_allocator);
        self.cmd_list = Some(cmd_list);
        self.fence = Some(fence);
        self.fence_value = 0;
        self.event = Some(event);
        self.staging = None;
        self.staging_bytes = 0;
        self.aborted = false;
        Ok(())
    }

    fn ensure_staging_capacity(
        &mut self,
        device: &ID3D12Device,
        total_bytes: u64,
    ) -> Result<ID3D12Resource, YtbError> {
        if self.staging_bytes >= total_bytes {
            if let Some(buf) = self.staging.as_ref() {
                return Ok(buf.clone());
            }
        }
        let new_buf = create_readback_buffer(device, total_bytes)?;
        self.staging = Some(new_buf.clone());
        self.staging_bytes = total_bytes;
        Ok(new_buf)
    }

    /// ソーステクスチャの指定スライスを DIRECT キューで READBACK バッファへコピーし、
    /// 有界フェンス待機後にマップした 2 プレーンビューを `writer` へ渡す。
    pub fn readback_with_mapped<F>(
        &mut self,
        src: D3d12ReadbackSource<'_>,
        writer: F,
    ) -> Result<(), YtbError>
    where
        F: FnOnce(&D3d12MappedPlanes<'_>) -> Result<(), YtbError>,
    {
        let mut src_device_opt: Option<ID3D12Device> = None;
        // SAFETY: `src.texture` は有効な `ID3D12Resource`。`GetDevice` で所有 `ID3D12Device` を取得する。
        unsafe { src.texture.GetDevice(&mut src_device_opt) }
            .map_err(|e| YtbError::Render(format!("D3D12 ソーステクスチャ GetDevice 失敗: {e}")))?;
        let src_device = src_device_opt
            .ok_or_else(|| YtbError::Render("D3D12 GetDevice が null を返しました".into()))?;

        self.ensure_initialized_for(&src_device)?;

        // SAFETY: `src.texture` は有効な `ID3D12Resource`（読み取り専用記述子取得）。
        let src_desc = unsafe { src.texture.GetDesc() };
        let (copy_w, copy_h, src_y_sub, src_uv_sub) = validate_readback_source_desc(
            &src_desc,
            src.format,
            src.array_slice,
            src.display_w,
            src.display_h,
        )?;
        let plan = query_readback_footprints(&src_device, src.format, copy_w, copy_h)?;
        let total_bytes_usize = usize::try_from(plan.total_bytes)
            .map_err(|_| YtbError::Render("D3D12 READBACK 総バイト数が usize 範囲外です".into()))?;
        let staging = self.ensure_staging_capacity(&src_device, plan.total_bytes)?;

        let queue = self
            .queue
            .as_ref()
            .ok_or_else(|| YtbError::Render("D3D12 読み戻しキューが未初期化です".into()))?
            .clone();
        let cmd_allocator = self
            .cmd_allocator
            .as_ref()
            .ok_or_else(|| YtbError::Render("D3D12 読み戻しアロケータが未初期化です".into()))?
            .clone();
        let cmd_list = self
            .cmd_list
            .as_ref()
            .ok_or_else(|| YtbError::Render("D3D12 読み戻しコマンドリストが未初期化です".into()))?
            .clone();
        let fence = self
            .fence
            .as_ref()
            .ok_or_else(|| YtbError::Render("D3D12 読み戻しフェンスが未初期化です".into()))?
            .clone();
        let event = self
            .event
            .as_ref()
            .ok_or_else(|| YtbError::Render("D3D12 読み戻しイベントが未初期化です".into()))?
            .raw();

        if src.sync_fence.is_none() && src.sync_fence_value > 0 {
            return Err(YtbError::Render(format!(
                "D3D12 デコーダ同期フェンス値が正 ({}) ですがフェンスオブジェクトが null です",
                src.sync_fence_value
            )));
        }

        // デコーダ側同期フェンスが既にデバイスロスト (u64::MAX) なら送信前にフェイルクローズする。
        if let Some(sync_fence) = src.sync_fence {
            if src.sync_fence_value > 0 {
                // SAFETY: `sync_fence` は呼び出し側が保証する有効な `ID3D12Fence`。
                let sync_completed = unsafe { sync_fence.GetCompletedValue() };
                if sync_completed == u64::MAX {
                    self.aborted = true;
                    log_readback_failure(
                        &src_device,
                        "sync_fence_device_lost",
                        Some(sync_fence),
                        src.sync_fence_value,
                        &fence,
                        self.fence_value,
                    );
                    return Err(YtbError::Render(
                        "D3D12 デコーダ同期フェンスがデバイスロスト状態 (u64::MAX) です".into(),
                    ));
                }
                if sync_completed < src.sync_fence_value {
                    // SAFETY: `queue` と `sync_fence` は同一デバイス上の有効な COM 参照。
                    if let Err(e) = unsafe { queue.Wait(sync_fence, src.sync_fence_value) } {
                        self.aborted = true;
                        log_readback_failure(
                            &src_device,
                            "queue_wait_sync_fence_failed",
                            Some(sync_fence),
                            src.sync_fence_value,
                            &fence,
                            self.fence_value,
                        );
                        return Err(YtbError::Render(format!(
                            "D3D12 Queue Wait(sync_fence) 失敗: {e}"
                        )));
                    }
                }
            }
        }

        // SAFETY: 直前成功時は `self.fence_value` 完了済み、異常時は `self.aborted` により入口で拒否済み。
        if let Err(e) = unsafe { cmd_allocator.Reset() } {
            self.aborted = true;
            return Err(YtbError::Render(format!(
                "D3D12 読み戻しアロケータ Reset 失敗: {e}"
            )));
        }
        // SAFETY: `cmd_list` は直近で Close 済み、`cmd_allocator` は直前で Reset 済み。
        if let Err(e) = unsafe { cmd_list.Reset(&cmd_allocator, None) } {
            self.aborted = true;
            return Err(YtbError::Render(format!(
                "D3D12 読み戻しコマンドリスト Reset 失敗: {e}"
            )));
        }

        // `src.texture` へ明示バリアを発行しない（暗黙昇格/減衰に委ねる）。
        // `staging` は READBACK ヒープのため `COPY_DEST` 固定であり、明示バリア不要。
        let mut src_y_loc = texture_copy_subresource(src.texture, src_y_sub);
        let mut dst_y_loc = placed_copy_location(&staging, plan.footprints[0]);
        let y_box = D3D12_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: copy_w,
            bottom: copy_h,
            back: 1,
        };
        let mut src_uv_loc = texture_copy_subresource(src.texture, src_uv_sub);
        let mut dst_uv_loc = placed_copy_location(&staging, plan.footprints[1]);
        let uv_box = D3D12_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: copy_w / 2,
            bottom: copy_h / 2,
            back: 1,
        };

        // SAFETY: `cmd_list` は開状態。各コピー位置・`D3D12_BOX` は事前検証済みであり、
        // `CopyTextureRegion` はポインタを借用するのみなので、直後に 4 つすべての
        // `ManuallyDrop<Option<ID3D12Resource>>` を確実に解放する。
        let close_res = unsafe {
            cmd_list.CopyTextureRegion(&dst_y_loc, 0, 0, 0, &src_y_loc, Some(&y_box));
            cmd_list.CopyTextureRegion(&dst_uv_loc, 0, 0, 0, &src_uv_loc, Some(&uv_box));
            ManuallyDrop::drop(&mut dst_y_loc.pResource);
            ManuallyDrop::drop(&mut src_y_loc.pResource);
            ManuallyDrop::drop(&mut dst_uv_loc.pResource);
            ManuallyDrop::drop(&mut src_uv_loc.pResource);
            cmd_list.Close()
        };
        if let Err(e) = close_res {
            self.aborted = true;
            return Err(YtbError::Render(format!(
                "D3D12 読み戻しコマンドリスト Close 失敗: {e}"
            )));
        }

        let cmd_list_base: ID3D12CommandList = cmd_list.cast().map_err(|e| {
            self.aborted = true;
            YtbError::Render(format!("ID3D12CommandList cast 失敗: {e}"))
        })?;
        let target_value = self.fence_value.checked_add(1).ok_or_else(|| {
            self.aborted = true;
            YtbError::Render("D3D12 読み戻しフェンス値がオーバーフローしました".into())
        })?;

        // SAFETY: `cmd_list_base` は直前で正常 Close 済みの DIRECT コマンドリスト。
        unsafe { queue.ExecuteCommandLists(&[Some(cmd_list_base)]) };

        // SAFETY: `queue` と `fence` は同一デバイス上の有効な COM 参照。
        if let Err(e) = unsafe { queue.Signal(&fence, target_value) } {
            self.aborted = true;
            self.aborted_in_flight_source = Some(src.texture.clone());
            log_readback_failure(
                &src_device,
                "queue_signal_failed",
                src.sync_fence,
                src.sync_fence_value,
                &fence,
                target_value,
            );
            return Err(YtbError::Render(format!(
                "D3D12 Queue Signal(readback) 失敗: {e}"
            )));
        }
        self.fence_value = target_value;

        if let Err(err) =
            wait_fence_event_bounded(&fence, target_value, event, D3D12_FENCE_WAIT_TIMEOUT_MS)
        {
            self.aborted = true;
            self.aborted_in_flight_source = Some(src.texture.clone());
            log_readback_failure(
                &src_device,
                "wait_readback_fence_failed",
                src.sync_fence,
                src.sync_fence_value,
                &fence,
                target_value,
            );
            return Err(err);
        }

        let read_range = D3D12_RANGE {
            Begin: 0,
            End: total_bytes_usize,
        };
        let mut mapped_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: 直前の `wait_fence_event_bounded` 成功により GPU からのコピー書込完了が確定している。
        unsafe { staging.Map(0, Some(&read_range), Some(&mut mapped_ptr)) }
            .map_err(|e| YtbError::Render(format!("D3D12 READBACK Map 失敗: {e}")))?;
        let _unmap_guard = UnmapGuard { resource: &staging };
        if mapped_ptr.is_null() {
            return Err(YtbError::Render(
                "D3D12 READBACK Map が null ポインタを返しました".into(),
            ));
        }

        // SAFETY: `mapped_ptr` は非 null 確認済みで、`staging` は少なくとも `total_bytes_usize` バイト確保され、
        // GPU 書込完了済みかつ `_unmap_guard` 生存中有効な読み取り専用領域を指す。
        let mapped_slice =
            unsafe { std::slice::from_raw_parts(mapped_ptr as *const u8, total_bytes_usize) };
        let planes = D3d12MappedPlanes {
            data: mapped_slice,
            format: src.format,
            display_w: src.display_w,
            display_h: src.display_h,
            copy_w,
            copy_h,
            y_offset: plan.y_offset,
            y_pitch: plan.y_pitch,
            uv_offset: plan.uv_offset,
            uv_pitch: plan.uv_pitch,
        };
        writer(&planes)
    }

    /// ソーステクスチャの指定スライスを DIRECT キュー経由で指定の Y / UV バッファへ読み戻す。
    pub fn readback_to_planes(
        &mut self,
        src: D3d12ReadbackSource<'_>,
        dst_y: &mut [u8],
        dst_y_pitch: usize,
        dst_uv: &mut [u8],
        dst_uv_pitch: usize,
    ) -> Result<(), YtbError> {
        self.readback_with_mapped(src, |planes| {
            planes.copy_into_planes(dst_y, dst_y_pitch, dst_uv, dst_uv_pitch)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

    fn make_tex_desc(
        format: DXGI_FORMAT,
        width: u64,
        height: u32,
        array_size: u16,
        mip_levels: u16,
    ) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: width,
            Height: height,
            DepthOrArraySize: array_size,
            MipLevels: mip_levels,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        }
    }

    #[test]
    fn rb_01_copy_dimensions_even_round_up_and_bounds() {
        assert_eq!(
            compute_readback_copy_dimensions(1920, 1080, 1920, 1088).unwrap(),
            (1920, 1080)
        );
        assert_eq!(
            compute_readback_copy_dimensions(1919, 1079, 1920, 1088).unwrap(),
            (1920, 1080)
        );
        assert_eq!(
            compute_readback_copy_dimensions(1, 1, 2, 2).unwrap(),
            (2, 2)
        );
        assert!(compute_readback_copy_dimensions(0, 480, 896, 512).is_err());
        assert!(compute_readback_copy_dimensions(854, 0, 896, 512).is_err());
        assert!(compute_readback_copy_dimensions(1919, 1080, 1919, 1088).is_err());
        assert!(compute_readback_copy_dimensions(1920, 1089, 1920, 1088).is_err());
        assert!(compute_readback_copy_dimensions(u32::MAX, 2, u32::MAX, 2).is_err());
    }

    #[test]
    fn rb_02_subresource_index_and_bounds() {
        assert_eq!(compute_nv12_p010_subresources(0, 1, 1).unwrap(), (0, 1));
        assert_eq!(compute_nv12_p010_subresources(1, 2, 1).unwrap(), (1, 3));
        assert_eq!(compute_nv12_p010_subresources(2, 4, 2).unwrap(), (4, 12));
        // mip_levels=0 は既存 d3d12_share と同様に 1 として扱う。
        assert_eq!(compute_nv12_p010_subresources(1, 3, 0).unwrap(), (1, 4));
        assert!(compute_nv12_p010_subresources(0, 0, 1).is_err());
        assert!(compute_nv12_p010_subresources(2, 2, 1).is_err());
        assert!(compute_nv12_p010_subresources(1, u32::MAX, 2).is_err());
    }

    #[test]
    fn rb_03_validate_source_desc_rejects_invalid() {
        let nv12_desc = make_tex_desc(DXGI_FORMAT_NV12, 1920, 1088, 2, 1);
        assert_eq!(
            validate_readback_source_desc(&nv12_desc, D3d12ReadbackFormat::Nv12, 1, 1920, 1080)
                .unwrap(),
            (1920, 1080, 1, 3)
        );
        // フォーマット不一致
        assert!(validate_readback_source_desc(
            &nv12_desc,
            D3d12ReadbackFormat::P010,
            0,
            1920,
            1080
        )
        .is_err());
        let rgba_desc = make_tex_desc(DXGI_FORMAT_R8G8B8A8_UNORM, 1920, 1080, 1, 1);
        assert!(validate_readback_source_desc(
            &rgba_desc,
            D3d12ReadbackFormat::Nv12,
            0,
            1920,
            1080
        )
        .is_err());
        // Texture2D 以外
        let mut buf_desc = nv12_desc;
        buf_desc.Dimension = windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_BUFFER;
        assert!(
            validate_readback_source_desc(&buf_desc, D3d12ReadbackFormat::Nv12, 0, 1920, 1080)
                .is_err()
        );
        // 配列範囲外 / 寸法超過
        assert!(validate_readback_source_desc(
            &nv12_desc,
            D3d12ReadbackFormat::Nv12,
            2,
            1920,
            1080
        )
        .is_err());
        assert!(validate_readback_source_desc(
            &nv12_desc,
            D3d12ReadbackFormat::Nv12,
            0,
            1922,
            1080
        )
        .is_err());
    }

    #[test]
    fn rb_04_copy_plane_rows_handles_pitch_and_bounds() {
        let src = [
            0u8, 0, // offset=2
            1, 2, 3, 99, 99, // row 0 (pitch=5)
            4, 5, 6, 88, 88, // row 1 (pitch=5)
        ];
        let mut dst = [0xAAu8; 8];
        copy_plane_rows(&src, 2, 5, &mut dst, 4, 3, 2).unwrap();
        assert_eq!(dst, [1, 2, 3, 0xAA, 4, 5, 6, 0xAA]);

        assert!(copy_plane_rows(&src, 2, 2, &mut dst, 4, 3, 2).is_err());
        assert!(copy_plane_rows(&src, 2, 5, &mut dst, 2, 3, 2).is_err());
        // offset=4 は終端ちょうど（4 + 5 + 3 == 12）で成功し、offset=5 は 1 バイト超過で拒否される。
        assert!(copy_plane_rows(&src, 4, 5, &mut dst, 4, 3, 2).is_ok());
        assert!(copy_plane_rows(&src, 5, 5, &mut dst, 4, 3, 2).is_err());
        let mut short_dst = [0u8; 6];
        assert!(copy_plane_rows(&src, 2, 5, &mut short_dst, 4, 3, 2).is_err());
    }

    #[test]
    fn rb_05_format_bytes_and_dxgi_mapping() {
        assert_eq!(D3d12ReadbackFormat::Nv12.bytes_per_sample(), 1);
        assert_eq!(D3d12ReadbackFormat::P010.bytes_per_sample(), 2);
        assert_eq!(D3d12ReadbackFormat::Nv12.dxgi_format(), DXGI_FORMAT_NV12);
        assert_eq!(D3d12ReadbackFormat::P010.dxgi_format(), DXGI_FORMAT_P010);
        assert_eq!(
            D3d12ReadbackFormat::from_dxgi_format(DXGI_FORMAT_NV12),
            Some(D3d12ReadbackFormat::Nv12)
        );
        assert_eq!(
            D3d12ReadbackFormat::from_dxgi_format(DXGI_FORMAT_P010),
            Some(D3d12ReadbackFormat::P010)
        );
        assert_eq!(
            D3d12ReadbackFormat::from_dxgi_format(DXGI_FORMAT_R8G8B8A8_UNORM),
            None
        );
    }

    #[test]
    fn rb_06_mapped_planes_odd_dimensions_bounds() {
        // display=3x3 -> copy=4x4（NV12: Y=3byte×3行, UV=4byte×2行）
        let mut backing = vec![0u8; 32];
        // Y (offset=0, pitch=4)
        backing[0..4].copy_from_slice(&[10, 11, 12, 0xFF]);
        backing[4..8].copy_from_slice(&[20, 21, 22, 0xFF]);
        backing[8..12].copy_from_slice(&[30, 31, 32, 0xFF]);
        backing[12..16].copy_from_slice(&[0xEE; 4]);
        // UV (offset=16, pitch=8)
        backing[16..20].copy_from_slice(&[100, 101, 102, 103]);
        backing[24..28].copy_from_slice(&[110, 111, 112, 113]);
        let planes = D3d12MappedPlanes {
            data: &backing,
            format: D3d12ReadbackFormat::Nv12,
            display_w: 3,
            display_h: 3,
            copy_w: 4,
            copy_h: 4,
            y_offset: 0,
            y_pitch: 4,
            uv_offset: 16,
            uv_pitch: 8,
        };
        assert_eq!(planes.y_row_bytes(), 3);
        assert_eq!(planes.uv_row_bytes(), 4);
        assert_eq!(planes.y_rows(), 3);
        assert_eq!(planes.uv_rows(), 2);

        let mut dst_y = vec![0x55u8; 12];
        let mut dst_uv = vec![0x66u8; 8];
        planes
            .copy_into_planes(&mut dst_y, 4, &mut dst_uv, 4)
            .unwrap();
        assert_eq!(
            dst_y,
            [10, 11, 12, 0x55, 20, 21, 22, 0x55, 30, 31, 32, 0x55]
        );
        assert_eq!(dst_uv, [100, 101, 102, 103, 110, 111, 112, 113]);
    }
}
