use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static NEXT_FRAME_ID: AtomicU64 = AtomicU64::new(1);

/// YUV420 の平面配置。`SemiPlanar2` は NV12/P010LE のように
/// Y 平面とインターリーブ UV 平面を持つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Yuv420PlaneLayout {
    Planar3,
    SemiPlanar2,
}

const MAX_POOLED_PLANES_PER_BUCKET: usize = 6;
const MAX_POOLED_BUCKETS: usize = 8;

/// 同一バイト長の YUV 平面バッファを再利用する有界フリーリスト。
/// `Vec<u8>` から `Arc<[u8]>` への変換に伴う隠れた全量再確保と毎フレームの
/// `VirtualAlloc` / `VirtualFree` を排除する。
#[derive(Debug, Default)]
pub struct PlaneBufferPool {
    buckets: Mutex<Vec<(usize, Vec<Vec<u8>>)>>,
}

impl PlaneBufferPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// `exact_len` バイト分の書き込み先 `Vec<u8>` を借り出す（`len() == 0`, `capacity() >= exact_len`）。
    pub fn acquire(&self, exact_len: usize) -> Vec<u8> {
        if exact_len == 0 {
            return Vec::new();
        }
        let mut buckets = crate::sync::lock_or_recover(&self.buckets);
        if let Some((_, list)) = buckets.iter_mut().find(|(len, _)| *len == exact_len) {
            if let Some(mut buf) = list.pop() {
                buf.clear();
                return buf;
            }
        }
        drop(buckets);
        Vec::with_capacity(exact_len)
    }

    /// 使い終えた平面バッファをプールへ返却する。上限超過時は即座に解放する。
    pub fn release(&self, mut buf: Vec<u8>, exact_len: usize) {
        if exact_len == 0 || buf.capacity() < exact_len {
            return;
        }
        buf.clear();
        let mut buckets = crate::sync::lock_or_recover(&self.buckets);
        if let Some((_, list)) = buckets.iter_mut().find(|(len, _)| *len == exact_len) {
            if list.len() < MAX_POOLED_PLANES_PER_BUCKET {
                list.push(buf);
            }
            return;
        }
        if buckets.len() >= MAX_POOLED_BUCKETS {
            buckets.remove(0);
        }
        buckets.push((exact_len, vec![buf]));
    }

    /// テスト・診断用: 現在プール内に待機中のバッファ総数を返す。
    pub fn pooled_count(&self) -> usize {
        crate::sync::lock_or_recover(&self.buckets)
            .iter()
            .map(|(_, list)| list.len())
            .sum()
    }
}

struct PooledPlaneInner {
    data: Vec<u8>,
    pool: Option<Arc<PlaneBufferPool>>,
}

impl Drop for PooledPlaneInner {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let data = std::mem::take(&mut self.data);
            let exact_len = data.len();
            pool.release(data, exact_len);
        }
    }
}

#[derive(Clone)]
enum PlaneBufferRepr {
    Empty,
    Shared(Arc<PooledPlaneInner>),
}

/// 参照カウント共有とプール返却を両立する YUV 平面バッファ。
/// `Vec<u8>` をコピーせずそのまま包むため、`Arc<[u8]>` 変換時の二重確保が発生しない。
#[derive(Clone)]
pub struct PlaneBuffer(PlaneBufferRepr);

impl PlaneBuffer {
    pub fn empty() -> Self {
        Self(PlaneBufferRepr::Empty)
    }

    pub fn from_vec(data: Vec<u8>) -> Self {
        if data.is_empty() {
            Self(PlaneBufferRepr::Empty)
        } else {
            Self(PlaneBufferRepr::Shared(Arc::new(PooledPlaneInner {
                data,
                pool: None,
            })))
        }
    }

    pub fn from_pooled(data: Vec<u8>, pool: Arc<PlaneBufferPool>) -> Self {
        if data.is_empty() {
            Self(PlaneBufferRepr::Empty)
        } else {
            Self(PlaneBufferRepr::Shared(Arc::new(PooledPlaneInner {
                data,
                pool: Some(pool),
            })))
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        match &self.0 {
            PlaneBufferRepr::Empty => &[],
            PlaneBufferRepr::Shared(inner) => inner.data.as_slice(),
        }
    }
}

impl std::ops::Deref for PlaneBuffer {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for PlaneBuffer {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl std::fmt::Debug for PlaneBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.as_slice().iter().take(16))
            .finish()
    }
}

impl PartialEq for PlaneBuffer {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for PlaneBuffer {}

/// ゼロコピー GPU フレームのバックエンド非依存ハンドル。
/// 下位共有層 (`model.rs`) からドメイン層 (`render` / `ffmpeg`) への逆依存を避けるため
/// 純粋トレイトとして定義し、具象型は `render/d3d11/` で実装して `Any` 経由で取り出す。
pub trait GpuVideoFrameHandle: Send + Sync + std::fmt::Debug {
    fn as_any(&self) -> &dyn std::any::Any;
    fn is_10bit(&self) -> bool;
}

/// YUV420 の映像フレーム。
/// 8bit では 1 画素 1 バイト、9bit 超では little-endian の 1 画素 2 バイトで保持する。
/// 平面本体は `PlaneBuffer` で共有し、ゼロコピー時は `gpu_frame` のみ保持してシステム RAM 消費を 0 B にする。
#[derive(Debug, Clone)]
pub struct Yuv420Frame {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub sar_num: u32,
    pub sar_den: u32,
    pub frame_id: u64,
    pub plane_layout: Yuv420PlaneLayout,
    /// 9bit 超で上位詰め（P010LE など）なら true。planar 9〜16bit は通常 false で下位詰め。
    pub high_bit_upper_aligned: bool,
    pub y: PlaneBuffer,
    pub u: PlaneBuffer,
    pub v: PlaneBuffer,
    pub uv: PlaneBuffer,
    pub gpu_frame: Option<Arc<dyn GpuVideoFrameHandle>>,
}

impl PartialEq for Yuv420Frame {
    fn eq(&self, other: &Self) -> bool {
        let gpu_eq = match (&self.gpu_frame, &other.gpu_frame) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        self.width == other.width
            && self.height == other.height
            && self.bit_depth == other.bit_depth
            && self.sar_num == other.sar_num
            && self.sar_den == other.sar_den
            && self.frame_id == other.frame_id
            && self.plane_layout == other.plane_layout
            && self.high_bit_upper_aligned == other.high_bit_upper_aligned
            && self.y == other.y
            && self.u == other.u
            && self.v == other.v
            && self.uv == other.uv
            && gpu_eq
    }
}

impl Eq for Yuv420Frame {}

/// YUV420 の平面配置とビット深度から mpv の `video-params.pixelformat` 相当名を返す。
pub(crate) fn yuv420_pixel_format_name(
    plane_layout: Yuv420PlaneLayout,
    bit_depth: u8,
) -> &'static str {
    match (plane_layout, bit_depth) {
        (Yuv420PlaneLayout::SemiPlanar2, 8) => "nv12",
        (Yuv420PlaneLayout::SemiPlanar2, 10) => "p010le",
        (Yuv420PlaneLayout::Planar3, 9) => "yuv420p9le",
        (Yuv420PlaneLayout::Planar3, 10) => "yuv420p10le",
        (Yuv420PlaneLayout::Planar3, 12) => "yuv420p12le",
        (Yuv420PlaneLayout::Planar3, 14) => "yuv420p14le",
        (Yuv420PlaneLayout::Planar3, 16) => "yuv420p16le",
        _ => "yuv420p",
    }
}

impl Yuv420Frame {
    pub fn next_frame_id() -> u64 {
        NEXT_FRAME_ID.fetch_add(1, Ordering::Relaxed)
    }

    pub fn pixel_format_name(&self) -> &'static str {
        yuv420_pixel_format_name(self.plane_layout, self.bit_depth)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_planar(
        width: u32,
        height: u32,
        bit_depth: u8,
        sar_num: u32,
        sar_den: u32,
        high_bit_upper_aligned: bool,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
    ) -> Self {
        Self::new_planar_buffers(
            width,
            height,
            bit_depth,
            sar_num,
            sar_den,
            high_bit_upper_aligned,
            PlaneBuffer::from_vec(y),
            PlaneBuffer::from_vec(u),
            PlaneBuffer::from_vec(v),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_planar_buffers(
        width: u32,
        height: u32,
        bit_depth: u8,
        sar_num: u32,
        sar_den: u32,
        high_bit_upper_aligned: bool,
        y: PlaneBuffer,
        u: PlaneBuffer,
        v: PlaneBuffer,
    ) -> Self {
        Self {
            width,
            height,
            bit_depth,
            sar_num,
            sar_den,
            frame_id: Self::next_frame_id(),
            plane_layout: Yuv420PlaneLayout::Planar3,
            high_bit_upper_aligned,
            y,
            u,
            v,
            uv: PlaneBuffer::empty(),
            gpu_frame: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_semi_planar(
        width: u32,
        height: u32,
        bit_depth: u8,
        sar_num: u32,
        sar_den: u32,
        high_bit_upper_aligned: bool,
        y: Vec<u8>,
        uv: Vec<u8>,
    ) -> Self {
        Self::new_semi_planar_buffers(
            width,
            height,
            bit_depth,
            sar_num,
            sar_den,
            high_bit_upper_aligned,
            PlaneBuffer::from_vec(y),
            PlaneBuffer::from_vec(uv),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_semi_planar_buffers(
        width: u32,
        height: u32,
        bit_depth: u8,
        sar_num: u32,
        sar_den: u32,
        high_bit_upper_aligned: bool,
        y: PlaneBuffer,
        uv: PlaneBuffer,
    ) -> Self {
        Self {
            width,
            height,
            bit_depth,
            sar_num,
            sar_den,
            frame_id: Self::next_frame_id(),
            plane_layout: Yuv420PlaneLayout::SemiPlanar2,
            high_bit_upper_aligned,
            y,
            u: PlaneBuffer::empty(),
            v: PlaneBuffer::empty(),
            uv,
            gpu_frame: None,
        }
    }

    /// GPU ゼロコピーテクスチャ（NV12 / P010）を直接保持するフレームを構築する。
    #[allow(clippy::too_many_arguments)]
    pub fn new_gpu(
        width: u32,
        height: u32,
        bit_depth: u8,
        sar_num: u32,
        sar_den: u32,
        high_bit_upper_aligned: bool,
        gpu_frame: Arc<dyn GpuVideoFrameHandle>,
    ) -> Self {
        Self {
            width,
            height,
            bit_depth,
            sar_num,
            sar_den,
            frame_id: Self::next_frame_id(),
            plane_layout: Yuv420PlaneLayout::SemiPlanar2,
            high_bit_upper_aligned,
            y: PlaneBuffer::empty(),
            u: PlaneBuffer::empty(),
            v: PlaneBuffer::empty(),
            uv: PlaneBuffer::empty(),
            gpu_frame: Some(gpu_frame),
        }
    }

    pub fn is_gpu_zero_copy(&self) -> bool {
        self.gpu_frame.is_some()
    }

    pub fn display_aspect_ratio(&self) -> f64 {
        display_aspect_ratio(self.width, self.height, self.sar_num, self.sar_den)
    }

    pub fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }

    pub fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }

    pub fn validate(&self) -> Result<(), crate::error::YtbError> {
        if self.width == 0 || self.height == 0 {
            return Err(crate::error::YtbError::InvalidInput(
                "YUV420 フレームの幅と高さは 1 以上である必要があります".to_string(),
            ));
        }
        let width = usize::try_from(self.width).map_err(|_| {
            crate::error::YtbError::InvalidInput("幅が usize に収まりません".into())
        })?;
        let height = usize::try_from(self.height).map_err(|_| {
            crate::error::YtbError::InvalidInput("高さが usize に収まりません".into())
        })?;
        if !(8..=16).contains(&self.bit_depth) {
            return Err(crate::error::YtbError::InvalidInput(format!(
                "YUV420 bit depth が不正です: {}",
                self.bit_depth
            )));
        }
        let bytes_per_sample = usize::from(self.bytes_per_sample());
        let y_len = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(bytes_per_sample))
            .ok_or_else(|| {
                crate::error::YtbError::InvalidInput("YUV420 フレーム寸法が大きすぎます".into())
            })?;
        let c_len = usize::try_from(self.chroma_width())
            .ok()
            .and_then(|cw| {
                usize::try_from(self.chroma_height())
                    .ok()
                    .and_then(|ch| cw.checked_mul(ch))
            })
            .and_then(|pixels| pixels.checked_mul(bytes_per_sample))
            .ok_or_else(|| {
                crate::error::YtbError::InvalidInput("YUV420  chroma 寸法が大きすぎます".into())
            })?;
        if self.gpu_frame.is_some() {
            return Ok(());
        }
        let valid = match self.plane_layout {
            Yuv420PlaneLayout::Planar3 => {
                self.y.len() == y_len && self.u.len() == c_len && self.v.len() == c_len
            }
            Yuv420PlaneLayout::SemiPlanar2 => self.y.len() == y_len && self.uv.len() == c_len * 2,
        };
        if !valid {
            return Err(crate::error::YtbError::InvalidInput(format!(
                "YUV420 平面長が不正です: layout={:?}, y={}（期待 {y_len}）、u={}、v={}、uv={}（planar 期待 {c_len}）",
                self.plane_layout,
                self.y.len(),
                self.u.len(),
                self.v.len(),
                self.uv.len()
            )));
        }
        Ok(())
    }

    pub fn bytes_per_sample(&self) -> u8 {
        if self.bit_depth > 8 {
            2
        } else {
            1
        }
    }

    /// 16bit テクスチャ正規化値を符号深度の 0.0〜1.0 へ直す係数。
    /// 下位詰め 10/12bit planar だけ 1.0 より大きく、8bit と上位詰め P010LE は 1.0。
    pub fn sample_scale(&self) -> f32 {
        if self.bit_depth <= 8 || self.bit_depth >= 16 || self.high_bit_upper_aligned {
            return 1.0;
        }
        let max_code = (1_u32 << self.bit_depth) - 1;
        65535.0 / max_code as f32
    }

    /// 最大符号を 0.0〜1.0 の正規化値で返す。
    /// 下位詰め 9bit 超は符号深度に応じて拡大し、上位詰め P010LE は 16bit 正規化値を読む。
    pub fn max_normalized_sample(&self, plane: &[u8]) -> Option<f64> {
        if self.bit_depth <= 8 {
            return plane.iter().copied().max().map(|v| f64::from(v) / 255.0);
        }
        plane
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
            .max()
            .map(|v| (f64::from(v) / 65535.0 * f64::from(self.sample_scale())).min(1.0))
    }

    /// 4x4 ストライド標本化した Y 平面の最大符号を返す。
    pub fn max_normalized_luma_strided(&self) -> Option<f64> {
        if self.bit_depth <= 8 {
            let mut max_value = None::<u8>;
            for row in (0..self.height).step_by(4) {
                let row_start = (row * self.width) as usize;
                for x in (0..self.width).step_by(4) {
                    let value = *self.y.get(row_start + x as usize)?;
                    max_value = Some(max_value.map_or(value, |current| current.max(value)));
                }
            }
            return max_value.map(|value| f64::from(value) / 255.0);
        }
        let width = self.width as usize;
        let mut max_value = None::<u16>;
        for row in (0..self.height).step_by(4) {
            for x in (0..self.width).step_by(4) {
                let sample = (row as usize * width + x as usize) * 2;
                let bytes = self.y.get(sample..sample + 2)?;
                let value = u16::from_le_bytes([bytes[0], bytes[1]]);
                max_value = Some(max_value.map_or(value, |current| current.max(value)));
            }
        }
        max_value.map(|v| (f64::from(v) / 65535.0 * f64::from(self.sample_scale())).min(1.0))
    }

    pub fn plane_bytes(&self) -> usize {
        if self.gpu_frame.is_some() {
            return 0;
        }
        match self.plane_layout {
            Yuv420PlaneLayout::Planar3 => self.y.len() + self.u.len() + self.v.len(),
            Yuv420PlaneLayout::SemiPlanar2 => self.y.len() + self.uv.len(),
        }
    }
}

static NEXT_TIMED_FRAME_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// PTS を付けた YUV420 映像フレーム。
/// HDR ピーク実測値だけは clone 間で共有し、表示対象になった最初の 1 回だけ計算する。
#[derive(Debug, Clone)]
pub struct TimedYuv420Frame {
    frame_id: u64,
    transfer_epoch: u64,
    pub pts_seconds: f64,
    pub frame: Yuv420Frame,
    measured_peak_nits: Arc<Mutex<Option<Option<f64>>>>,
}

impl TimedYuv420Frame {
    pub fn new(pts_seconds: f64, frame: Yuv420Frame) -> Self {
        let frame_id = NEXT_TIMED_FRAME_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            frame_id,
            transfer_epoch: 0,
            pts_seconds,
            frame,
            measured_peak_nits: Arc::new(Mutex::new(None)),
        }
    }

    /// 非同期ピーク計測のフレーム識別子（clone 間で同一 ID を維持する）。
    pub fn frame_id(&self) -> u64 {
        self.frame_id
    }

    /// デコード時に確定した伝達特性エポックを設定する。
    pub fn with_transfer_epoch(mut self, transfer_epoch: u64) -> Self {
        self.transfer_epoch = transfer_epoch;
        self
    }

    /// このフレームが属する伝達特性エポックを返す。
    pub fn transfer_epoch(&self) -> u64 {
        self.transfer_epoch
    }

    pub fn with_measured_peak(pts_seconds: f64, frame: Yuv420Frame, peak_nits: f64) -> Self {
        let frame = Self::new(pts_seconds, frame);
        frame.set_measured_peak_nits(Some(peak_nits));
        frame
    }

    pub fn measured_peak_nits(&self) -> Option<f64> {
        let cache = *crate::sync::lock_or_recover(&self.measured_peak_nits);
        cache.flatten()
    }

    pub fn set_measured_peak_nits(&self, peak_nits: Option<f64>) {
        *crate::sync::lock_or_recover(&self.measured_peak_nits) = Some(peak_nits);
    }

    /// 未計算なら `compute` を 1 回だけ評価し、clone 間で共有されるキャッシュへ保存する。
    pub fn measured_peak_nits_or_compute(
        &self,
        compute: impl FnOnce() -> Option<f64>,
    ) -> Option<f64> {
        let mut cache = crate::sync::lock_or_recover(&self.measured_peak_nits);
        if cache.is_none() {
            *cache = Some(compute());
        }
        (*cache).flatten()
    }
}

impl PartialEq for TimedYuv420Frame {
    fn eq(&self, other: &Self) -> bool {
        self.pts_seconds == other.pts_seconds
            && self.frame == other.frame
            && self.measured_peak_nits() == other.measured_peak_nits()
    }
}

/// 無効または未定義の SAR を正方形画素へ正規化する。
pub fn normalized_sample_aspect_ratio(sar_num: u32, sar_den: u32) -> (u32, u32) {
    if sar_num == 0 || sar_den == 0 {
        (1, 1)
    } else {
        (sar_num, sar_den)
    }
}

/// 符号付き幅・高さと SAR から表示アスペクト比を求める。
pub fn display_aspect_ratio(width: u32, height: u32, sar_num: u32, sar_den: u32) -> f64 {
    let (sar_num, sar_den) = normalized_sample_aspect_ratio(sar_num, sar_den);
    if width == 0 || height == 0 {
        return 1.0;
    }
    (f64::from(width) * f64::from(sar_num)) / (f64::from(height) * f64::from(sar_den))
}

/// 映像ストリームの表示に必要な基本情報。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoParams {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub sar_num: u32,
    pub sar_den: u32,
}

impl VideoParams {
    pub fn frame_interval(&self) -> f64 {
        if self.fps.is_finite() && self.fps > 0.0 {
            1.0 / self.fps
        } else {
            1.0 / 30.0
        }
    }

    pub fn display_width(&self) -> f64 {
        let (sar_num, sar_den) = normalized_sample_aspect_ratio(self.sar_num, self.sar_den);
        f64::from(self.width) * f64::from(sar_num) / f64::from(sar_den)
    }

    pub fn display_height(&self) -> f64 {
        f64::from(self.height)
    }

    pub fn display_aspect_ratio(&self) -> f64 {
        display_aspect_ratio(self.width, self.height, self.sar_num, self.sar_den)
    }
}

/// RGBA8 の映像フレーム。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaFrame {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let offset = ((y * self.width + x) * 4) as usize;
        [
            self.pixels[offset],
            self.pixels[offset + 1],
            self.pixels[offset + 2],
            self.pixels[offset + 3],
        ]
    }
}
