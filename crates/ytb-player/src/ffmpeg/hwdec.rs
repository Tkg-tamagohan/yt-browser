#[cfg(windows)]
use std::collections::VecDeque;
#[cfg(windows)]
use std::sync::atomic::AtomicBool;
#[cfg(windows)]
use std::sync::Arc;
use std::thread;

#[cfg(windows)]
use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::error::YtbError;
use crate::model::HwDecodeMode;
#[cfg(windows)]
use crate::model::Yuv420Frame;
#[cfg(windows)]
use crate::render::{
    D3d11SharedDeviceContext, D3d11ZeroCopyFrame, D3d11ZeroCopyRing, D3d12CrossApiContext,
    D3d12ZeroCopyRing, DirectArraySrvs, ReentrantDeviceLock, D3D12_FENCE_WAIT_TIMEOUT_MS,
};

#[cfg(windows)]
use super::hdr::effective_frame_sample_aspect_ratio;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HardwareCopyBackend {
    D3d11va,
    D3d12va,
    Nvdec,
    Vulkan,
    Vaapi,
}

impl HardwareCopyBackend {
    pub(super) fn device_type(self) -> ffmpeg::ffi::AVHWDeviceType {
        match self {
            Self::D3d11va => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            Self::D3d12va => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D12VA,
            Self::Nvdec => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            Self::Vulkan => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
            Self::Vaapi => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::D3d11va => "d3d11va-copy",
            Self::D3d12va => "d3d12va-copy",
            Self::Nvdec => "nvdec-copy",
            Self::Vulkan => "vulkan-copy",
            Self::Vaapi => "vaapi-copy",
        }
    }
}

pub(super) fn hardware_candidates(mode: HwDecodeMode) -> Vec<HardwareCopyBackend> {
    match mode {
        HwDecodeMode::Auto | HwDecodeMode::AutoCopy | HwDecodeMode::AutoSafe => {
            #[cfg(target_os = "linux")]
            {
                vec![
                    HardwareCopyBackend::Vaapi,
                    HardwareCopyBackend::Vulkan,
                    HardwareCopyBackend::Nvdec,
                ]
            }
            #[cfg(not(target_os = "linux"))]
            {
                vec![
                    HardwareCopyBackend::D3d11va,
                    HardwareCopyBackend::D3d12va,
                    HardwareCopyBackend::Nvdec,
                    HardwareCopyBackend::Vulkan,
                ]
            }
        }
        HwDecodeMode::D3d11va | HwDecodeMode::D3d11vaCopy => vec![HardwareCopyBackend::D3d11va],
        HwDecodeMode::D3d12va | HwDecodeMode::D3d12vaCopy => vec![HardwareCopyBackend::D3d12va],
        HwDecodeMode::NvdecCopy => vec![HardwareCopyBackend::Nvdec],
        HwDecodeMode::VulkanCopy => vec![HardwareCopyBackend::Vulkan],
        HwDecodeMode::VaapiCopy => vec![HardwareCopyBackend::Vaapi],
        HwDecodeMode::No | HwDecodeMode::ZeroCopyExperimental => vec![],
    }
}

pub(super) fn software_decoder_thread_count() -> usize {
    thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(2)
        .clamp(2, 8)
}

pub(super) fn configure_software_decoder_threading(context: &mut ffmpeg::codec::context::Context) {
    context.set_threading(ffmpeg::codec::threading::Config {
        kind: ffmpeg::codec::threading::Type::Frame,
        count: software_decoder_thread_count(),
    });
    // SAFETY: `context.as_mut_ptr()` は独占可変借用中の未オープン `AVCodecContext*` であり、
    // スカラーフィールド `thread_type` のビットフラグ設定のみ行う。
    unsafe {
        // ffmpeg-next の threading::Type は単一種別だけを表現できるため、
        // Frame 並列を設定した後に Slice 並列ビットを直接追加する。
        (*context.as_mut_ptr()).thread_type =
            ffmpeg::ffi::FF_THREAD_FRAME | ffmpeg::ffi::FF_THREAD_SLICE;
    }
}

/// FFmpeg の `AVCodecContext::get_format` コールバック。希望する HW ピクセルフォーマットが
/// 候補一覧にあればそれを選択し、無ければ FFmpeg 既定選択へフォールバックする。
///
/// # Safety
///
/// FFmpeg の `get_format` コールバック規約に従い、`context` は呼び出し中生存する有効な
/// `AVCodecContext*`（または NULL）、`formats` は `AV_PIX_FMT_NONE` 終端の有効な配列ポインタ
/// （または NULL）であること。`(*context).opaque` は `pixel_format as usize + 1` または NULL を格納する。
pub(super) unsafe extern "C" fn hardware_get_format(
    context: *mut ffmpeg::ffi::AVCodecContext,
    formats: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    // SAFETY: `context`・`formats` の非 null を確認したうえで、`AV_PIX_FMT_NONE` 終端の
    // 候補配列を走査し、一致が無ければ `avcodec_default_get_format` へ委譲する。
    unsafe {
        if context.is_null() || formats.is_null() {
            return ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        }
        let opaque = (*context).opaque;
        if opaque.is_null() {
            return ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        }
        // opaque には実ポインタではなく pixel format 値 + 1 を格納する。
        // FFmpeg は opaque を透過的にコールバックへ返すだけで dereference しない。
        let desired_value = opaque as usize - 1;
        let mut current = formats;
        while *current != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *current as i32 as usize == desired_value {
                return *current;
            }
            current = current.add(1);
        }
        // hwaccel 側がプロファイルや解像度を拒否した再交渉では、desired が
        // 候補から外れる。NONE を返すと decode 全体が失敗するため、FFmpeg の
        // 既定選択へ委ねて同じ decoder context のソフトウェア経路へ退避する。
        ffmpeg::ffi::avcodec_default_get_format(context, formats)
    }
}

pub(super) fn hardware_pixel_format(
    codec: ffmpeg::Codec,
    device_type: ffmpeg::ffi::AVHWDeviceType,
) -> Option<ffmpeg::ffi::AVPixelFormat> {
    // SAFETY: `codec.as_ptr()` は有効な静的 `AVCodec*` であり、`avcodec_get_hw_config` は
    // 読み取り専用の静的設定構造体ポインタまたは NULL を返す（解放不要）。
    unsafe {
        let mut index = 0;
        loop {
            let config = ffmpeg::ffi::avcodec_get_hw_config(codec.as_ptr(), index);
            if config.is_null() {
                return None;
            }
            let config = &*config;
            if config.device_type == device_type
                && config.methods & ffmpeg::ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0
            {
                return Some(config.pix_fmt);
            }
            index += 1;
        }
    }
}

pub(super) fn find_hardware_decoder(
    codec_id: ffmpeg::codec::Id,
    device_type: ffmpeg::ffi::AVHWDeviceType,
) -> Option<(ffmpeg::Codec, ffmpeg::ffi::AVPixelFormat)> {
    // SAFETY: `opaque` を NULL 初期化して `av_codec_iterate` で FFmpeg の静的コーデック表を走査し、
    // NULL で終了する。返却される `AVCodec*` はプロセス寿命の不変データであり解放不要。
    unsafe {
        let wanted_id: ffmpeg::ffi::AVCodecID = codec_id.into();
        let mut opaque = std::ptr::null_mut();
        loop {
            let codec_ptr = ffmpeg::ffi::av_codec_iterate(&mut opaque);
            if codec_ptr.is_null() {
                return None;
            }
            if ffmpeg::ffi::av_codec_is_decoder(codec_ptr) == 0 || (*codec_ptr).id != wanted_id {
                continue;
            }
            let codec = ffmpeg::Codec::wrap(codec_ptr);
            if let Some(pixel_format) = hardware_pixel_format(codec, device_type) {
                return Some((codec, pixel_format));
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn vaapi_runtime_libraries_present() -> bool {
    const LIB_DIRS: &[&str] = &[
        "/lib",
        "/usr/lib",
        "/lib64",
        "/usr/lib64",
        "/lib/x86_64-linux-gnu",
        "/usr/lib/x86_64-linux-gnu",
        "/lib/aarch64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
    ];
    let has_library = |name: &str| {
        LIB_DIRS
            .iter()
            .any(|dir| std::path::Path::new(dir).join(name).exists())
    };
    has_library("libva.so.2") && has_library("libva-drm.so.2")
}

#[cfg(not(target_os = "linux"))]
fn vaapi_runtime_libraries_present() -> bool {
    true
}

fn open_hardware_decoder(
    parameters: ffmpeg::codec::Parameters,
    backend: HardwareCopyBackend,
) -> Result<ffmpeg::decoder::Video, YtbError> {
    if matches!(backend, HardwareCopyBackend::Vaapi) && !vaapi_runtime_libraries_present() {
        return Err(YtbError::Ffmpeg(
            "vaapi-copy に必要な libva/libva-drm が見つかりません".to_string(),
        ));
    }
    let mut context = ffmpeg::codec::context::Context::from_parameters(parameters)?;
    let codec_id = context.id();
    let Some((codec, pixel_format)) = find_hardware_decoder(codec_id, backend.device_type()) else {
        return Err(YtbError::Ffmpeg(format!(
            "{} に対応する decoder hwaccel が見つかりません",
            backend.name()
        )));
    };
    // SAFETY: `context.as_mut_ptr()` は独占所有の未オープン `AVCodecContext*`。
    // `av_hwdevice_ctx_create` 成功時に得た `AVBufferRef*` 所有権を `hw_device_ctx` へ移譲する
    // （`Context::drop` 時の `avcodec_free_context` で解放される）。`opaque` は整数値のため解放不要。
    unsafe {
        let context_ptr = context.as_mut_ptr();
        let mut device_context = std::ptr::null_mut();
        let result = ffmpeg::ffi::av_hwdevice_ctx_create(
            &mut device_context,
            backend.device_type(),
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        );
        if result < 0 || device_context.is_null() {
            return Err(ffmpeg::Error::from(result).into());
        }
        (*context_ptr).hw_device_ctx = device_context;
        // codec open 後も FFmpeg 側が参照するコールバック状態。FFmpeg は opaque を
        // dereference せず get_format へ返すだけなので、小さな列挙値を +1 した整数として
        // 格納し、decoder 再オープンごとのヒープリークを避ける。
        (*context_ptr).opaque = (pixel_format as i32 as usize + 1) as *mut std::ffi::c_void;
        (*context_ptr).get_format = Some(hardware_get_format);
    }
    let decoder = context
        .decoder()
        .open_as(codec)?
        .video()
        .map_err(Into::<YtbError>::into)?;
    if matches!(backend, HardwareCopyBackend::Vulkan) {
        tracing::warn!(
            backend = backend.name(),
            codec = codec.name(),
            ?codec_id,
            pix_fmt = ?pixel_format,
            "vulkan-copy バックエンドを有効化しました（ドライバ / FFmpeg 依存の診断対象経路）"
        );
    } else {
        tracing::info!(
            backend = backend.name(),
            codec = codec.name(),
            ?codec_id,
            pix_fmt = ?pixel_format,
            "hwdec-copy デコーダの形式交渉情報を記録しました"
        );
    }
    Ok(decoder)
}

/// FFmpeg `AVD3D11VADeviceContext::lock` コールバック。
///
/// # Safety
///
/// `lock_ctx` が非 null の場合、`open_d3d11_zero_copy_decoder` が `Arc::into_raw` で登録した
/// `ReentrantDeviceLock` を指し、`d3d11_ffmpeg_free_lock` 実行まで生存していること。
#[cfg(windows)]
unsafe extern "C" fn d3d11_ffmpeg_lock(lock_ctx: *mut std::ffi::c_void) {
    if !lock_ctx.is_null() {
        // SAFETY: `# Safety` 契約により `lock_ctx` は生存中の `ReentrantDeviceLock` 共有参照であり、
        // `lock_raw` は内部で再入可能ミューテックスによるスレッド安全な同期を行う。
        let lock = unsafe { &*(lock_ctx as *const ReentrantDeviceLock) };
        lock.lock_raw();
    }
}

/// FFmpeg `AVD3D11VADeviceContext::unlock` コールバック。
///
/// # Safety
///
/// `d3d11_ffmpeg_lock` と対で呼ばれ、`lock_ctx` が非 null の場合は `d3d11_ffmpeg_free_lock`
/// 実行まで生存する有効な `ReentrantDeviceLock` を指すこと。
#[cfg(windows)]
unsafe extern "C" fn d3d11_ffmpeg_unlock(lock_ctx: *mut std::ffi::c_void) {
    if !lock_ctx.is_null() {
        // SAFETY: `# Safety` 契約により `lock_ctx` は生存中の `ReentrantDeviceLock` 共有参照である。
        let lock = unsafe { &*(lock_ctx as *const ReentrantDeviceLock) };
        lock.unlock_raw();
    }
}

/// FFmpeg `AVHWDeviceContext::free` コールバック。登録済みの `ReentrantDeviceLock` を回収する。
///
/// # Safety
///
/// デバイスコンテキスト破棄時に 1 回だけ呼ばれ、`ctx` が非 null の場合は有効な `AVHWDeviceContext*`
/// であり、`(*ctx).user_opaque` が非 null なら `open_d3d11_zero_copy_decoder` の `Arc::into_raw`
/// 由来ポインタであること。
#[cfg(windows)]
unsafe extern "C" fn d3d11_ffmpeg_free_lock(ctx: *mut ffmpeg::ffi::AVHWDeviceContext) {
    // SAFETY: `# Safety` 契約により `ctx` は破棄処理中の有効な `AVHWDeviceContext*` であり、
    // `user_opaque` の `Arc::into_raw` 由来ポインタを 1 回だけ `Arc::from_raw` で回収後 NULL クリアする。
    unsafe {
        if !ctx.is_null() && !(*ctx).user_opaque.is_null() {
            let _ = Arc::from_raw((*ctx).user_opaque as *const ReentrantDeviceLock);
            (*ctx).user_opaque = std::ptr::null_mut();
        }
    }
}

/// B-2 直接 SRV 経路で FFmpeg `AVFrame` の参照カウントを保持するスレッド安全ラッパ。
#[cfg(windows)]
struct OwnedVideoFrame(#[allow(dead_code)] Video);

// SAFETY: `AVFrame` の内部 `AVBufferRef` は原子参照カウントでスレッド安全に解放できる。
// 所有後は一切書き換えず `Drop` 時の `av_frame_free` のみを行う。
#[cfg(windows)]
unsafe impl Send for OwnedVideoFrame {}
// SAFETY: 同上。`&OwnedVideoFrame` 経由での可変操作は存在せず、参照カウント解放のみ行うため Sync は安全。
#[cfg(windows)]
unsafe impl Sync for OwnedVideoFrame {}

#[cfg(windows)]
struct CachedDirectArraySrvs {
    tex_ptr: usize,
    array_size: u32,
    is_10bit: bool,
    slots: Vec<Option<Arc<DirectArraySrvs>>>,
}

#[cfg(windows)]
pub(super) struct D3d11ZeroCopyState {
    shared: D3d11SharedDeviceContext,
    ring: D3d11ZeroCopyRing,
    use_ring_fallback: bool,
    /// デコーダの `Texture2DArray` スライス単位で共有する直接 SRV キャッシュ。
    /// `FirstArraySlice = slice, ArraySize = 1` で生成し、デコーダ破棄時に同時解放されるため
    /// VRAM 残留・ポインタ再利用 ABA・AMD RDNA3 の配列 UV ストライド不整合をすべて回避する。
    cached_direct_srvs: Option<CachedDirectArraySrvs>,
}

#[cfg(windows)]
impl D3d11ZeroCopyState {
    pub(super) fn new(shared: D3d11SharedDeviceContext) -> Self {
        let ring = D3d11ZeroCopyRing::new(shared.clone());
        Self {
            shared,
            ring,
            use_ring_fallback: false,
            cached_direct_srvs: None,
        }
    }

    pub(super) fn device_generation(&self) -> u64 {
        self.shared.device_generation()
    }

    pub(super) fn is_device_invalidated(&self) -> bool {
        self.shared.is_invalidated()
    }

    pub(super) fn shared(&self) -> &D3d11SharedDeviceContext {
        &self.shared
    }

    pub(super) fn build_gpu_frame(
        &mut self,
        decoded: Video,
        fallback_sar: (u32, u32),
        cancel: &AtomicBool,
    ) -> Result<Option<Yuv420Frame>, YtbError> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};

        if self.shared.is_invalidated() {
            return Err(YtbError::Render(
                "D3D11 デバイスが失効済みのためゼロコピーフレーム生成を中断しました".into(),
            ));
        }

        let width = decoded.width();
        let height = decoded.height();
        let (sar_num, sar_den) = effective_frame_sample_aspect_ratio(&decoded, fallback_sar);
        // SAFETY: `decoded` は有効な D3D11VA `AVFrame`。FFmpeg D3D11VA 規約に従い `data[0]` に
        // `ID3D11Texture2D*`、`data[1]` に配列スライス番号が格納される。`hw_frames_ctx` と `data` は
        // 非 null 確認のうえで `sw_format` のみ読み取る。
        let (raw_tex, array_slice, is_10bit) = unsafe {
            let ptr = decoded.as_ptr();
            let raw_tex = (*ptr).data[0] as *mut std::ffi::c_void;
            let array_slice = (*ptr).data[1] as usize as u32;
            let is_10bit = if !(*ptr).hw_frames_ctx.is_null() {
                let frames_ctx =
                    (*(*ptr).hw_frames_ctx).data as *const ffmpeg::ffi::AVHWFramesContext;
                !frames_ctx.is_null()
                    && matches!(
                        (*frames_ctx).sw_format,
                        ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010LE
                            | ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010BE
                    )
            } else {
                false
            };
            (raw_tex, array_slice, is_10bit)
        };
        if raw_tex.is_null() {
            return Err(YtbError::Ffmpeg(
                "D3D11VA フレームの ID3D11Texture2D ポインタが null です".into(),
            ));
        }
        // SAFETY: `raw_tex` は直前で非 null 確認済みの `AVFrame::data[0]` 由来 `ID3D11Texture2D*`
        // （`decoded` 生存中有効）であり、`from_raw_borrowed` で借用直後に `clone()` して
        // COM 参照カウントを増やした独立所有ハンドルを得る。
        let texture = unsafe {
            ID3D11Texture2D::from_raw_borrowed(&raw_tex)
                .ok_or_else(|| YtbError::Ffmpeg("ID3D11Texture2D の借用に失敗しました".into()))?
                .clone()
        };
        let bit_depth = if is_10bit { 10 } else { 8 };
        let high_bit_upper_aligned = is_10bit;

        // 一次経路 (B-2): デコーダ Texture2DArray スライスを GPU コピー 0 回で直接 SRV サンプル。
        if !self.use_ring_fallback {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: `texture` は COM 参照カウントで生存保証された有効な `ID3D11Texture2D`、
            // `&mut desc` は有効な書き込み先（読み取り専用メタデータ照会）。
            unsafe { texture.GetDesc(&mut desc) };
            let tex_key = raw_tex as usize;
            let array_size = desc.ArraySize.max(1);
            let slice_idx = array_slice as usize;
            let needs_reset = self.cached_direct_srvs.as_ref().is_none_or(|cached| {
                cached.tex_ptr != tex_key
                    || cached.array_size != array_size
                    || cached.is_10bit != is_10bit
            });
            if needs_reset {
                self.cached_direct_srvs = Some(CachedDirectArraySrvs {
                    tex_ptr: tex_key,
                    array_size,
                    is_10bit,
                    slots: vec![None; array_size as usize],
                });
            }
            let cached_slot = self
                .cached_direct_srvs
                .as_mut()
                .and_then(|cached| cached.slots.get_mut(slice_idx));
            let srvs = if let Some(slot) = cached_slot {
                if let Some(existing) = slot.as_ref() {
                    Some(Arc::clone(existing))
                } else {
                    match self
                        .shared
                        .create_direct_array_srvs(&texture, array_slice, is_10bit)
                    {
                        Ok(created) => {
                            *slot = Some(Arc::clone(&created));
                            Some(created)
                        }
                        Err(error) => {
                            if self.shared.is_invalidated()
                                || self.shared.device_removed_reason().is_err()
                            {
                                self.shared.mark_invalidated();
                                return Err(error);
                            }
                            tracing::warn!(
                                error = %error,
                                "D3D11VA 直接 SRV 作成不可のため同一デバイス内 K=5 リング経路 (B-1) へ自動退避します"
                            );
                            self.cached_direct_srvs = None;
                            self.use_ring_fallback = true;
                            None
                        }
                    }
                }
            } else {
                self.cached_direct_srvs = None;
                self.use_ring_fallback = true;
                None
            };
            if let Some(srvs) = srvs {
                let owner: Arc<dyn std::any::Any + Send + Sync> =
                    Arc::new(OwnedVideoFrame(decoded));
                let gpu_frame = Arc::new(D3d11ZeroCopyFrame::from_direct_array_slice(
                    &texture,
                    srvs,
                    is_10bit,
                    owner,
                    self.shared.device_generation(),
                ));
                let frame = Yuv420Frame::new_gpu(
                    width,
                    height,
                    bit_depth,
                    sar_num,
                    sar_den,
                    high_bit_upper_aligned,
                    gpu_frame,
                );
                frame.validate()?;
                return Ok(Some(frame));
            }
        }

        // 自動退避経路 (B-1): 同一 ID3D11Device 上の独立 K=5 リングへ可視 D3D11_BOX のみ GPU コピー。
        let Some(gpu_frame) = self.ring.copy_from_array_slice(
            &texture,
            array_slice,
            width,
            height,
            is_10bit,
            cancel,
        )?
        else {
            return Ok(None);
        };
        drop(decoded);
        let frame = Yuv420Frame::new_gpu(
            width,
            height,
            bit_depth,
            sar_num,
            sar_den,
            high_bit_upper_aligned,
            gpu_frame,
        );
        frame.validate()?;
        Ok(Some(frame))
    }
}

/// `AV_PIX_FMT_D3D12` は `ffmpeg-next::format::Pixel` に未ラップのため生 `AVPixelFormat` で判定する。
#[cfg(windows)]
pub(super) fn is_d3d12_video_frame(frame: &Video) -> bool {
    // SAFETY: `frame.as_ptr()` は借用中の有効な `AVFrame*` であり、`format` はスカラーフィールド。
    unsafe { (*frame.as_ptr()).format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D12 as i32 }
}

/// D3D12VA クロス API 共有コピーの GPU 完了待ちで一時保持する `AVFrame` の上限。
/// コピー完了フェンスが通過した時点で即座に `drop` するため、通常定常時は 0〜1 枚のみとなる。
#[cfg(windows)]
const MAX_IN_FLIGHT_D3D12_SOURCES: usize = 2;

#[cfg(windows)]
pub(super) struct D3d12ZeroCopyState {
    shared: D3d11SharedDeviceContext,
    ring: D3d12ZeroCopyRing,
    /// `CopyTextureRegion` が GPU 上で読み取り中のソース `AVD3D12VAFrame` を
    /// コピー完了フェンス到達までだけ保持し、FFmpeg DPB の上書きレースを防ぐ。
    in_flight_sources: VecDeque<(u64, OwnedVideoFrame)>,
}

#[cfg(windows)]
pub(super) fn extract_d3d12_sync_fence(
    frame: &Video,
) -> (
    Option<windows::Win32::Graphics::Direct3D12::ID3D12Fence>,
    Option<u64>,
) {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D12::ID3D12Fence;

    // SAFETY: `frame` は有効な `AVFrame`。`AV_PIX_FMT_D3D12` かつ `data[0]` 非 null 時のみ
    // `AVD3D12VAFrame` として参照し、フェンスポインタが非 null の場合のみ借用複製する。
    unsafe {
        let ptr = frame.as_ptr();
        if ptr.is_null()
            || (*ptr).format != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D12 as std::ffi::c_int
        {
            return (None, None);
        }
        let raw_d3d12_frame = (*ptr).data[0] as *const ffmpeg::ffi::AVD3D12VAFrame;
        if raw_d3d12_frame.is_null() {
            return (None, None);
        }
        let d3d12_frame = &*raw_d3d12_frame;
        let raw_fence = d3d12_frame.sync_ctx.fence as *mut std::ffi::c_void;
        let fence_value = d3d12_frame.sync_ctx.fence_value;
        let fence = (!raw_fence.is_null())
            .then(|| ID3D12Fence::from_raw_borrowed(&raw_fence).cloned())
            .flatten();
        (fence, (fence_value > 0).then_some(fence_value))
    }
}

#[cfg(windows)]
impl Drop for D3d12ZeroCopyState {
    fn drop(&mut self) {
        let Some((newest_copy_val, newest_frame)) = self.in_flight_sources.back() else {
            return;
        };
        let (src_fence, src_target) = extract_d3d12_sync_fence(&newest_frame.0);
        let completed = !self.shared.is_invalidated()
            && !self.ring.has_wait_failed()
            && self.ring.device_removed_reason().is_ok()
            && self
                .ring
                .wait_copy_value_with_diag(
                    "hwdec::drop",
                    *newest_copy_val,
                    D3D12_FENCE_WAIT_TIMEOUT_MS,
                    src_fence.as_ref(),
                    src_target,
                )
                .is_ok();
        if completed {
            self.in_flight_sources.clear();
        } else {
            self.ring.mark_aborted();
            // 未シグナルまたは待機不能時は `in_flight_sources` を clear しない。
            // フィールド宣言順により `ring`（`copy_queue` を含む）が先に破棄された後で
            // `OwnedVideoFrame` を解放する。
        }
    }
}

#[cfg(windows)]
impl D3d12ZeroCopyState {
    pub(super) fn new(shared: D3d11SharedDeviceContext, d3d12_ctx: D3d12CrossApiContext) -> Self {
        let ring = D3d12ZeroCopyRing::new(shared.clone(), d3d12_ctx);
        Self {
            shared,
            ring,
            in_flight_sources: VecDeque::with_capacity(MAX_IN_FLIGHT_D3D12_SOURCES + 1),
        }
    }

    pub(super) fn device_generation(&self) -> u64 {
        self.shared.device_generation()
    }

    pub(super) fn is_device_invalidated(&self) -> bool {
        self.shared.is_invalidated()
    }

    pub(super) fn shared(&self) -> &D3d11SharedDeviceContext {
        &self.shared
    }

    #[cfg(test)]
    pub(super) fn aborted_flag_for_test(&self) -> Arc<AtomicBool> {
        self.ring.aborted_flag_for_test()
    }

    #[cfg(test)]
    pub(super) fn push_in_flight_for_test(&mut self, copy_fence_value: u64, frame: Video) {
        self.in_flight_sources
            .push_back((copy_fence_value, OwnedVideoFrame(frame)));
    }

    #[cfg(test)]
    pub(super) fn in_flight_len_for_test(&self) -> usize {
        self.in_flight_sources.len()
    }

    pub(super) fn retire_sources_on_flush(&mut self) {
        if self.in_flight_sources.is_empty() {
            return;
        }
        // シーク / 再接続 / flush 時はブロックを避けるため完了済みソースのみ非ブロッキング回収する。
        // デバイスロスト (`u64::MAX`) 時は `completed_copy_value()` 内で `aborted` / `fence_wait_failed` が記録される。
        if let Ok(completed) = self.ring.completed_copy_value() {
            while self
                .in_flight_sources
                .front()
                .is_some_and(|(copy_val, _)| *copy_val <= completed)
            {
                self.in_flight_sources.pop_front();
            }
        }
    }

    fn retire_completed_sources(&mut self) -> Result<(), YtbError> {
        if self.in_flight_sources.is_empty() {
            return Ok(());
        }
        let completed = self.ring.completed_copy_value()?;
        while self
            .in_flight_sources
            .front()
            .is_some_and(|(copy_val, _)| *copy_val <= completed)
        {
            self.in_flight_sources.pop_front();
        }
        while self.in_flight_sources.len() >= MAX_IN_FLIGHT_D3D12_SOURCES {
            let Some((oldest_val, oldest_frame)) = self.in_flight_sources.front() else {
                break;
            };
            let target = *oldest_val;
            let (src_fence, src_target) = extract_d3d12_sync_fence(&oldest_frame.0);
            self.ring.wait_copy_value_with_diag(
                "hwdec::retire_completed_sources",
                target,
                D3D12_FENCE_WAIT_TIMEOUT_MS,
                src_fence.as_ref(),
                src_target,
            )?;
            self.in_flight_sources.pop_front();
        }
        Ok(())
    }

    pub(super) fn build_gpu_frame(
        &mut self,
        decoded: Video,
        fallback_sar: (u32, u32),
        cancel: &AtomicBool,
    ) -> Result<Option<Yuv420Frame>, YtbError> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D12::{ID3D12Fence, ID3D12Resource};

        if self.shared.is_invalidated() {
            return Err(YtbError::Render(
                "D3D11 デバイスが失効済みのため D3D12VA ゼロコピーフレーム生成を中断しました"
                    .into(),
            ));
        }

        if let Err(err) = self.retire_completed_sources() {
            if self.shared.device_removed_reason().is_err() {
                self.shared.mark_invalidated();
            }
            return Err(err);
        }

        let width = decoded.width();
        let height = decoded.height();
        let (sar_num, sar_den) = effective_frame_sample_aspect_ratio(&decoded, fallback_sar);

        // SAFETY: `decoded` は有効な `AV_PIX_FMT_D3D12` `AVFrame`。
        // FFmpeg `hwcontext_d3d12va.h` 規約に従い `data[0]` は `AVD3D12VAFrame*` を指す。
        // `hw_frames_ctx` と各ポインタは非 null 確認のうえで参照する。
        let (raw_tex, subresource_index, raw_fence, fence_value, is_10bit) = unsafe {
            let ptr = decoded.as_ptr();
            let raw_d3d12_frame = (*ptr).data[0] as *const ffmpeg::ffi::AVD3D12VAFrame;
            if raw_d3d12_frame.is_null() {
                return Err(YtbError::Ffmpeg(
                    "D3D12VA フレームの AVD3D12VAFrame ポインタが null です".into(),
                ));
            }
            let d3d12_frame = &*raw_d3d12_frame;
            let raw_tex = d3d12_frame.texture as *mut std::ffi::c_void;
            let subresource_index = d3d12_frame.subresource_index;
            let raw_fence = d3d12_frame.sync_ctx.fence as *mut std::ffi::c_void;
            let fence_value = d3d12_frame.sync_ctx.fence_value;
            let is_10bit = if !(*ptr).hw_frames_ctx.is_null() {
                let frames_ctx =
                    (*(*ptr).hw_frames_ctx).data as *const ffmpeg::ffi::AVHWFramesContext;
                !frames_ctx.is_null()
                    && matches!(
                        (*frames_ctx).sw_format,
                        ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010LE
                            | ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010BE
                    )
            } else {
                false
            };
            (raw_tex, subresource_index, raw_fence, fence_value, is_10bit)
        };
        if raw_tex.is_null() {
            return Err(YtbError::Ffmpeg(
                "D3D12VA フレームの ID3D12Resource ポインタが null です".into(),
            ));
        }
        let array_slice = u32::try_from(subresource_index).map_err(|_| {
            YtbError::Ffmpeg(format!(
                "D3D12VA フレームの subresource_index が負値です ({subresource_index})"
            ))
        })?;

        // SAFETY: `raw_tex` は直前で非 null 確認済みの `AVD3D12VAFrame::texture`（`decoded` 生存中有効）。
        // `from_raw_borrowed` 直後に `clone()` して独立した COM 参照カウントを得る。
        let texture = unsafe {
            ID3D12Resource::from_raw_borrowed(&raw_tex)
                .ok_or_else(|| YtbError::Ffmpeg("ID3D12Resource の借用に失敗しました".into()))?
                .clone()
        };
        let sync_fence = if !raw_fence.is_null() {
            // SAFETY: `raw_fence` は非 null 確認済みの `AVD3D12VAFrame::sync_ctx.fence`。
            unsafe { ID3D12Fence::from_raw_borrowed(&raw_fence).cloned() }
        } else {
            None
        };

        let copy_res = self.ring.copy_from_d3d12_resource(
            &texture,
            array_slice,
            sync_fence.as_ref(),
            fence_value,
            width,
            height,
            is_10bit,
            cancel,
        );
        let (gpu_frame, copy_fence_value) = match copy_res {
            Ok(Some(pair)) => pair,
            Ok(None) => return Ok(None),
            Err(err) => {
                if self.shared.device_removed_reason().is_err() {
                    self.shared.mark_invalidated();
                }
                return Err(err);
            }
        };

        // コピーが GPU 上で進行中の間だけ `decoded` を保持し、次回以降または上限到達時に即 drop する。
        self.in_flight_sources
            .push_back((copy_fence_value, OwnedVideoFrame(decoded)));
        match self.ring.completed_copy_value() {
            Ok(completed) => {
                while self
                    .in_flight_sources
                    .front()
                    .is_some_and(|(copy_val, _)| *copy_val <= completed)
                {
                    self.in_flight_sources.pop_front();
                }
            }
            Err(err) => {
                if self.shared.device_removed_reason().is_err() {
                    self.shared.mark_invalidated();
                }
                return Err(err);
            }
        }

        let bit_depth = if is_10bit { 10 } else { 8 };
        let high_bit_upper_aligned = is_10bit;
        let frame = Yuv420Frame::new_gpu(
            width,
            height,
            bit_depth,
            sar_num,
            sar_den,
            high_bit_upper_aligned,
            gpu_frame,
        );
        frame.validate()?;
        Ok(Some(frame))
    }
}

#[cfg(windows)]
pub(super) enum ZeroCopyState {
    D3d11(D3d11ZeroCopyState),
    D3d12(D3d12ZeroCopyState),
}

#[cfg(windows)]
impl ZeroCopyState {
    pub(super) fn device_generation(&self) -> u64 {
        match self {
            Self::D3d11(state) => state.device_generation(),
            Self::D3d12(state) => state.device_generation(),
        }
    }

    pub(super) fn is_device_invalidated(&self) -> bool {
        match self {
            Self::D3d11(state) => state.is_device_invalidated(),
            Self::D3d12(state) => state.is_device_invalidated(),
        }
    }

    pub(super) fn shared(&self) -> &D3d11SharedDeviceContext {
        match self {
            Self::D3d11(state) => state.shared(),
            Self::D3d12(state) => state.shared(),
        }
    }

    pub(super) fn retire_sources_on_flush(&mut self) {
        match self {
            Self::D3d11(_) => {}
            Self::D3d12(state) => state.retire_sources_on_flush(),
        }
    }

    pub(super) fn backend_name(&self) -> &'static str {
        match self {
            Self::D3d11(_) => "d3d11va-zero-copy",
            Self::D3d12(_) => "d3d12va-zero-copy",
        }
    }

    pub(super) fn is_d3d12(&self) -> bool {
        matches!(self, Self::D3d12(_))
    }

    pub(super) fn matches_frame(&self, frame: &Video) -> bool {
        match self {
            Self::D3d11(_) => frame.format() == ffmpeg::format::Pixel::D3D11,
            Self::D3d12(_) => is_d3d12_video_frame(frame),
        }
    }

    pub(super) fn build_gpu_frame(
        &mut self,
        decoded: Video,
        fallback_sar: (u32, u32),
        cancel: &AtomicBool,
    ) -> Result<Option<Yuv420Frame>, YtbError> {
        match self {
            Self::D3d11(state) => state.build_gpu_frame(decoded, fallback_sar, cancel),
            Self::D3d12(state) => state.build_gpu_frame(decoded, fallback_sar, cancel),
        }
    }
}

/// D3D11 描画器と LUID 一致する `ID3D12Device` を生成・注入して
/// FFmpeg D3D12VA → D3D11 クロス API ゼロコピーデコーダを開く（Issue #598 案 A-2）。
#[cfg(windows)]
pub(super) fn open_d3d12_zero_copy_decoder(
    parameters: ffmpeg::codec::Parameters,
    shared: &D3d11SharedDeviceContext,
) -> Result<(ffmpeg::decoder::Video, D3d12ZeroCopyState), YtbError> {
    use windows::core::Interface;

    if !shared.supports_zero_copy() {
        return Err(YtbError::Ffmpeg(
            "WARP または非動画デバイスのため D3D12VA クロス API ゼロコピーを無効化します".into(),
        ));
    }
    if shared.is_invalidated() {
        return Err(YtbError::Render(
            "D3D11 デバイスが失効済みのため D3D12VA ゼロコピーを開けません".into(),
        ));
    }
    let mut context = ffmpeg::codec::context::Context::from_parameters(parameters)?;
    let Some((codec, pixel_format)) = find_hardware_decoder(
        context.id(),
        ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D12VA,
    ) else {
        return Err(YtbError::Ffmpeg(
            "d3d12va ゼロコピーに対応する decoder hwaccel が見つかりません".into(),
        ));
    };
    let d3d12_ctx = D3d12CrossApiContext::create_for_d3d11(shared.adapter_luid(), shared.device())?;

    // SAFETY: `av_hwdevice_ctx_alloc` で確保した D3D12VA `AVHWDeviceContext` へ、
    // COM 参照カウントを加算した `ID3D12Device`（`clone().into_raw()`、FFmpeg 破棄時に Release）を設定する。
    // `resource_flags` / `heap_flags` は既定（NONE）のままにしてデコーダ互換性を最大化する。
    // `av_hwdevice_ctx_init` 失敗時は `av_buffer_unref` で解放し、成功時は `(*context_ptr).hw_device_ctx` へ移譲する。
    unsafe {
        let mut device_ctx_buf = ffmpeg::ffi::av_hwdevice_ctx_alloc(
            ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D12VA,
        );
        if device_ctx_buf.is_null() {
            return Err(YtbError::Ffmpeg(
                "av_hwdevice_ctx_alloc(D3D12VA) に失敗しました".into(),
            ));
        }
        let hwdev_ctx = (*device_ctx_buf).data as *mut ffmpeg::ffi::AVHWDeviceContext;
        let d3d12_hwctx = (*hwdev_ctx).hwctx as *mut ffmpeg::ffi::AVD3D12VADeviceContext;
        (*d3d12_hwctx).device = d3d12_ctx.d3d12_device().clone().into_raw().cast();

        let init_res = ffmpeg::ffi::av_hwdevice_ctx_init(device_ctx_buf);
        if init_res < 0 {
            ffmpeg::ffi::av_buffer_unref(&mut device_ctx_buf);
            return Err(ffmpeg::Error::from(init_res).into());
        }
        let context_ptr = context.as_mut_ptr();
        (*context_ptr).hw_device_ctx = device_ctx_buf;
        (*context_ptr).extra_hw_frames = 5;
        (*context_ptr).opaque = (pixel_format as i32 as usize + 1) as *mut std::ffi::c_void;
        (*context_ptr).get_format = Some(hardware_get_format);
    }
    let decoder = context
        .decoder()
        .open_as(codec)?
        .video()
        .map_err(Into::<YtbError>::into)?;
    let state = D3d12ZeroCopyState::new(shared.clone(), d3d12_ctx);
    Ok((decoder, state))
}

/// 描画器と同一の `ID3D11Device` / `ID3D11DeviceContext` / 再入可能ロックを注入して
/// FFmpeg D3D11VA ゼロコピーデコーダを開く。
#[cfg(windows)]
pub(super) fn open_d3d11_zero_copy_decoder(
    parameters: ffmpeg::codec::Parameters,
    shared: &D3d11SharedDeviceContext,
) -> Result<ffmpeg::decoder::Video, YtbError> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_DECODER, D3D11_BIND_SHADER_RESOURCE};

    if !shared.supports_zero_copy() {
        return Err(YtbError::Ffmpeg(
            "WARP デバイスのため D3D11VA ゼロコピーを無効化します".into(),
        ));
    }
    let mut context = ffmpeg::codec::context::Context::from_parameters(parameters)?;
    let Some((codec, pixel_format)) = find_hardware_decoder(
        context.id(),
        ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
    ) else {
        return Err(YtbError::Ffmpeg(
            "d3d11va ゼロコピーに対応する decoder hwaccel が見つかりません".into(),
        ));
    };
    // SAFETY: `av_hwdevice_ctx_alloc` で確保した D3D11VA `AVHWDeviceContext` へ、
    // COM 参照カウントを加算した `device` / `device_context`（`clone().into_raw()`、FFmpeg 破棄時に Release）と
    // `Arc::into_raw` の `ReentrantDeviceLock`（`d3d11_ffmpeg_free_lock` で必ず回収）を設定する。
    // `av_hwdevice_ctx_init` 失敗時は `av_buffer_unref` で解放し、成功時は `(*context_ptr).hw_device_ctx` へ所有権移転する。
    unsafe {
        let mut device_ctx_buf = ffmpeg::ffi::av_hwdevice_ctx_alloc(
            ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
        );
        if device_ctx_buf.is_null() {
            return Err(YtbError::Ffmpeg(
                "av_hwdevice_ctx_alloc(D3D11VA) に失敗しました".into(),
            ));
        }
        let hwdev_ctx = (*device_ctx_buf).data as *mut ffmpeg::ffi::AVHWDeviceContext;
        let d3d11_ctx = (*hwdev_ctx).hwctx as *mut ffmpeg::ffi::AVD3D11VADeviceContext;
        let lock_ptr = Arc::into_raw(Arc::clone(shared.device_lock())) as *mut std::ffi::c_void;
        (*hwdev_ctx).user_opaque = lock_ptr;
        (*hwdev_ctx).free = Some(d3d11_ffmpeg_free_lock);
        (*d3d11_ctx).device = shared.device().clone().into_raw().cast();
        (*d3d11_ctx).device_context = shared.context().clone().into_raw().cast();
        (*d3d11_ctx).lock = Some(d3d11_ffmpeg_lock);
        (*d3d11_ctx).unlock = Some(d3d11_ffmpeg_unlock);
        (*d3d11_ctx).lock_ctx = lock_ptr;
        (*d3d11_ctx).BindFlags = (D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE).0 as u32;

        let init_res = ffmpeg::ffi::av_hwdevice_ctx_init(device_ctx_buf);
        if init_res < 0 {
            ffmpeg::ffi::av_buffer_unref(&mut device_ctx_buf);
            return Err(ffmpeg::Error::from(init_res).into());
        }
        let context_ptr = context.as_mut_ptr();
        (*context_ptr).hw_device_ctx = device_ctx_buf;
        (*context_ptr).extra_hw_frames = 5;
        (*context_ptr).opaque = (pixel_format as i32 as usize + 1) as *mut std::ffi::c_void;
        (*context_ptr).get_format = Some(hardware_get_format);
    }
    context
        .decoder()
        .open_as(codec)?
        .video()
        .map_err(Into::into)
}

pub(super) fn open_video_decoder(
    parameters: ffmpeg::codec::Parameters,
    mode: HwDecodeMode,
) -> Result<(ffmpeg::decoder::Video, bool), YtbError> {
    for backend in hardware_candidates(mode) {
        match open_hardware_decoder(parameters.clone(), backend) {
            Ok(decoder) => {
                tracing::info!(backend = backend.name(), "hwdec-copy backend enabled");
                return Ok((decoder, true));
            }
            Err(error) => {
                tracing::warn!(
                    backend = backend.name(),
                    error = %error,
                    "hwdec-copy backend disabled after initialization failure; falling back"
                );
            }
        }
    }
    if mode == HwDecodeMode::ZeroCopyExperimental {
        tracing::warn!("zero-copy hwdec is a separate experiment; using software decode");
    } else if mode == HwDecodeMode::No {
        tracing::info!("hwdec disabled by configuration; using software decode");
    } else {
        tracing::warn!(
            mode = mode.as_mpv_name(),
            "all hwdec candidates failed; falling back to software decode"
        );
    }
    let mut context = ffmpeg::codec::context::Context::from_parameters(parameters)?;
    configure_software_decoder_threading(&mut context);
    let decoder = context.decoder().video()?;
    Ok((decoder, false))
}
