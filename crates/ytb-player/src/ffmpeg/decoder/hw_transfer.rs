use std::sync::OnceLock;

use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::error::YtbError;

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
}

impl HwTransferScratch {
    pub(in crate::ffmpeg) fn empty() -> Self {
        Self {
            frame: Video::empty(),
            allocated_hw_shape: None,
            last_logged_key: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.frame = Video::empty();
        self.allocated_hw_shape = None;
        self.last_logged_key = None;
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

/// HW デコードフレームを既存の転記先 `HwTransferScratch` バッファへ再利用転送する。
/// 表示寸法だけでなく `AVHWFramesContext` の符号化寸法と `sw_format` が一致する定常フレームでのみ
/// バッファを再利用し、不一致時・形状不明時・非書込可能時は `av_frame_unref` 後に再確保する。
pub(super) fn transfer_hardware_frame_reused(
    frame: &Video,
    dst: &mut HwTransferScratch,
) -> Result<(), YtbError> {
    // SAFETY: `frame.as_ptr()` は共有借用中の有効な HW `AVFrame*`、`dst.frame.as_mut_ptr()` は
    // 独占可変借用中の有効な `AVFrame*`（互いに非エイリアス）。`prepare_reused_transfer_buffer` で
    // 表示寸法・書込可否・`AVHWFramesContext` 形状（符号化寸法・`sw_format`）を検証して必要時に
    // `av_frame_unref` してから `av_hwframe_transfer_data` を実行し、成功後にスカラー属性のみを
    // `copy_reused_transfer_scalar_props` で転写する。
    unsafe {
        let src_ptr = frame.as_ptr();
        let (has_buffer, released_buffer, src_hw_shape) =
            prepare_reused_transfer_buffer(dst, src_ptr);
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
