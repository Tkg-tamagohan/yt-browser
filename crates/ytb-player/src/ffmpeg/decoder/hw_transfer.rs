use std::sync::OnceLock;

use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::error::YtbError;
#[cfg(windows)]
use crate::render::{
    D3d12DirectReadback, D3d12MappedPlanes, D3d12ReadbackFormat, D3d12ReadbackSource,
};

/// `ffmpeg-next::format::Pixel` に未ラップの HW フォーマット（`AV_PIX_FMT_D3D12` 等）も
/// 取りこぼさないよう、生 `AVPixelFormat` 値と `AV_PIX_FMT_FLAG_HWACCEL` で判定する。
fn is_hardware_raw_pixel_format(raw_format: i32) -> bool {
    if raw_format < 0 {
        return false;
    }
    if raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11 as i32
        || raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D12 as i32
        || raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_CUDA as i32
        || raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VULKAN as i32
        || raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11VA_VLD as i32
        || raw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as i32
    {
        return true;
    }
    static HWACCEL_FORMATS: OnceLock<Vec<i32>> = OnceLock::new();
    let hwaccel_formats = HWACCEL_FORMATS.get_or_init(|| {
        let mut ids = Vec::new();
        // SAFETY: `av_pix_fmt_desc_next` は NULL 開始で FFmpeg の静的ピクセルフォーマット記述子表を
        // 終端 NULL まで走査し、`av_pix_fmt_desc_get_id` は非 null の静的記述子から列挙値を返す。
        unsafe {
            let mut desc = std::ptr::null();
            loop {
                desc = ffmpeg::ffi::av_pix_fmt_desc_next(desc);
                if desc.is_null() {
                    break;
                }
                if ((*desc).flags & ffmpeg::ffi::AV_PIX_FMT_FLAG_HWACCEL as u64) != 0 {
                    ids.push(ffmpeg::ffi::av_pix_fmt_desc_get_id(desc) as i32);
                }
            }
        }
        ids
    });
    hwaccel_formats.contains(&raw_format)
}

pub(in crate::ffmpeg) fn is_hardware_video_frame(frame: &Video) -> bool {
    // SAFETY: `frame.as_ptr()` は借用中の有効な `AVFrame*` を返し、`format` はスカラーフィールド。
    let raw_format = unsafe { (*frame.as_ptr()).format };
    is_hardware_raw_pixel_format(raw_format)
}

/// HW フレームの CPU 転送先バッファと確保時点の `AVHWFramesContext` 形状。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ffmpeg) struct HwFrameShape {
    pub(in crate::ffmpeg) width: i32,
    pub(in crate::ffmpeg) height: i32,
    pub(in crate::ffmpeg) sw_format: i32,
}

/// 再利用 HW 転送診断ログの重複抑制キー（初回および形式・寸法・ストライド変化時のみ出力する）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HwTransferLogKey {
    src_format: i32,
    sw_format: Option<i32>,
    dst_format: i32,
    width: i32,
    height: i32,
    dst_linesize: [i32; 3],
}

/// 再利用する HW 転送先 `Video` バッファと、その確保に用いた `AVHWFramesContext` 形状を束ねる。
pub(in crate::ffmpeg) struct HwTransferScratch {
    frame: Video,
    allocated_hw_shape: Option<HwFrameShape>,
    last_logged_key: Option<HwTransferLogKey>,
    #[cfg(windows)]
    d3d12_readback: D3d12DirectReadback,
    /// `D3d12DirectReadback` が表示寸法で `av_frame_get_buffer` 確保した再利用バッファか。
    /// `FallbackToFfmpeg` で符号化寸法を書き込む `av_hwframe_transfer_data` へ入る前に解放するために追跡する。
    #[cfg(windows)]
    direct_display_allocated: bool,
}

impl HwTransferScratch {
    pub(in crate::ffmpeg) fn empty() -> Self {
        Self {
            frame: Video::empty(),
            allocated_hw_shape: None,
            last_logged_key: None,
            #[cfg(windows)]
            d3d12_readback: D3d12DirectReadback::new(),
            #[cfg(windows)]
            direct_display_allocated: false,
        }
    }

    pub(in crate::ffmpeg) fn reset(&mut self) {
        self.frame = Video::empty();
        self.allocated_hw_shape = None;
        self.last_logged_key = None;
        #[cfg(windows)]
        {
            self.d3d12_readback.reset();
            self.direct_display_allocated = false;
        }
    }

    #[cfg(all(test, windows))]
    pub(in crate::ffmpeg) fn direct_display_allocated(&self) -> bool {
        self.direct_display_allocated
    }

    #[cfg(all(test, windows))]
    pub(in crate::ffmpeg) fn set_direct_display_allocated_for_test(&mut self, value: bool) {
        self.direct_display_allocated = value;
    }

    pub(in crate::ffmpeg) fn frame(&self) -> &Video {
        &self.frame
    }

    #[cfg(test)]
    pub(in crate::ffmpeg) fn frame_mut(&mut self) -> &mut Video {
        &mut self.frame
    }

    #[cfg(test)]
    pub(in crate::ffmpeg) fn allocated_hw_shape(&self) -> Option<HwFrameShape> {
        self.allocated_hw_shape
    }

    #[cfg(test)]
    pub(in crate::ffmpeg) fn set_allocated_hw_shape_for_test(
        &mut self,
        shape: Option<HwFrameShape>,
    ) {
        self.allocated_hw_shape = shape;
    }
}

/// 転送元 `AVFrame::hw_frames_ctx` から `AVHWFramesContext` の符号化寸法・`sw_format` を読む。
///
/// # Safety
///
/// `src_ptr` は有効かつ読み取り可能な `AVFrame*` であること。
unsafe fn source_hw_frame_shape(src_ptr: *const ffmpeg::ffi::AVFrame) -> Option<HwFrameShape> {
    // SAFETY: 呼び出し側が有効な `src_ptr` を保証する。`hw_frames_ctx` とその `data` が
    // 非 null の場合、FFmpeg 規約上 `AVHWFramesContext` を指す。
    unsafe {
        let frames_ctx_ref = (*src_ptr).hw_frames_ctx;
        if frames_ctx_ref.is_null() || (*frames_ctx_ref).data.is_null() {
            return None;
        }
        let frames_ctx = (*frames_ctx_ref).data as *const ffmpeg::ffi::AVHWFramesContext;
        Some(HwFrameShape {
            width: (*frames_ctx).width,
            height: (*frames_ctx).height,
            sw_format: (*frames_ctx).sw_format as i32,
        })
    }
}

/// `av_hwframe_transfer_get_formats(..., FROM)` の先頭候補フォーマットを取得する（診断ログ専用）。
///
/// # Safety
///
/// `src_ptr` は有効かつ読み取り可能な `AVFrame*` であること。
unsafe fn first_hw_transfer_from_format(src_ptr: *const ffmpeg::ffi::AVFrame) -> Option<i32> {
    // SAFETY: 呼び出し側が有効な `src_ptr` を保証する。`hw_frames_ctx` が非 null の場合のみ
    // `av_hwframe_transfer_get_formats` を呼び出し、確保された配列を必ず `av_free` で解放する。
    unsafe {
        let frames_ctx = (*src_ptr).hw_frames_ctx;
        if frames_ctx.is_null() || (*frames_ctx).data.is_null() {
            return None;
        }
        let frames_ctx_data = (*frames_ctx).data as *const ffmpeg::ffi::AVHWFramesContext;
        if (*frames_ctx_data).device_ref.is_null() || (*frames_ctx_data).device_ctx.is_null() {
            return None;
        }
        let mut formats: *mut ffmpeg::ffi::AVPixelFormat = std::ptr::null_mut();
        let ret = ffmpeg::ffi::av_hwframe_transfer_get_formats(
            frames_ctx,
            ffmpeg::ffi::AVHWFrameTransferDirection::AV_HWFRAME_TRANSFER_DIRECTION_FROM,
            &mut formats,
            0,
        );
        if ret < 0 || formats.is_null() {
            return None;
        }
        let first = *formats;
        ffmpeg::ffi::av_free(formats.cast());
        (first != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE).then_some(first as i32)
    }
}

/// 再利用バッファを `av_hwframe_transfer_data` 前に `av_frame_unref` で解放すべきか判定する。
/// D3D12VA 転送はクロップ後表示寸法ではなく `AVHWFramesContext` の符号化寸法をコピーするため、
/// 双方の形状が確定して一致する場合のみ再利用し、不明時・不一致時は解放側（fail-closed）に倒す。
pub(in crate::ffmpeg) fn should_reset_reused_transfer_buffer(
    has_buffer: bool,
    display_dimensions_match: bool,
    is_writable: bool,
    allocated_hw_shape: Option<HwFrameShape>,
    source_hw_shape: Option<HwFrameShape>,
) -> bool {
    if !has_buffer {
        return false;
    }
    if !display_dimensions_match || !is_writable {
        return true;
    }
    match (allocated_hw_shape, source_hw_shape) {
        (Some(prev), Some(curr)) => prev != curr,
        _ => true,
    }
}

/// 転送前に再利用バッファの整合性を検査し、不一致または形状不明なら `av_frame_unref` する。
/// 返り値は `(呼出前バッファ有無, 事前解放済みか, 転送元 hw_frames_ctx 形状)`。
///
/// # Safety
///
/// `dst_ptr` は独占的に書き込み可能な有効な `AVFrame*`、`src_ptr` は読み取り可能な有効な
/// `AVFrame*` であること（互いに非エイリアス）。
pub(in crate::ffmpeg) unsafe fn prepare_reused_transfer_buffer(
    dst: &mut HwTransferScratch,
    src_ptr: *const ffmpeg::ffi::AVFrame,
) -> (bool, bool, Option<HwFrameShape>) {
    // SAFETY: 呼び出し側が `dst` / `src_ptr` の有効性と非エイリアス性を保証する。
    unsafe {
        let dst_ptr = dst.frame.as_mut_ptr();
        let has_buffer = !(*dst_ptr).buf[0].is_null();
        let display_dimensions_match =
            (*dst_ptr).width == (*src_ptr).width && (*dst_ptr).height == (*src_ptr).height;
        let is_writable = has_buffer && ffmpeg::ffi::av_frame_is_writable(dst_ptr) != 0;
        let src_hw_shape = source_hw_frame_shape(src_ptr);
        let mut released_buffer = false;
        if should_reset_reused_transfer_buffer(
            has_buffer,
            display_dimensions_match,
            is_writable,
            dst.allocated_hw_shape,
            src_hw_shape,
        ) {
            ffmpeg::ffi::av_frame_unref(dst_ptr);
            dst.allocated_hw_shape = None;
            released_buffer = true;
        }
        (has_buffer, released_buffer, src_hw_shape)
    }
}

/// `av_hwframe_transfer_data` の代わりに `D3d12DirectReadback` を試行した結果。
#[cfg(windows)]
#[derive(Debug)]
pub(in crate::ffmpeg) enum D3d12DirectOutcome {
    /// DIRECT キュー経由の CPU 読み戻しが成功した。
    Transferred,
    /// デバイスロスト・タイムアウト・コピー失敗等。`av_hwframe_transfer_data` へ落とさずフェイルクローズする。
    Fatal(YtbError),
    /// 対象外フォーマットや前提不足のため既存の `av_hwframe_transfer_data` へフォールスルーする。
    FallbackToFfmpeg,
}

#[cfg(windows)]
pub(in crate::ffmpeg) fn d3d12_readback_format_from_sw_format(
    sw_format: i32,
) -> Option<D3d12ReadbackFormat> {
    if sw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12 as i32 {
        Some(D3d12ReadbackFormat::Nv12)
    } else if sw_format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010LE as i32 {
        Some(D3d12ReadbackFormat::P010)
    } else {
        None
    }
}

#[cfg(windows)]
fn readback_format_to_av_pix_fmt(format: D3d12ReadbackFormat) -> i32 {
    match format {
        D3d12ReadbackFormat::Nv12 => ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12 as i32,
        D3d12ReadbackFormat::P010 => ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010LE as i32,
    }
}

/// `av_frame_get_buffer` で新規確保した未初期化バッファ（`av_malloc` 由来）をゼロ初期化し、
/// 直後の `from_raw_parts_mut` および後段 `frame.data(plane)` の未初期化バイト参照を防ぐ。
///
/// # Safety
///
/// `dst_ptr` は `av_frame_get_buffer` 成功直後の独占所有 `AVFrame*` であること。
#[cfg(windows)]
unsafe fn zero_initialize_av_frame_buffers(dst_ptr: *mut ffmpeg::ffi::AVFrame) {
    // SAFETY: 呼び出し側が独占所有・確保直後の `AVFrame*` を保証する。
    // 各非 null `AVBufferRef` は FFmpeg 所有の `size` バイト書き込み可能領域を指す。
    unsafe {
        for buf_ref in (*dst_ptr).buf {
            if !buf_ref.is_null() && !(*buf_ref).data.is_null() && (*buf_ref).size > 0 {
                std::ptr::write_bytes((*buf_ref).data, 0, (*buf_ref).size);
            }
        }
        let nb_ext = (*dst_ptr).nb_extended_buf;
        let ext = (*dst_ptr).extended_buf;
        if nb_ext > 0 && !ext.is_null() {
            for i in 0..(nb_ext as usize) {
                let buf_ref = *ext.add(i);
                if !buf_ref.is_null() && !(*buf_ref).data.is_null() && (*buf_ref).size > 0 {
                    std::ptr::write_bytes((*buf_ref).data, 0, (*buf_ref).size);
                }
            }
        }
    }
}

/// 表示寸法で確保された直接読み戻しバッファが `FallbackToFfmpeg`（`av_hwframe_transfer_data`）へ
/// 流れ込まないよう、`av_frame_unref` で事前解放する。
///
/// # Safety
///
/// `dst` は独占可変借用中の有効な `HwTransferScratch` であること。
#[cfg(windows)]
pub(in crate::ffmpeg) unsafe fn release_direct_display_buffer_if_needed(
    dst: &mut HwTransferScratch,
) {
    if dst.direct_display_allocated {
        // SAFETY: 呼び出し側が独占可変借用を保証する。
        unsafe {
            ffmpeg::ffi::av_frame_unref(dst.frame.as_mut_ptr());
        }
        dst.allocated_hw_shape = None;
        dst.direct_display_allocated = false;
    }
}

#[cfg(windows)]
fn write_mapped_planes_to_av_frame(
    dst_frame: &mut Video,
    target_av_fmt: i32,
    planes: &D3d12MappedPlanes<'_>,
) -> Result<(), YtbError> {
    let display_w = i32::try_from(planes.display_w())
        .map_err(|_| YtbError::Render("D3D12 読み戻し幅が i32 範囲外です".into()))?;
    let display_h = i32::try_from(planes.display_h())
        .map_err(|_| YtbError::Render("D3D12 読み戻し高さが i32 範囲外です".into()))?;
    let y_row_bytes = planes.y_row_bytes();
    let uv_row_bytes = planes.uv_row_bytes();
    let y_rows = planes.y_rows();
    let uv_rows = planes.uv_rows();

    // SAFETY: `dst_frame` は独占可変借用中の有効な `AVFrame`。
    // 再利用不可時は `av_frame_unref` 後に `av_frame_get_buffer` で再確保し、
    // プレーンの非 null・ストライド・サイズ・非重複性を確認してから行コピーする。
    unsafe {
        let dst_ptr = dst_frame.as_mut_ptr();
        let has_buf = !(*dst_ptr).buf[0].is_null();
        let reusable = has_buf
            && (*dst_ptr).format == target_av_fmt
            && (*dst_ptr).width == display_w
            && (*dst_ptr).height == display_h
            && ffmpeg::ffi::av_frame_is_writable(dst_ptr) != 0
            && !(*dst_ptr).data[0].is_null()
            && !(*dst_ptr).data[1].is_null()
            && usize::try_from((*dst_ptr).linesize[0]).is_ok_and(|p| p >= y_row_bytes)
            && usize::try_from((*dst_ptr).linesize[1]).is_ok_and(|p| p >= uv_row_bytes);
        if !reusable {
            ffmpeg::ffi::av_frame_unref(dst_ptr);
            (*dst_ptr).format = target_av_fmt;
            (*dst_ptr).width = display_w;
            (*dst_ptr).height = display_h;
            let alloc_ret = ffmpeg::ffi::av_frame_get_buffer(dst_ptr, 0);
            if alloc_ret < 0 {
                return Err(ffmpeg::Error::from(alloc_ret).into());
            }
            zero_initialize_av_frame_buffers(dst_ptr);
        }
        let y_ptr = (*dst_ptr).data[0];
        let uv_ptr = (*dst_ptr).data[1];
        if y_ptr.is_null() || uv_ptr.is_null() {
            return Err(YtbError::Render(
                "D3D12 読み戻し先 AVFrame のプレーンポインタが null です".into(),
            ));
        }
        let y_pitch = usize::try_from((*dst_ptr).linesize[0])
            .map_err(|_| YtbError::Render("D3D12 読み戻し先 Y linesize が負値です".into()))?;
        let uv_pitch = usize::try_from((*dst_ptr).linesize[1])
            .map_err(|_| YtbError::Render("D3D12 読み戻し先 UV linesize が負値です".into()))?;
        let y_len = y_pitch.checked_mul(y_rows).ok_or_else(|| {
            YtbError::Render("D3D12 読み戻し先 Y 領域長がオーバーフローしました".into())
        })?;
        let uv_len = uv_pitch.checked_mul(uv_rows).ok_or_else(|| {
            YtbError::Render("D3D12 読み戻し先 UV 領域長がオーバーフローしました".into())
        })?;
        let y_addr = y_ptr as usize;
        let uv_addr = uv_ptr as usize;
        let y_end = y_addr.checked_add(y_len).ok_or_else(|| {
            YtbError::Render("D3D12 読み戻し先 Y 終端がオーバーフローしました".into())
        })?;
        let uv_end = uv_addr.checked_add(uv_len).ok_or_else(|| {
            YtbError::Render("D3D12 読み戻し先 UV 終端がオーバーフローしました".into())
        })?;
        if !(y_end <= uv_addr || uv_end <= y_addr) {
            return Err(YtbError::Render(
                "D3D12 読み戻し先 AVFrame の Y/UV 領域が重複しています".into(),
            ));
        }
        let dst_y = std::slice::from_raw_parts_mut(y_ptr, y_len);
        let dst_uv = std::slice::from_raw_parts_mut(uv_ptr, uv_len);
        planes.copy_into_planes(dst_y, y_pitch, dst_uv, uv_pitch)
    }
}

/// `AV_PIX_FMT_D3D12`（`NV12` / `P010LE`）であれば `D3d12DirectReadback` で CPU 読み戻しを行う。
///
/// # Safety
///
/// `src_ptr` は有効かつ読み取り可能な `AVFrame*` であること。
#[cfg(windows)]
pub(in crate::ffmpeg) unsafe fn try_transfer_d3d12_direct(
    dst: &mut HwTransferScratch,
    src_ptr: *const ffmpeg::ffi::AVFrame,
    src_hw_shape: Option<HwFrameShape>,
) -> D3d12DirectOutcome {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D12::{ID3D12Fence, ID3D12Resource};

    // SAFETY: 呼び出し側が有効な `src_ptr` を保証する。`AV_PIX_FMT_D3D12` 時は
    // FFmpeg `hwcontext_d3d12va.h` 規約に従い `data[0]` が `AVD3D12VAFrame*` を指す。
    let (raw_tex, array_slice, raw_fence, fence_value, display_w, display_h, readback_format) = unsafe {
        if (*src_ptr).format != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D12 as i32 {
            return D3d12DirectOutcome::FallbackToFfmpeg;
        }
        let Some(shape) = src_hw_shape else {
            return D3d12DirectOutcome::Fatal(YtbError::Ffmpeg(
                "D3D12VA フレームの AVHWFramesContext 形状が欠落しています".into(),
            ));
        };
        let Some(readback_format) = d3d12_readback_format_from_sw_format(shape.sw_format) else {
            return D3d12DirectOutcome::FallbackToFfmpeg;
        };
        let (Ok(display_w), Ok(display_h)) = (
            u32::try_from((*src_ptr).width),
            u32::try_from((*src_ptr).height),
        ) else {
            return D3d12DirectOutcome::Fatal(YtbError::Ffmpeg(format!(
                "D3D12VA フレームの表示寸法が負値です ({}x{})",
                (*src_ptr).width,
                (*src_ptr).height
            )));
        };
        if display_w == 0 || display_h == 0 {
            return D3d12DirectOutcome::Fatal(YtbError::Ffmpeg(format!(
                "D3D12VA フレームの表示寸法が無効です ({display_w}x{display_h})"
            )));
        }
        let raw_d3d12_frame = (*src_ptr).data[0] as *const ffmpeg::ffi::AVD3D12VAFrame;
        if raw_d3d12_frame.is_null() {
            return D3d12DirectOutcome::Fatal(YtbError::Ffmpeg(
                "D3D12VA フレームの AVD3D12VAFrame ポインタが null です".into(),
            ));
        }
        let d3d12_frame = &*raw_d3d12_frame;
        let raw_tex = d3d12_frame.texture as *mut std::ffi::c_void;
        if raw_tex.is_null() {
            return D3d12DirectOutcome::Fatal(YtbError::Ffmpeg(
                "D3D12VA フレームの ID3D12Resource ポインタが null です".into(),
            ));
        }
        let Ok(array_slice) = u32::try_from(d3d12_frame.subresource_index) else {
            return D3d12DirectOutcome::Fatal(YtbError::Ffmpeg(format!(
                "D3D12VA フレームの subresource_index が負値です ({})",
                d3d12_frame.subresource_index
            )));
        };
        let raw_fence = d3d12_frame.sync_ctx.fence as *mut std::ffi::c_void;
        (
            raw_tex,
            array_slice,
            raw_fence,
            d3d12_frame.sync_ctx.fence_value,
            display_w,
            display_h,
            readback_format,
        )
    };

    // SAFETY: `raw_tex` は直前で非 null 確認済みの `AVD3D12VAFrame::texture`（`src_ptr` 生存中有効）。
    // `from_raw_borrowed` 直後に `clone()` して独立した COM 参照カウントを得る。
    let Some(texture) = (unsafe { ID3D12Resource::from_raw_borrowed(&raw_tex).cloned() }) else {
        return D3d12DirectOutcome::Fatal(YtbError::Ffmpeg(
            "D3D12VA フレームの ID3D12Resource 借用に失敗しました".into(),
        ));
    };
    let sync_fence = if !raw_fence.is_null() {
        // SAFETY: `raw_fence` は非 null 確認済みの `AVD3D12VAFrame::sync_ctx.fence`。
        unsafe { ID3D12Fence::from_raw_borrowed(&raw_fence).cloned() }
    } else {
        None
    };

    let target_av_fmt = readback_format_to_av_pix_fmt(readback_format);
    let readback = &mut dst.d3d12_readback;
    let dst_frame = &mut dst.frame;
    let res = readback.readback_with_mapped(
        D3d12ReadbackSource {
            texture: &texture,
            array_slice,
            sync_fence: sync_fence.as_ref(),
            sync_fence_value: fence_value,
            display_w,
            display_h,
            format: readback_format,
        },
        |planes| write_mapped_planes_to_av_frame(dst_frame, target_av_fmt, planes),
    );
    match res {
        Ok(()) => D3d12DirectOutcome::Transferred,
        Err(err) => D3d12DirectOutcome::Fatal(err),
    }
}

/// HW デコードフレームを既存の転記先 `HwTransferScratch` バッファへ再利用転送する。
/// 表示寸法だけでなく `AVHWFramesContext` の符号化寸法と `sw_format` が一致する定常フレームでのみ
/// バッファを再利用し、不一致時・形状不明時・非書込可能時は `av_frame_unref` 後に再確保する。
pub(in crate::ffmpeg) fn transfer_hardware_frame_reused(
    frame: &Video,
    dst: &mut HwTransferScratch,
) -> Result<(), YtbError> {
    // SAFETY: `frame.as_ptr()` は共有借用中の有効な HW `AVFrame*`、`dst.frame.as_mut_ptr()` は
    // 独占可変借用中の有効な `AVFrame*`（互いに非エイリアス）。`prepare_reused_transfer_buffer` で
    // 表示寸法・書込可否・`AVHWFramesContext` 形状（符号化寸法・`sw_format`）を検証して必要時に
    // `av_frame_unref` してから、Windows の `AV_PIX_FMT_D3D12`（`NV12`/`P010LE`）では
    // `D3d12DirectReadback`、その他は `av_hwframe_transfer_data` を実行し、成功後にスカラー属性のみを
    // `copy_reused_transfer_scalar_props` で転写する。
    unsafe {
        let src_ptr = frame.as_ptr();
        let (has_buffer, released_buffer, src_hw_shape) =
            prepare_reused_transfer_buffer(dst, src_ptr);
        #[cfg(windows)]
        if released_buffer {
            dst.direct_display_allocated = false;
        }
        #[cfg(windows)]
        let transferred_directly = match try_transfer_d3d12_direct(dst, src_ptr, src_hw_shape) {
            D3d12DirectOutcome::Transferred => {
                dst.direct_display_allocated = true;
                true
            }
            D3d12DirectOutcome::Fatal(err) => {
                dst.allocated_hw_shape = None;
                dst.direct_display_allocated = false;
                return Err(err);
            }
            D3d12DirectOutcome::FallbackToFfmpeg => false,
        };
        #[cfg(not(windows))]
        let transferred_directly = false;
        if !transferred_directly {
            // 表示寸法で確保した直接読み戻しバッファが符号化寸法コピーの av_hwframe_transfer_data へ
            // 渡されてバッファオーバーフローするのを防ぐため、フォールバック前に必ず解放する。
            #[cfg(windows)]
            release_direct_display_buffer_if_needed(dst);
            let dst_ptr = dst.frame.as_mut_ptr();
            let mut result = ffmpeg::ffi::av_hwframe_transfer_data(dst_ptr, src_ptr, 0);
            if result < 0 && has_buffer && !released_buffer {
                // 形状が一致していても FFmpeg 側制約変化等で転記できなかった場合は解放して 1 回だけ再試行する。
                ffmpeg::ffi::av_frame_unref(dst_ptr);
                dst.allocated_hw_shape = None;
                result = ffmpeg::ffi::av_hwframe_transfer_data(dst_ptr, src_ptr, 0);
            }
            if result < 0 {
                dst.allocated_hw_shape = None;
                return Err(ffmpeg::Error::from(result).into());
            }
        }
        let dst_ptr = dst.frame.as_mut_ptr();
        dst.allocated_hw_shape = src_hw_shape;
        let log_key = HwTransferLogKey {
            src_format: (*src_ptr).format,
            sw_format: src_hw_shape.map(|shape| shape.sw_format),
            dst_format: (*dst_ptr).format,
            width: (*dst_ptr).width,
            height: (*dst_ptr).height,
            dst_linesize: [
                (*dst_ptr).linesize[0],
                (*dst_ptr).linesize[1],
                (*dst_ptr).linesize[2],
            ],
        };
        if dst.last_logged_key != Some(log_key) {
            let first_transfer_fmt = first_hw_transfer_from_format(src_ptr);
            tracing::info!(
                src_format = log_key.src_format,
                sw_format = ?log_key.sw_format,
                dst_format = log_key.dst_format,
                width = log_key.width,
                height = log_key.height,
                dst_linesize = ?log_key.dst_linesize,
                first_transfer_fmt = ?first_transfer_fmt,
                "HW フレーム転送の形式・寸法・ストライドを記録しました"
            );
            dst.last_logged_key = Some(log_key);
        }
        // av_frame_copy_props は既存 side_data を置換せず追記するため、再利用 dst では呼ばない。
        // 変換に必要なスカラー属性のみ転写元からコピーし、付随データの蓄積を防止する。
        copy_reused_transfer_scalar_props(dst_ptr, src_ptr);
    }
    Ok(())
}

/// HW 転送先の再利用 `AVFrame` から既存 side_data を除去し、色空間・SAR 等のスカラー属性のみを転写する。
///
/// # Safety
///
/// `dst_ptr` は有効かつ独占的に書き込み可能な `AVFrame*`、`src_ptr` は有効かつ読み取り可能な
/// `AVFrame*` であること（`dst_ptr` の既存 `side_data` は FFmpeg API 経由で解放される）。
pub(in crate::ffmpeg) unsafe fn copy_reused_transfer_scalar_props(
    dst_ptr: *mut ffmpeg::ffi::AVFrame,
    src_ptr: *const ffmpeg::ffi::AVFrame,
) {
    // SAFETY: 本関数の `# Safety` 契約により、`dst_ptr` は有効かつ独占的に書き込み可能な `AVFrame*`、
    // `src_ptr` は有効かつ読み取り可能な `AVFrame*` である。既存 side_data を順次除去したうえで
    // スカラー色空間・SAR 属性のみをコピーする。
    unsafe {
        loop {
            if (*dst_ptr).nb_side_data <= 0 {
                break;
            }
            let sd_type = (*(*(*dst_ptr).side_data)).type_;
            ffmpeg::ffi::av_frame_remove_side_data(dst_ptr, sd_type);
        }
        (*dst_ptr).sample_aspect_ratio = (*src_ptr).sample_aspect_ratio;
        (*dst_ptr).color_range = (*src_ptr).color_range;
        (*dst_ptr).colorspace = (*src_ptr).colorspace;
        (*dst_ptr).color_primaries = (*src_ptr).color_primaries;
        (*dst_ptr).color_trc = (*src_ptr).color_trc;
        (*dst_ptr).chroma_location = (*src_ptr).chroma_location;
    }
}
