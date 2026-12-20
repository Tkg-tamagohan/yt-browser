use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::ringbuf::SpscPcmRingBuffer;

/// 音量パーセントの上限（%）。UI スライダー・IPC・CLI・音声描画で共有する。
pub const MAX_VOLUME_PERCENT: f64 = 130.0;

/// FFmpeg へ渡す 1 入力の場所、HTTP ヘッダ、lavf オプション。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaInput {
    pub location: String,
    pub headers: BTreeMap<String, String>,
    pub lavf_options: BTreeMap<String, String>,
}

impl MediaInput {
    pub fn local(path: &Path) -> Self {
        Self {
            location: path.to_string_lossy().to_string(),
            headers: BTreeMap::new(),
            lavf_options: BTreeMap::new(),
        }
    }

    pub fn remote(
        location: String,
        headers: BTreeMap<String, String>,
        lavf_options: BTreeMap<String, String>,
    ) -> Self {
        Self {
            location,
            headers,
            lavf_options,
        }
    }

    pub fn is_remote(&self) -> bool {
        self.location.starts_with("http://") || self.location.starts_with("https://")
    }

    /// FFmpeg HTTP プロトコルの `headers` オプション形式を返す。
    /// 値そのものは認証情報を含み得るため、ログへ出さない。
    pub fn ffmpeg_headers_payload(&self) -> Option<String> {
        if self.headers.is_empty() {
            return None;
        }
        let mut payload = String::new();
        for (name, value) in &self.headers {
            if name.contains('\r')
                || name.contains('\n')
                || value.contains('\r')
                || value.contains('\n')
            {
                continue;
            }
            payload.push_str(name);
            payload.push_str(": ");
            payload.push_str(value);
            payload.push_str("\r\n");
        }
        if payload.is_empty() {
            return None;
        }
        Some(payload)
    }
}

/// yt-dlp が返した 1 ストリームの解決結果。
#[derive(Debug, Clone, PartialEq)]
pub struct StreamSource {
    pub url: String,
    pub format_id: String,
    pub protocol: String,
    pub extension: String,
    pub headers: BTreeMap<String, String>,
    pub codec: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
}

impl StreamSource {
    pub fn to_media_input(&self, lavf_options: &BTreeMap<String, String>) -> MediaInput {
        MediaInput::remote(self.url.clone(), self.headers.clone(), lavf_options.clone())
    }
}

/// yt-dlp が返した字幕トラック。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleStream {
    pub url: String,
    pub language: String,
    pub extension: String,
    pub automatic: bool,
    pub headers: BTreeMap<String, String>,
}

/// yt-dlp JSON を正規化した内部マニフェスト。
/// `resolution_args` には PO Token 等を含み得るため表示・ログ出力へ使わない。
#[derive(Debug, Clone, PartialEq)]
pub struct StreamManifest {
    pub original_url: String,
    pub title: String,
    pub duration_seconds: f64,
    pub is_live: bool,
    pub format_expression: String,
    pub selected_format_id: String,
    pub video: Option<StreamSource>,
    pub audio: Option<StreamSource>,
    pub subtitles: Vec<SubtitleStream>,
    pub expires_at_unix: Option<u64>,
    pub resolution_args: Vec<String>,
}

impl StreamManifest {
    pub fn has_media(&self) -> bool {
        self.video.is_some() || self.audio.is_some()
    }
}

/// mpv `--hwdec` から解釈したハードウェア decode 方針。
/// Phase 8 で保証するのは `*-copy` の CPU 読み戻しだけで、
/// ゼロコピー指定は別実験としてソフトウェア decode へ退避する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwDecodeMode {
    No,
    Auto,
    AutoCopy,
    AutoSafe,
    D3d11va,
    D3d11vaCopy,
    D3d12va,
    D3d12vaCopy,
    NvdecCopy,
    VulkanCopy,
    VaapiCopy,
    ZeroCopyExperimental,
}

impl HwDecodeMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "no" => Some(Self::No),
            "auto" => Some(Self::Auto),
            "auto-copy" | "auto-copy-safe" => Some(Self::AutoCopy),
            "auto-safe" => Some(Self::AutoSafe),
            "d3d11va" => Some(Self::D3d11va),
            "d3d11va-copy" | "dxva2-copy" => Some(Self::D3d11vaCopy),
            "d3d12va" => Some(Self::D3d12va),
            "d3d12va-copy" => Some(Self::D3d12vaCopy),
            "nvdec-copy" | "cuda-copy" => Some(Self::NvdecCopy),
            "vulkan-copy" => Some(Self::VulkanCopy),
            "vaapi-copy" => Some(Self::VaapiCopy),
            "vaapi" => Some(Self::VaapiCopy),
            "dxva2" | "nvdec" | "cuda" | "vulkan" | "zero-copy-experimental" => {
                Some(Self::ZeroCopyExperimental)
            }
            _ => None,
        }
    }

    pub fn as_mpv_name(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::Auto => "auto",
            Self::AutoCopy => "auto-copy",
            Self::AutoSafe => "auto-safe",
            Self::D3d11va => "d3d11va",
            Self::D3d11vaCopy => "d3d11va-copy",
            Self::D3d12va => "d3d12va",
            Self::D3d12vaCopy => "d3d12va-copy",
            Self::NvdecCopy => "nvdec-copy",
            Self::VulkanCopy => "vulkan-copy",
            Self::VaapiCopy => "vaapi-copy",
            Self::ZeroCopyExperimental => "zero-copy-experimental",
        }
    }

    /// Windows 窓モードで単一 `ID3D11Device` ゼロコピー経路を優先試行するモードか。
    pub fn prefers_d3d11_zero_copy(self) -> bool {
        matches!(self, Self::Auto | Self::AutoSafe | Self::D3d11va)
    }

    /// Windows 窓モードで D3D12VA → D3D11 クロス API ゼロコピー経路を試行するモードか。
    pub fn prefers_d3d12_zero_copy(self) -> bool {
        matches!(self, Self::D3d12va)
    }
}

/// ストリーム再生中のエラー発生段階。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamErrorStage {
    /// デマックス・入力読み取り・再接続段階のエラー。
    Demux,
    /// デコード・リサンプル・フレーム変換段階のエラー。
    Decode,
    /// GPU 描画・デバイス復旧段階のエラー。
    Render,
}

impl StreamErrorStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Demux => "demux",
            Self::Decode => "decode",
            Self::Render => "render",
        }
    }
}

/// 発生段階付きのストリーム再生エラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamFailure {
    pub stage: StreamErrorStage,
    pub message: String,
}

/// 再生窓下部コントロールバーへ表示する静的状態バッジ（アニメーションなし）。
/// 表示優先度は `Error > Reconnecting > Buffering > None`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackStatusBadge {
    #[default]
    None,
    Buffering,
    Reconnecting,
    Error,
}

impl PlaybackStatusBadge {
    /// 再生状態フラグから優先度順（`Error > Reconnecting > Buffering > None`）にバッジを決定する。
    pub fn resolve(has_error: bool, reconnecting: bool, buffering: bool) -> Self {
        if has_error {
            Self::Error
        } else if reconnecting {
            Self::Reconnecting
        } else if buffering {
            Self::Buffering
        } else {
            Self::None
        }
    }

    /// 静的バッジに表示する短い日本語ラベルを返す。
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Buffering => Some("バッファ中"),
            Self::Reconnecting => Some("再接続中"),
            Self::Error => Some("再生エラー"),
        }
    }

    /// 日本語グリフ非収録フォント（DejaVu Sans 等）で用いる短い英語ラベルを返す。
    pub fn fallback_label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Buffering => Some("Buffering"),
            Self::Reconnecting => Some("Reconnect"),
            Self::Error => Some("Error"),
        }
    }
}

type DemuxReconnectEdgeCallback = Arc<dyn Fn(bool) + Send + Sync>;

/// `demux` 再接続エピソードの活性状態を参照カウント付きで共有する軽量シグナル。
/// DASH の映像・音声 2 ストリームが同一インスタンスを共有し、
/// `0 -> 1` と `1 -> 0` の遷移時のみエッジ通知を送る。
pub struct DemuxReconnectSignal {
    active_episodes: AtomicUsize,
    on_edge: Option<DemuxReconnectEdgeCallback>,
}

impl std::fmt::Debug for DemuxReconnectSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DemuxReconnectSignal")
            .field(
                "active_episodes",
                &self.active_episodes.load(Ordering::Relaxed),
            )
            .field("has_on_edge", &self.on_edge.is_some())
            .finish()
    }
}

impl DemuxReconnectSignal {
    /// エッジ通知コールバック（任意）を受け取り、非活性状態（参照カウント 0）で生成する。
    pub fn new(on_edge: Option<Arc<dyn Fn(bool) + Send + Sync>>) -> Self {
        Self {
            active_episodes: AtomicUsize::new(0),
            on_edge,
        }
    }

    /// 1 本以上の `demux` ストリームが再接続エピソード実行中か返す。
    pub fn is_active(&self) -> bool {
        self.active_episodes.load(Ordering::Acquire) > 0
    }

    /// 再接続エピソード開始を宣言し、完了時に自動解除する RAII ガードを返す。
    /// `0 -> 1` 遷移時のみ `on_edge(true)` を発火する。
    pub fn enter_episode(&self) -> DemuxReconnectScope<'_> {
        if self.active_episodes.fetch_add(1, Ordering::AcqRel) == 0 {
            if let Some(on_edge) = &self.on_edge {
                on_edge(true);
            }
        }
        DemuxReconnectScope { signal: self }
    }
}

/// `DemuxReconnectSignal::enter_episode` が返す RAII ガード。
/// ドロップ時に参照カウントを減算し、`1 -> 0` 遷移時のみ `on_edge(false)` を発火する。
pub struct DemuxReconnectScope<'a> {
    signal: &'a DemuxReconnectSignal,
}

impl Drop for DemuxReconnectScope<'_> {
    fn drop(&mut self) {
        let prev = self.signal.active_episodes.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(
            prev > 0,
            "DemuxReconnectSignal 参照カウントがアンダーフローしました"
        );
        if prev == 1 {
            if let Some(on_edge) = &self.signal.on_edge {
                on_edge(false);
            }
        }
    }
}

/// PCM キューへの追加がキャンセルまたは形式不正で中断されたことを示す。
pub type StreamingPcmPushError = crate::ringbuf::SpscPcmWriteError;

/// 分離音声ストリーム decode 用の有界 PCM キュー。
/// 音声出力側が消費した分だけ decoder が先へ進めるようにする。
/// ロードごとに新規生成されるため世代番号は不要。
pub struct StreamingPcmBuffer {
    spec: AudioSpec,
    ring: SpscPcmRingBuffer,
    eof: AtomicBool,
    error: Mutex<Option<StreamFailure>>,
}

impl StreamingPcmBuffer {
    pub fn new(spec: AudioSpec, capacity_seconds: f64) -> Self {
        let capacity_frames = (f64::from(spec.sample_rate) * capacity_seconds.max(1.0)) as usize;
        let capacity_values = capacity_frames
            .saturating_mul(usize::from(spec.channels))
            .max(1);
        Self {
            spec,
            ring: SpscPcmRingBuffer::new(capacity_values, usize::from(spec.channels)),
            eof: AtomicBool::new(false),
            error: Mutex::new(None),
        }
    }

    pub fn spec(&self) -> AudioSpec {
        self.spec
    }

    /// PCM を追加する。キューが満杯の間は消費またはキャンセルを待つ。
    pub fn push_samples(
        &self,
        samples: &[f32],
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), StreamingPcmPushError> {
        if samples.is_empty() {
            return Ok(());
        }
        let channels = usize::from(self.spec.channels);
        if channels == 0 || !samples.len().is_multiple_of(channels) {
            return Err(crate::ringbuf::SpscPcmWriteError);
        }
        self.ring.push_samples(samples, should_cancel)
    }

    /// 最大 `max_frames` フレームを取り出し、`write` へインターリーブ順で渡す。
    /// 返り値は実際に取り出したフレーム数。
    pub fn pop_frames(&self, max_frames: usize, write: impl FnMut(usize, f32)) -> usize {
        let channels = usize::from(self.spec.channels);
        if channels == 0 || max_frames == 0 {
            return 0;
        }
        self.ring.pop_frames(max_frames, write)
    }

    /// 最大 `max_frames` フレームを連続バッファ `dst` の末尾へインターリーブ順で追記する。
    /// 事前確保と先頭圧縮で定常時のヒープ再確保を避け、返り値で追記フレーム数を返す。
    pub fn pop_frames_into(&self, max_frames: usize, dst: &mut Vec<f32>) -> usize {
        let channels = usize::from(self.spec.channels);
        if channels == 0 || max_frames == 0 {
            return 0;
        }
        self.ring.pop_frames(max_frames, |_, sample| {
            dst.push(sample);
        })
    }

    pub fn discard_frames(&self, max_frames: u64) -> u64 {
        let channels = usize::from(self.spec.channels);
        if channels == 0 {
            return 0;
        }
        self.ring.discard_frames(max_frames)
    }

    pub fn clear(&self) {
        self.ring.clear();
        self.eof.store(false, Ordering::Release);
        *crate::sync::lock_or_recover(&self.error) = None;
    }

    pub fn buffered_frames(&self) -> usize {
        self.ring.buffered_frames()
    }

    pub fn produced_frames(&self) -> u64 {
        self.ring.produced_frames()
    }

    pub fn consumed_frames(&self) -> u64 {
        self.ring.consumed_frames()
    }

    pub fn set_eof(&self) {
        self.eof.store(true, Ordering::Release);
        self.ring.wake_waiters();
    }

    pub fn is_eof(&self) -> bool {
        self.eof.load(Ordering::Acquire)
    }

    pub fn set_error(&self, error: String) -> bool {
        self.set_failure(StreamErrorStage::Demux, error)
    }

    pub fn set_decode_error(&self, error: String) -> bool {
        self.set_failure(StreamErrorStage::Decode, error)
    }

    /// 一次原因を保護するため先勝ちでエラーを格納し、初回格納時のみ `true` を返す。
    fn set_failure(&self, stage: StreamErrorStage, message: String) -> bool {
        let mut guard = crate::sync::lock_or_recover(&self.error);
        let stored = if guard.is_none() {
            *guard = Some(StreamFailure { stage, message });
            true
        } else {
            false
        };
        drop(guard);
        self.ring.wake_waiters();
        stored
    }

    pub fn failure(&self) -> Option<StreamFailure> {
        crate::sync::lock_or_recover(&self.error).clone()
    }

    pub fn error(&self) -> Option<String> {
        self.failure().map(|failure| failure.message)
    }

    pub fn close(&self) {
        self.ring.close();
    }

    pub fn wake_waiters(&self) {
        self.ring.wake_waiters();
    }
}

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

/// 出力先に合わせた PCM 音声の形式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioSpec {
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioSpec {
    pub fn null_default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
        }
    }
}

/// cpal 出力へ渡すサンプル形式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputSampleFormat {
    F32,
    I16,
    U16,
    I32,
}

/// インターリーブ済み f32 PCM の音声トラック。
#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrack {
    pub spec: AudioSpec,
    pub samples: Vec<f32>,
    pub duration: f64,
    pub title: String,
}

impl AudioTrack {
    pub fn frame_count(&self) -> u64 {
        if self.spec.channels == 0 {
            return 0;
        }
        (self.samples.len() / usize::from(self.spec.channels)) as u64
    }
}

/// 字幕トラックの選択状態（mpv の `sid` プロパティ相当）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SidSelection {
    Auto,
    No,
    Track(u64),
}

/// 窓オーバーレイ描画用の軽量字幕トラック情報。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OverlaySubTrack {
    pub id: u64,
    pub language: String,
    pub automatic: bool,
}

impl SidSelection {
    /// CLI 引数 `--sid=` の値を解釈する（`"no"` / `"auto"` / 正整数トラック ID）。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "no" => Some(Self::No),
            "auto" => Some(Self::Auto),
            _ => value
                .parse::<u64>()
                .ok()
                .filter(|&id| id > 0)
                .map(Self::Track),
        }
    }
}

/// 音声スレッドと IPC 制御が共有する再生制御状態。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackControl {
    pub paused: bool,
    pub volume: f64,
    pub muted: bool,
    pub stop: bool,
    pub speed: f64,
    /// 出力デバイス切替でストリームだけを再構築するための世代。
    /// 再生停止を意味しないため、音声 decode と AudioClock は継続する。
    pub output_epoch: u64,
}

impl PlaybackControl {
    pub fn new(paused: bool, volume: f64) -> Self {
        Self {
            paused,
            volume,
            muted: false,
            stop: false,
            speed: 1.0,
            output_epoch: 0,
        }
    }
}

/// 逆コマ送り用の復号済み映像フレームキャッシュ。
/// 枚数ではなく総バイト数で上限を管理し、超過時は最も古いフレームから捨てる。
pub struct FrameCache {
    frames: VecDeque<TimedYuv420Frame>,
    total_bytes: usize,
    capacity_bytes: usize,
}

impl FrameCache {
    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            total_bytes: 0,
            capacity_bytes,
        }
    }

    fn frame_bytes(frame: &Yuv420Frame) -> usize {
        frame.plane_bytes()
    }

    /// フレームを追加する。容量超過分は古い順に eviction する。
    /// 単体で容量を超えるフレームや GPU ゼロコピーフレーム（リング／デコーダ面を占有する）はキャッシュしない。
    pub fn push(&mut self, frame: TimedYuv420Frame) {
        if frame.frame.is_gpu_zero_copy() {
            return;
        }
        let bytes = Self::frame_bytes(&frame.frame);
        if bytes > self.capacity_bytes {
            return;
        }
        // GOP 遡及の再デコードで同じ pts のフレームが重複投入されると
        // 容量を無駄に消費して直近フレームの eviction を早めるため除外する。
        if self
            .frames
            .iter()
            .any(|existing| (existing.pts_seconds - frame.pts_seconds).abs() < 1e-6)
        {
            return;
        }
        while self.total_bytes + bytes > self.capacity_bytes {
            let Some(oldest) = self.frames.pop_front() else {
                break;
            };
            self.total_bytes -= Self::frame_bytes(&oldest.frame);
        }
        self.total_bytes += bytes;
        self.frames.push_back(frame);
    }

    /// 目標時刻以前で最も近いフレームを返す。
    /// `target + tolerance` までを許容し、pts が最大のものを選ぶ。
    pub fn lookup(&self, target: f64, tolerance: f64) -> Option<&TimedYuv420Frame> {
        let limit = target + tolerance;
        self.frames
            .iter()
            .filter(|frame| frame.pts_seconds <= limit)
            .max_by(|a, b| {
                a.pts_seconds
                    .partial_cmp(&b.pts_seconds)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    }

    pub fn capacity_bytes(&self) -> usize {
        self.capacity_bytes
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.frames.shrink_to(0);
        self.total_bytes = 0;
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

/// 音声マスタークロックに追いつくために選ばれた映像フレーム。
#[derive(Debug, Clone, PartialEq)]
pub struct DueFrameSelection {
    pub frame: TimedYuv420Frame,
    pub dropped_before_present: usize,
}

/// フレーム表示期限判定の許容幅（フレーム間隔の半分、下限 1ms）。
/// `select_due_frame` と `window_wake_schedule` で同一式を共有し、
/// 60fps 再生時に起床境界と消費境界がずれてフレームが落ちるのを防ぐ。
pub fn due_frame_tolerance(frame_interval: f64) -> f64 {
    (frame_interval * 0.5).max(0.001)
}

/// 表示期限を過ぎたフレームだけを取り出し、表示しない古いフレームを落とす。
/// まだ表示時刻に達していないフレームはキューへ残す。
/// 先頭フレームは `master_seconds + tolerance` で早出し受理する一方、
/// 古い先頭フレームを破棄して後続へ進めるのは後続フレームの PTS が実際に
/// `master_seconds` へ到達済みの場合に限定し、微小遅延で未来フレームを前倒し選択して
/// 不要なフレームドロップが発生するのを防ぐ。
pub fn select_due_frame(
    queue: &mut std::collections::VecDeque<TimedYuv420Frame>,
    master_seconds: f64,
    frame_interval: f64,
) -> Option<DueFrameSelection> {
    select_due_frame_with_drop_limit(queue, master_seconds, frame_interval, master_seconds)
}

/// 前進コマ送り向けに、`target_seconds ± tolerance` の範囲に目標フレームが
/// 到着済みの場合のみ最新候補まで進める。
/// まだ目標フレームがデコード済みキューへ届いていない場合はキューを消費せず `None` を返し、
/// 呼び出し側のシーク再整列へ委ねる。
pub fn select_forward_step_frame(
    queue: &mut std::collections::VecDeque<TimedYuv420Frame>,
    target_seconds: f64,
    frame_interval: f64,
) -> Option<DueFrameSelection> {
    let tolerance = due_frame_tolerance(frame_interval);
    let has_target_candidate = queue.iter().any(|frame| {
        frame.pts_seconds >= target_seconds - tolerance
            && frame.pts_seconds <= target_seconds + tolerance
    });
    if !has_target_candidate {
        return None;
    }
    select_due_frame_with_drop_limit(
        queue,
        target_seconds,
        frame_interval,
        target_seconds + tolerance,
    )
}

fn select_due_frame_with_drop_limit(
    queue: &mut std::collections::VecDeque<TimedYuv420Frame>,
    master_seconds: f64,
    frame_interval: f64,
    drop_limit_seconds: f64,
) -> Option<DueFrameSelection> {
    let tolerance = due_frame_tolerance(frame_interval);
    if queue
        .front()
        .is_none_or(|frame| frame.pts_seconds > master_seconds + tolerance)
    {
        return None;
    }
    let mut selected = queue.pop_front()?;
    let mut dropped = 0_usize;
    while let Some(next) = queue.front() {
        if next.pts_seconds > drop_limit_seconds {
            break;
        }
        let Some(frame) = queue.pop_front() else {
            break;
        };
        selected = frame;
        dropped += 1;
    }
    Some(DueFrameSelection {
        frame: selected,
        dropped_before_present: dropped,
    })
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

/// `YB_PERF_PLAYER_STAGES=1` 専用環境変数で隔離した無ロック・ステージ別計測（`BENCH-OPT-03`）。
///
/// 未設定時は `OnceLock<bool>` の 1 回参照で即リターンし、実行時コストをゼロに保つ。
/// 有効時は `AtomicU64` ヒストグラムのみで集計し、ミューテックスやホットパス確保を行わない。
pub mod perf_stages {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::OnceLock;
    use std::time::Instant;

    const BUCKET_COUNT: usize = 24;

    struct AtomicHistogram {
        count: AtomicU64,
        sum_us: AtomicU64,
        max_us: AtomicU64,
        buckets: [AtomicU64; BUCKET_COUNT],
    }

    impl AtomicHistogram {
        const fn new() -> Self {
            Self {
                count: AtomicU64::new(0),
                sum_us: AtomicU64::new(0),
                max_us: AtomicU64::new(0),
                buckets: [const { AtomicU64::new(0) }; BUCKET_COUNT],
            }
        }

        #[inline]
        fn record_us(&self, us: u64) {
            self.count.fetch_add(1, Ordering::Relaxed);
            self.sum_us.fetch_add(us, Ordering::Relaxed);
            self.max_us.fetch_max(us, Ordering::Relaxed);
            let idx = if us == 0 {
                0
            } else {
                ((64 - us.leading_zeros()) as usize).min(BUCKET_COUNT - 1)
            };
            self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        }

        fn snapshot_json(&self) -> serde_json::Value {
            let count = self.count.load(Ordering::Relaxed);
            let sum_us = self.sum_us.load(Ordering::Relaxed);
            let max_us = self.max_us.load(Ordering::Relaxed);
            let mean_us = if count > 0 {
                ((sum_us as f64 / count as f64) * 100.0).round() / 100.0
            } else {
                0.0
            };
            let p50_upper_us = self.percentile_upper_us(count, 0.50);
            let p95_upper_us = self.percentile_upper_us(count, 0.95);
            serde_json::json!({
                "count": count,
                "mean_us": mean_us,
                "p50_upper_us": p50_upper_us,
                "p95_upper_us": p95_upper_us,
                "max_us": max_us,
            })
        }

        fn percentile_upper_us(&self, total: u64, pct: f64) -> u64 {
            if total == 0 {
                return 0;
            }
            let target = ((total as f64) * pct).ceil().max(1.0) as u64;
            let mut acc = 0u64;
            for (idx, bucket) in self.buckets.iter().enumerate() {
                acc = acc.saturating_add(bucket.load(Ordering::Relaxed));
                if acc >= target {
                    return if idx == 0 {
                        0
                    } else {
                        1u64.checked_shl(idx as u32).unwrap_or(u64::MAX)
                    };
                }
            }
            self.max_us.load(Ordering::Relaxed)
        }
    }

    static ENABLED: OnceLock<bool> = OnceLock::new();
    static FLUSHED: AtomicBool = AtomicBool::new(false);

    static DECODE_RECEIVE: AtomicHistogram = AtomicHistogram::new();
    static DECODE_ZERO_COPY: AtomicHistogram = AtomicHistogram::new();
    static DECODE_CPU_COPY: AtomicHistogram = AtomicHistogram::new();
    static HDR_PEAK_SYNC: AtomicHistogram = AtomicHistogram::new();
    static HDR_PEAK_ASYNC: AtomicHistogram = AtomicHistogram::new();
    static OVERLAY_RASTER: AtomicHistogram = AtomicHistogram::new();
    static OVERLAY_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
    static PRESENT: AtomicHistogram = AtomicHistogram::new();

    /// `YB_PERF_PLAYER_STAGES=1` が有効かどうかを返す（初回のみ環境変数を参照）。
    #[inline]
    pub fn enabled() -> bool {
        *ENABLED.get_or_init(|| std::env::var_os("YB_PERF_PLAYER_STAGES").is_some_and(|v| v == "1"))
    }

    /// 有効時のみ計測開始 `Instant` を返す。
    #[inline]
    pub fn start() -> Option<Instant> {
        enabled().then(Instant::now)
    }

    #[inline]
    fn elapsed_us(started: Option<Instant>) -> Option<u64> {
        started.map(|t| t.elapsed().as_micros().min(u128::from(u64::MAX)) as u64)
    }

    #[inline]
    pub fn record_decode_receive(started: Option<Instant>) {
        if let Some(us) = elapsed_us(started) {
            DECODE_RECEIVE.record_us(us);
        }
    }

    #[inline]
    pub fn record_decode_convert(started: Option<Instant>, zero_copy: bool) {
        if let Some(us) = elapsed_us(started) {
            if zero_copy {
                DECODE_ZERO_COPY.record_us(us);
            } else {
                DECODE_CPU_COPY.record_us(us);
            }
        }
    }

    #[inline]
    pub fn record_hdr_peak_sync(started: Option<Instant>) {
        if let Some(us) = elapsed_us(started) {
            HDR_PEAK_SYNC.record_us(us);
        }
    }

    #[inline]
    pub fn record_hdr_peak_async(started: Option<Instant>) {
        if let Some(us) = elapsed_us(started) {
            HDR_PEAK_ASYNC.record_us(us);
        }
    }

    #[inline]
    pub fn record_overlay_cache_hit() {
        if enabled() {
            OVERLAY_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_overlay_raster(started: Option<Instant>) {
        if let Some(us) = elapsed_us(started) {
            OVERLAY_RASTER.record_us(us);
        }
    }

    #[inline]
    pub fn record_present(started: Option<Instant>) {
        if let Some(us) = elapsed_us(started) {
            PRESENT.record_us(us);
        }
    }

    /// 終了時にステージ別サマリ JSON を 1 回だけ出力する（未有効時は何もしない）。
    pub fn flush_summary_if_enabled() {
        if !enabled() || FLUSHED.swap(true, Ordering::AcqRel) {
            return;
        }
        let zc_count = DECODE_ZERO_COPY.count.load(Ordering::Relaxed);
        let cpu_count = DECODE_CPU_COPY.count.load(Ordering::Relaxed);
        let total_convert = zc_count.saturating_add(cpu_count);
        let zero_copy_ratio = if total_convert > 0 {
            ((zc_count as f64 / total_convert as f64) * 10000.0).round() / 10000.0
        } else {
            0.0
        };
        let payload = serde_json::json!({
            "event": "player_stages_summary",
            "pid": std::process::id(),
            "decode_receive": DECODE_RECEIVE.snapshot_json(),
            "decode_zero_copy": DECODE_ZERO_COPY.snapshot_json(),
            "decode_cpu_copy": DECODE_CPU_COPY.snapshot_json(),
            "zero_copy_ratio": zero_copy_ratio,
            "hdr_peak_sync": HDR_PEAK_SYNC.snapshot_json(),
            "hdr_peak_async": HDR_PEAK_ASYNC.snapshot_json(),
            "overlay_control_bar_raster": OVERLAY_RASTER.snapshot_json(),
            "overlay_control_bar_cache_hits": OVERLAY_CACHE_HITS.load(Ordering::Relaxed),
            "present": PRESENT.snapshot_json(),
        });
        if let Ok(line) = serde_json::to_string(&payload) {
            tracing::info!(target: "yb_perf_player_stages", "YB_PERF_PLAYER_STAGES {line}");
            append_player_stages_file(&line);
            eprintln!("YB_PERF_PLAYER_STAGES {line}");
        }
    }

    fn append_player_stages_file(line: &str) {
        use std::io::Write;
        let Some(path) = std::env::var_os("YB_PERF_PLAYER_STAGES_FILE").filter(|v| !v.is_empty())
        else {
            return;
        };
        let path = std::path::PathBuf::from(path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}

#[cfg(test)]
mod frame_cache_tests {
    use super::{FrameCache, TimedYuv420Frame, Yuv420Frame};

    fn frame(pts: f64, width: u32, height: u32) -> TimedYuv420Frame {
        let y_size = (width * height) as usize;
        let chroma = y_size / 4;
        TimedYuv420Frame::new(
            pts,
            Yuv420Frame::new_planar(
                width,
                height,
                8,
                1,
                1,
                false,
                vec![0; y_size],
                vec![0; chroma],
                vec![0; chroma],
            ),
        )
    }

    #[test]
    fn p4_cache_001_evicts_oldest_frames_within_byte_capacity() {
        // 64x48 yuv420p は 4608 バイト。2 枚分の容量へ 3 枚入れると最古が落ちる。
        let bytes = 4608;
        let mut cache = FrameCache::new(bytes * 2);
        cache.push(frame(0.0, 64, 48));
        cache.push(frame(0.1, 64, 48));
        cache.push(frame(0.2, 64, 48));
        assert_eq!(cache.len(), 2);
        assert!(cache.total_bytes() <= bytes * 2);
        assert!(
            cache.lookup(0.05, 0.01).is_none(),
            "最古フレームが eviction されていない"
        );
        assert!(cache.lookup(0.1, 0.01).is_some());
    }

    #[test]
    fn p4_cache_002_oversized_single_frame_is_never_cached() {
        let mut cache = FrameCache::new(1024);
        cache.push(frame(0.0, 64, 48));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn p4_cache_003_lookup_prefers_latest_frame_at_or_before_target() {
        let mut cache = FrameCache::new(1 << 20);
        cache.push(frame(0.0, 64, 48));
        cache.push(frame(0.1, 64, 48));
        cache.push(frame(0.2, 64, 48));
        let hit = cache
            .lookup(0.14, 0.05)
            .expect("0.1 のフレームに命中すること");
        assert!(
            (hit.pts_seconds - 0.1).abs() < 1e-9,
            "pts={}",
            hit.pts_seconds
        );
        assert!(
            cache
                .lookup(0.25, 0.05)
                .expect("0.2 のフレームに命中すること")
                .pts_seconds
                > 0.19
        );
        // target 以前で最も近いフレームを返すので、0.05 に対しては 0.0 が命中する。
        let hit = cache
            .lookup(0.05, 0.01)
            .expect("0.0 のフレームに命中すること");
        assert!((hit.pts_seconds - 0.0).abs() < 1e-9);
        assert!(
            cache.lookup(-0.5, 0.01).is_none(),
            "先頭より前では命中しないこと"
        );
    }

    #[test]
    fn p4_cache_004_clear_resets_byte_accounting() {
        let mut cache = FrameCache::new(1 << 20);
        cache.push(frame(0.0, 64, 48));
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn p4_cache_005_duplicate_pts_push_is_skipped() {
        let mut cache = FrameCache::new(1024 * 1024);
        let frame = TimedYuv420Frame::new(
            0.5,
            Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![0; 4], vec![0; 1], vec![0; 1]),
        );
        cache.push(frame.clone());
        cache.push(frame);
        assert_eq!(cache.len(), 1, "同一 pts の重複投入はスキップされるべき");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_zero_dimensions() {
        for (width, height) in [(0, 1), (1, 0), (0, 0)] {
            let frame =
                Yuv420Frame::new_planar(width, height, 8, 1, 1, false, vec![], vec![], vec![]);
            assert!(frame.validate().is_err());
        }
    }

    #[test]
    fn p9d_frame_001_clone_shares_plane_buffers_without_copying() {
        let frame =
            Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![1, 2, 3, 4], vec![5], vec![6]);
        let cloned = frame.clone();
        assert_eq!(frame.y.as_ptr(), cloned.y.as_ptr());
        assert_eq!(frame.u.as_ptr(), cloned.u.as_ptr());
        assert_eq!(frame.v.as_ptr(), cloned.v.as_ptr());
        assert_eq!(cloned.frame_id, frame.frame_id);
    }

    #[test]
    fn p9d_frame_002_timed_clone_shares_peak_measurement_cache() {
        let frame = TimedYuv420Frame::new(
            0.0,
            Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![0; 4], vec![0], vec![0]),
        );
        let cloned = frame.clone();
        frame.set_measured_peak_nits(Some(123.0));
        assert_eq!(cloned.measured_peak_nits(), Some(123.0));
    }

    #[test]
    fn p8_hw_011_zero_copy_experimental_value_roundtrips() {
        let mode = HwDecodeMode::parse("zero-copy-experimental").unwrap();
        assert_eq!(mode, HwDecodeMode::ZeroCopyExperimental);
        assert_eq!(mode.as_mpv_name(), "zero-copy-experimental");
    }

    #[test]
    fn p9_hw_001_auto_safe_value_roundtrips() {
        let mode = HwDecodeMode::parse("auto-safe").unwrap();
        assert_eq!(mode, HwDecodeMode::AutoSafe);
        assert_eq!(mode.as_mpv_name(), "auto-safe");
    }

    #[test]
    fn validate_rejects_huge_dimensions() {
        let frame = Yuv420Frame::new_planar(u32::MAX, 2, 8, 1, 1, false, vec![], vec![], vec![]);
        assert!(frame.validate().is_err());
    }

    #[test]
    fn p3_http_001_headers_are_encoded_as_ffmpeg_crlf_payload() {
        let headers = BTreeMap::from([
            ("User-Agent".to_string(), "UA".to_string()),
            ("X-Test".to_string(), "v".to_string()),
        ]);
        let input = MediaInput::remote(
            "https://example.invalid/media".to_string(),
            headers.clone(),
            BTreeMap::from([("timeout".to_string(), "5000000".to_string())]),
        );
        assert_eq!(
            input.ffmpeg_headers_payload().unwrap(),
            "User-Agent: UA\r\nX-Test: v\r\n"
        );
        assert_eq!(input.lavf_options["timeout"], "5000000");
    }

    #[test]
    fn p3_demux_001_streaming_pcm_buffer_applies_backpressure_accounting() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let buffer = StreamingPcmBuffer::new(spec, 1.0);
        let samples = vec![0.25_f32; 960];
        buffer.push_samples(&samples, || false).unwrap();
        assert_eq!(buffer.produced_frames(), 480);
        let mut written = Vec::new();
        assert_eq!(
            buffer.pop_frames(200, |_, sample| written.push(sample)),
            200
        );
        assert_eq!(written.len(), 400);
        assert_eq!(buffer.consumed_frames(), 200);
        assert_eq!(buffer.buffered_frames(), 280);
        buffer.clear();
        assert_eq!(buffer.produced_frames(), 0);
        assert_eq!(buffer.buffered_frames(), 0);
    }
    #[test]
    fn p3_http_003_crlf_header_entries_are_not_forwarded() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Bad".to_string(), "ok\r\nInjected: yes".to_string());
        headers.insert("X-Good".to_string(), "ok".to_string());
        let input = MediaInput {
            location: "https://example.test/media".to_string(),
            headers,
            lavf_options: BTreeMap::new(),
        };
        let payload = input.ffmpeg_headers_payload().unwrap();
        assert!(!payload.contains("Injected"));
        assert!(payload.contains("X-Good: ok"));
    }

    #[test]
    fn p9f_hwdec_001_vaapi_copy_names_round_trip() {
        assert_eq!(HwDecodeMode::parse("vaapi"), Some(HwDecodeMode::VaapiCopy));
        assert_eq!(
            HwDecodeMode::parse("vaapi-copy"),
            Some(HwDecodeMode::VaapiCopy)
        );
        assert_eq!(HwDecodeMode::VaapiCopy.as_mpv_name(), "vaapi-copy");
    }

    #[test]
    fn d3d12va_01_hwdec_names_round_trip_and_skip_d3d11_zero_copy() {
        assert_eq!(HwDecodeMode::parse("d3d12va"), Some(HwDecodeMode::D3d12va));
        assert_eq!(
            HwDecodeMode::parse("d3d12va-copy"),
            Some(HwDecodeMode::D3d12vaCopy)
        );
        assert_eq!(HwDecodeMode::D3d12va.as_mpv_name(), "d3d12va");
        assert_eq!(HwDecodeMode::D3d12vaCopy.as_mpv_name(), "d3d12va-copy");
        assert!(!HwDecodeMode::D3d12va.prefers_d3d11_zero_copy());
        assert!(!HwDecodeMode::D3d12vaCopy.prefers_d3d11_zero_copy());
        assert!(HwDecodeMode::D3d12va.prefers_d3d12_zero_copy());
        assert!(!HwDecodeMode::D3d12vaCopy.prefers_d3d12_zero_copy());
        assert!(!HwDecodeMode::AutoSafe.prefers_d3d12_zero_copy());
        assert!(HwDecodeMode::AutoSafe.prefers_d3d11_zero_copy());
        assert!(HwDecodeMode::D3d11va.prefers_d3d11_zero_copy());
    }

    #[test]
    fn v42_pace_001_select_due_frame_keeps_front_until_next_frame_reaches_master() {
        let make = |pts: f64| {
            TimedYuv420Frame::new(
                pts,
                Yuv420Frame::new_planar(
                    2,
                    2,
                    8,
                    1,
                    1,
                    false,
                    vec![0; 4],
                    vec![128; 1],
                    vec![128; 1],
                ),
            )
        };
        let interval = 1.0 / 60.0;
        // 先頭フレーム (8.5333s) が 8.7ms 遅れていても、後続フレーム (8.5500s) は
        // まだ master (8.5420s) より未来にあるため、先頭を破棄せずそのまま選択すること。
        let mut queue = std::collections::VecDeque::from([make(8.533333), make(8.550000)]);
        let selected = select_due_frame(&mut queue, 8.5420, interval).expect("front frame");
        assert!((selected.frame.pts_seconds - 8.533333).abs() < 1e-6);
        assert_eq!(selected.dropped_before_present, 0);
        assert_eq!(queue.len(), 1);
        assert!((queue.front().unwrap().pts_seconds - 8.550000).abs() < 1e-6);

        // 後続フレーム (8.5500s) が実際に master (8.5510s) へ到達済みのときは、
        // 古い先頭 (8.5333s) を 1 枚ドロップして 8.5500s を選択すること。
        let mut late_queue =
            std::collections::VecDeque::from([make(8.533333), make(8.550000), make(8.566667)]);
        let late = select_due_frame(&mut late_queue, 8.5510, interval).expect("catch-up frame");
        assert!((late.frame.pts_seconds - 8.550000).abs() < 1e-6);
        assert_eq!(late.dropped_before_present, 1);
        assert_eq!(late_queue.len(), 1);

        // 前進コマ送り (target=0.6, interval=0.1) は目標近傍が未到着ならキューを消費せず None を返し、
        // 目標フレーム到着済みなら現在フレーム (0.5) を飛び越えて 0.6 を返すこと。
        let mut incomplete = std::collections::VecDeque::from([make(0.4), make(0.5)]);
        assert!(select_forward_step_frame(&mut incomplete, 0.6, 0.1).is_none());
        assert_eq!(incomplete.len(), 2);
        incomplete.push_back(make(0.6));
        let stepped =
            select_forward_step_frame(&mut incomplete, 0.6, 0.1).expect("forward step target");
        assert!((stepped.frame.pts_seconds - 0.6).abs() < 1e-6);
    }

    #[test]
    fn i474_p1_01_streaming_pcm_buffer_preserves_first_failure_stage_and_message() {
        let buffer = StreamingPcmBuffer::new(
            AudioSpec {
                sample_rate: 48_000,
                channels: 2,
            },
            1.0,
        );
        assert!(buffer.failure().is_none());
        assert!(buffer.error().is_none());

        assert!(buffer.set_error("demux disconnected".to_string()));
        assert!(!buffer.set_decode_error("secondary decode error".to_string()));
        assert_eq!(
            buffer.failure(),
            Some(StreamFailure {
                stage: StreamErrorStage::Demux,
                message: "demux disconnected".to_string(),
            })
        );
        assert_eq!(buffer.error().as_deref(), Some("demux disconnected"));

        buffer.clear();
        assert!(buffer.failure().is_none());

        assert!(buffer.set_decode_error("primary decode error".to_string()));
        assert!(!buffer.set_error("secondary demux error".to_string()));
        assert_eq!(
            buffer.failure(),
            Some(StreamFailure {
                stage: StreamErrorStage::Decode,
                message: "primary decode error".to_string(),
            })
        );
        assert_eq!(StreamErrorStage::Demux.as_str(), "demux");
        assert_eq!(StreamErrorStage::Decode.as_str(), "decode");
    }
}
