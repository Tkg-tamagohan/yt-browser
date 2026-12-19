use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ffmpeg::format::context::Input;
use ffmpeg::media::Type;
use ffmpeg::Packet;
use ffmpeg_next as ffmpeg;

use crate::error::{
    is_permanent_http_client_error_message, is_permanent_http_ffmpeg_error,
    redact_manifest_error_text, YtbError,
};
use crate::model::{normalized_sample_aspect_ratio, MediaInput, StreamSource};

pub const DEFAULT_DEMUXER_MAX_BYTES: usize = 48 * 1024 * 1024;
pub const AUDIO_SUB_CAPACITY_MAX_BYTES: usize = 2 * 1024 * 1024;
const PACKET_ACCOUNTING_OVERHEAD: usize = 256;
const OVERFLOW_EXTRA_BYTES: usize = 4 * 1024 * 1024;
const AV_TIME_BASE_SECONDS: f64 = 1_000_000.0;
const RECONNECT_ATTEMPT_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(0),
    Duration::from_millis(250),
    Duration::from_millis(750),
];
const RECONNECT_BACKOFF_POLL_INTERVAL: Duration = Duration::from_millis(20);
const MAX_RECONNECT_EPISODES: u32 = 2;
const RECONNECT_PROGRESS_RESET_SECONDS: f64 = 2.0;
const RECONNECT_PROGRESS_RESET_PACKETS: u64 = 64;
const PREMATURE_EOF_MIN_DURATION_SECONDS: f64 = 5.0;
const PREMATURE_EOF_MARGIN_SECONDS: f64 = 3.0;
const PREMATURE_EOF_RECHECK_ADVANCE_SECONDS: f64 = 0.05;

fn is_premature_remote_eof(
    is_remote: bool,
    is_live: bool,
    duration_seconds: f64,
    latest_position: f64,
) -> bool {
    is_remote
        && !is_live
        && duration_seconds.is_finite()
        && duration_seconds > PREMATURE_EOF_MIN_DURATION_SECONDS
        && latest_position.is_finite()
        && latest_position < (duration_seconds - PREMATURE_EOF_MARGIN_SECONDS).max(0.0)
}

/// 分離音声ストリームの既定メモリ上限を算出する。
pub(crate) fn audio_stream_sub_capacity(forward_capacity_bytes: usize) -> usize {
    AUDIO_SUB_CAPACITY_MAX_BYTES
        .min((forward_capacity_bytes / 8).max(64 * 1024))
        .min((forward_capacity_bytes / 2).max(1))
        .max(1)
}

/// `load-manifest` の直接ストリームが HLS かどうかを判定する。
pub(crate) fn is_hls_stream_source(source: &StreamSource) -> bool {
    let proto = source.protocol.to_ascii_lowercase();
    if proto.contains("m3u8") || proto.contains("hls") {
        return true;
    }
    if source.extension.eq_ignore_ascii_case("m3u8") {
        return true;
    }
    let path_without_query = source.url.split(['?', '#']).next().unwrap_or(&source.url);
    path_without_query.to_ascii_lowercase().ends_with(".m3u8")
}

/// `load-manifest` および分離 DASH の直接 HTTP/HTTPS ストリーム向けに低遅延プローブ設定を補完する。
/// 利用者や起動引数から `lavf_options` で明示指定済みのキーは上書きしない。
pub(crate) fn apply_direct_manifest_probe_options(
    lavf_options: &mut BTreeMap<String, String>,
    source: &StreamSource,
    want_video: bool,
    want_audio: bool,
    is_live: bool,
) {
    let is_remote = source.url.starts_with("https://") || source.url.starts_with("http://");
    if !is_remote || is_hls_stream_source(source) {
        return;
    }
    lavf_options
        .entry("tcp_nodelay".to_string())
        .or_insert_with(|| "1".to_string());
    match (want_video, want_audio) {
        (false, true) => {
            lavf_options
                .entry("fpsprobesize".to_string())
                .or_insert_with(|| "0".to_string());
            lavf_options
                .entry("probesize".to_string())
                .or_insert_with(|| "131072".to_string());
            lavf_options
                .entry("analyzeduration".to_string())
                .or_insert_with(|| "200000".to_string());
        }
        (true, false) => {
            lavf_options
                .entry("fpsprobesize".to_string())
                .or_insert_with(|| "0".to_string());
            let probesize = if source.height.is_some_and(|h| h > 0 && h <= 1080) {
                "262144"
            } else {
                "1048576"
            };
            lavf_options
                .entry("probesize".to_string())
                .or_insert_with(|| probesize.to_string());
            lavf_options
                .entry("analyzeduration".to_string())
                .or_insert_with(|| "200000".to_string());
        }
        (true, true) => {
            // 複合ストリームは fps ヒントが有効な場合のみ fpsprobesize=0 を適用し、
            // 4K 複合や解像度不明・ライブ時のトラック検出漏れを防ぐ安全上限を維持する。
            if source.fps.is_some_and(|fps| fps.is_finite() && fps > 0.0) {
                lavf_options
                    .entry("fpsprobesize".to_string())
                    .or_insert_with(|| "0".to_string());
            }
            let has_known_height = source.height.is_some_and(|h| h > 0);
            let probesize = if source.height.is_some_and(|h| h > 0 && h <= 1080) {
                "524288"
            } else {
                "1048576"
            };
            let analyzeduration = if is_live || !has_known_height {
                "1000000"
            } else {
                "500000"
            };
            lavf_options
                .entry("probesize".to_string())
                .or_insert_with(|| probesize.to_string());
            lavf_options
                .entry("analyzeduration".to_string())
                .or_insert_with(|| analyzeduration.to_string());
        }
        (false, false) => {}
    }
}

fn is_remote_http_location(location: &str) -> bool {
    location
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || location
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

fn is_hls_location(location: &str) -> bool {
    let path_without_query = location.split(['?', '#']).next().unwrap_or(location);
    let bytes = path_without_query.as_bytes();
    bytes.len() >= 5 && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b".m3u8")
}

/// FFmpeg の入力オプションを構築する。
/// HTTP ヘッダは signed URL と cookie を保護するためログへ出さず、AVOption へだけ渡す。
pub fn ffmpeg_input_options(input: &MediaInput) -> ffmpeg::Dictionary<'_> {
    let mut options = ffmpeg::Dictionary::new();
    let is_remote = is_remote_http_location(&input.location);
    if is_remote {
        // 4K AV1/VP9 の avformat_find_stream_info 内部プローブによる一時メモリ膨張を抑える。
        if !input.lavf_options.iter().any(|(k, _)| k == "probesize") {
            options.set("probesize", "1048576");
        }
        if !input
            .lavf_options
            .iter()
            .any(|(k, _)| k == "analyzeduration")
        {
            options.set("analyzeduration", "1000000");
        }
        if !is_hls_location(&input.location) {
            // 非 HLS のリモート HTTP/HTTPS 入力へ有界なプロトコル層自動再接続を補完する。
            // `reconnect_streamed` と `reconnect_at_eof` は設定しない。
            for (key, value) in [
                ("reconnect", "1"),
                ("reconnect_on_network_error", "1"),
                ("reconnect_delay_max", "2"),
                ("reconnect_max_retries", "2"),
            ] {
                if !input.lavf_options.iter().any(|(k, _)| k == key) {
                    options.set(key, value);
                }
            }
        }
    }
    if let Some(headers) = input.ffmpeg_headers_payload() {
        options.set("headers", &headers);
    }
    for (name, value) in &input.lavf_options {
        options.set(name, value);
    }
    options
}

/// ローカルファイルまたは HTTP 入力をヘッダ付きで開く。
pub fn open_media_input(input: &MediaInput) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_dictionary(&path, options)?)
}

/// キャンセル可能な入力オープン。ネットワーク待ちの decode スレッド停止に使う。
pub fn open_media_input_with_cancel(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_interrupt_and_dictionary(
        &path,
        move || cancel.load(Ordering::Acquire),
        options,
    )?)
}

fn open_media_input_with_interrupts_ffmpeg(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
) -> Result<Input, ffmpeg::Error> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    ffmpeg::format::input_with_interrupt_and_dictionary(
        &path,
        move || cancel.load(Ordering::Acquire) || interrupt.load(Ordering::Acquire),
        options,
    )
}

fn open_media_input_with_interrupts(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
) -> Result<Input, YtbError> {
    open_media_input_with_interrupts_ffmpeg(input, cancel, interrupt).map_err(YtbError::from)
}

fn open_media_input_with_interrupts_and_abort(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_interrupt_and_dictionary(
        &path,
        move || {
            cancel.load(Ordering::Acquire)
                || interrupt.load(Ordering::Acquire)
                || aborted.load(Ordering::Acquire)
        },
        options,
    )?)
}

/// 入力を開き、最適な音声ストリームの index を返す。
pub fn open_audio_input(input: &MediaInput) -> Result<(Input, usize), YtbError> {
    let ictx = open_media_input(input)?;
    let stream_index = ictx
        .streams()
        .best(Type::Audio)
        .ok_or(ffmpeg::Error::StreamNotFound)?
        .index();
    Ok((ictx, stream_index))
}

/// 単一ファイルに音声ストリームと映像ストリームがあるかを返す。
pub fn probe_stream_types(path: &Path) -> Result<(bool, bool), YtbError> {
    probe_stream_types_input(&MediaInput::local(path))
}

/// 入力に音声ストリームと映像ストリームがあるかを返す。
pub fn probe_stream_types_input(input: &MediaInput) -> Result<(bool, bool), YtbError> {
    probe_stream_types_input_with_cancel(input, None)
}

/// キャンセル可能な入力オープンで音声ストリームと映像ストリームの有無を返す。
pub fn probe_stream_types_input_with_cancel(
    input: &MediaInput,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<(bool, bool), YtbError> {
    let ictx = match cancel {
        Some(cancel) => open_media_input_with_cancel(input, cancel)?,
        None => open_media_input(input)?,
    };
    let has_audio = ictx.streams().best(Type::Audio).is_some();
    let has_video = ictx.streams().best(Type::Video).is_some();
    Ok((has_audio, has_video))
}

/// demux 対象ストリームの静的情報。Input 所有権移転後も decoder 構築に使う。
pub struct DemuxStreamInfo {
    pub index: usize,
    pub time_base: ffmpeg::Rational,
    pub start_time: i64,
    pub duration: i64,
    pub avg_frame_rate: ffmpeg::Rational,
    pub frame_rate: ffmpeg::Rational,
    pub fps_hint: Option<f64>,
    pub parameters: ffmpeg::codec::Parameters,
    pub sample_aspect_ratio: (u32, u32),
}

impl DemuxStreamInfo {
    fn from_stream(stream: &ffmpeg::format::stream::Stream<'_>) -> Self {
        Self {
            index: stream.index(),
            time_base: stream.time_base(),
            start_time: stream.start_time(),
            duration: stream.duration(),
            avg_frame_rate: stream.avg_frame_rate(),
            frame_rate: stream.rate(),
            fps_hint: None,
            parameters: stream.parameters(),
            sample_aspect_ratio: {
                // SAFETY: `stream` は `ffmpeg-next` が借用保証する有効な `AVStream` 参照であり、
                // `as_ptr()` は非 null かつ初期化済み構造体を指す（読み取り専用フィールド参照のみ）。
                let stream_sar = unsafe { (*stream.as_ptr()).sample_aspect_ratio };
                let stream_sar = normalized_sample_aspect_ratio(
                    u32::try_from(stream_sar.num).unwrap_or(0),
                    u32::try_from(stream_sar.den).unwrap_or(0),
                );
                if stream_sar != (1, 1) {
                    stream_sar
                } else {
                    let parameters = stream.parameters();
                    // SAFETY: `parameters` は直前に取得した所有済みの有効な `AVCodecParameters` であり、
                    // `as_ptr()` は非 null かつ初期化済み構造体を指す（読み取り専用フィールド参照のみ）。
                    let codec_sar = unsafe { (*parameters.as_ptr()).sample_aspect_ratio };
                    normalized_sample_aspect_ratio(
                        u32::try_from(codec_sar.num).unwrap_or(0),
                        u32::try_from(codec_sar.den).unwrap_or(0),
                    )
                }
            },
        }
    }

    pub fn start_seconds(&self) -> f64 {
        timestamp_seconds(self.start_time, self.time_base)
    }
}

fn timestamp_seconds(timestamp: i64, time_base: ffmpeg::Rational) -> f64 {
    if timestamp == ffmpeg::ffi::AV_NOPTS_VALUE {
        0.0
    } else {
        timestamp as f64 * f64::from(time_base)
    }
}

/// ライブ配信で音声・映像・デマクサが共有する遅延確定 PTS アンカー。
/// プローブ時の `stream.start_time` ではなく、最初に到達した有効パケットの raw PTS と
/// 基準マスター位置（初回 0.0 秒、再接続・再同期時は現在の master_seconds）を原子的に紐付ける。
/// リーフロックとして扱い、内部ロック保持中に他のロックを取得しない。
pub struct LivePtsAnchor {
    state: Mutex<LivePtsAnchorState>,
}

struct LivePtsAnchorState {
    epoch: u64,
    last_jump_id: u64,
    base_master_seconds: f64,
    anchor_raw_pts: Option<f64>,
    last_master_seconds: f64,
}

impl LivePtsAnchor {
    pub fn new(initial_master_seconds: f64) -> Self {
        let base = if initial_master_seconds.is_finite() && initial_master_seconds > 0.0 {
            initial_master_seconds
        } else {
            0.0
        };
        Self {
            state: Mutex::new(LivePtsAnchorState {
                epoch: 0,
                last_jump_id: 0,
                base_master_seconds: base,
                anchor_raw_pts: None,
                last_master_seconds: base,
            }),
        }
    }

    pub fn update_master_seconds(&self, master_seconds: f64) {
        if !master_seconds.is_finite() || master_seconds < 0.0 {
            return;
        }
        let mut state = self.state.lock().expect("live pts anchor poisoned");
        state.last_master_seconds = master_seconds;
    }

    pub fn master_seconds(&self) -> f64 {
        self.state
            .lock()
            .expect("live pts anchor poisoned")
            .last_master_seconds
    }

    pub fn epoch(&self) -> u64 {
        self.state.lock().expect("live pts anchor poisoned").epoch
    }

    /// raw PTS（秒）を現在のエポックで正規化し、`Some((epoch, normalized_seconds))` を返す。
    /// アンカー未確定であれば、このパケットの raw PTS を初回アンカーとして原子的に確定する。
    /// 非有限値（NaN / Inf）はアンカーを汚染しないよう `None` を返して拒否する。
    pub fn normalize(&self, raw_pts_seconds: f64) -> Option<(u64, f64)> {
        if !raw_pts_seconds.is_finite() {
            return None;
        }
        let mut state = self.state.lock().expect("live pts anchor poisoned");
        let anchor = *state.anchor_raw_pts.get_or_insert(raw_pts_seconds);
        let normalized = state.base_master_seconds + (raw_pts_seconds - anchor);
        Some((state.epoch, normalized))
    }

    /// 再接続時など、次に到達する有効パケットの raw PTS を基準マスター位置へ再紐付けするため
    /// エポックを進めてアンカーを未確定へ戻す。
    pub fn begin_resync(&self, target_master_seconds: Option<f64>) -> u64 {
        let mut state = self.state.lock().expect("live pts anchor poisoned");
        state.epoch = state.epoch.saturating_add(1);
        state.base_master_seconds = target_master_seconds
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(state.last_master_seconds);
        state.anchor_raw_pts = None;
        state.epoch
    }

    /// 明示的なライブエッジ復帰時に同一 `jump_id` につき 1 回だけ冪等にエポックを進め、
    /// 次パケットの raw PTS を `target_master_seconds` 基準へ再紐付けする。
    /// 同一 `jump_id` が既に適用済み、または `jump_id == 0` の場合は `(現在エポック, false)` を返す。
    pub fn begin_resync_for_jump(
        &self,
        jump_id: u64,
        target_master_seconds: Option<f64>,
    ) -> (u64, bool) {
        let mut state = self.state.lock().expect("live pts anchor poisoned");
        if jump_id == 0 || state.last_jump_id == jump_id {
            return (state.epoch, false);
        }
        state.last_jump_id = jump_id;
        state.epoch = state.epoch.saturating_add(1);
        state.base_master_seconds = target_master_seconds
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(state.last_master_seconds);
        state.last_master_seconds = state.base_master_seconds;
        state.anchor_raw_pts = None;
        (state.epoch, true)
    }

    /// 期待するエポックと一致している場合にのみ、現在の `last_master_seconds` を基準に
    /// 指定された `raw_pts_seconds` へ再アンカーし、`Some((new_epoch, normalized_seconds, resynced))` を返す。
    /// 既に別スレッドでエポックが進んでいた場合は、新エポックで正規化した結果を `resynced = false` で返す。
    /// 非有限値（NaN / Inf）は `None` を返して拒否する。
    pub fn resync_if_epoch(
        &self,
        expected_epoch: u64,
        raw_pts_seconds: f64,
    ) -> Option<(u64, f64, bool)> {
        if !raw_pts_seconds.is_finite() {
            return None;
        }
        let mut state = self.state.lock().expect("live pts anchor poisoned");
        if state.epoch == expected_epoch {
            state.epoch = state.epoch.saturating_add(1);
            state.base_master_seconds = state.last_master_seconds;
            state.anchor_raw_pts = Some(raw_pts_seconds);
            Some((state.epoch, state.base_master_seconds, true))
        } else {
            let anchor = *state.anchor_raw_pts.get_or_insert(raw_pts_seconds);
            let normalized = state.base_master_seconds + (raw_pts_seconds - anchor);
            Some((state.epoch, normalized, false))
        }
    }
}

/// demuxer のライブ配信向け設定。
#[derive(Clone, Default)]
pub(crate) struct DemuxLiveConfig {
    pub(crate) is_live: bool,
    pub(crate) live_pts_anchor: Option<Arc<LivePtsAnchor>>,
}

/// seek 後の decoder flush や EOF を decoder worker へ届ける ordered event。
pub enum DemuxEvent {
    Packet(Packet),
    Seek {
        target_seconds: f64,
        generation: u64,
        cache_leading_frames: bool,
    },
    Reconnect {
        discard_before_seconds: Option<f64>,
    },
    LiveJump {
        generation: u64,
        jump_id: u64,
        target_master_seconds: f64,
    },
    Eof,
    Error(String),
}

pub(crate) struct SharedPacketMemory {
    state: Mutex<(usize, usize)>,
    available: Condvar,
}

impl SharedPacketMemory {
    pub(crate) fn new(capacity_bytes: usize) -> Self {
        Self {
            state: Mutex::new((0, capacity_bytes.max(1))),
            available: Condvar::new(),
        }
    }

    fn acquire(
        &self,
        bytes: usize,
        cancel: &AtomicBool,
        interrupt: &AtomicBool,
        overflow_capacity: Option<usize>,
        allow_if_stream_empty: bool,
    ) -> bool {
        let mut guard = self.state.lock().expect("packet memory poisoned");
        loop {
            if cancel.load(Ordering::Acquire) || interrupt.load(Ordering::Acquire) {
                return false;
            }
            let (used, capacity) = *guard;
            let effective_capacity = overflow_capacity.unwrap_or(capacity).max(capacity);
            if used + bytes <= effective_capacity
                || (used == 0 && bytes > effective_capacity)
                || allow_if_stream_empty
            {
                *guard = (used + bytes, capacity);
                return true;
            }
            guard = self.available.wait(guard).expect("packet memory poisoned");
        }
    }

    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        {
            let mut guard = self.state.lock().expect("packet memory poisoned");
            guard.0 = guard.0.saturating_sub(bytes);
        }
        self.available.notify_all();
    }

    pub(crate) fn wake(&self) {
        // cancel/interrupt 更新と Condvar 待機突入の間の Lost-Wakeup を防ぐ Mutex バリア。
        let _guard = self.state.lock().expect("packet memory poisoned");
        drop(_guard);
        self.available.notify_all();
    }
}

struct PacketQueueInner {
    events: VecDeque<(DemuxEvent, usize)>,
    used_bytes: usize,
    closed: bool,
    #[cfg(test)]
    stream_budget_waiters: usize,
}

/// 1 ストリーム分の ordered packet queue。制御 event は bytes 上限の対象外。
pub struct DemuxPacketStream {
    inner: Mutex<PacketQueueInner>,
    memory: Arc<SharedPacketMemory>,
    stream_capacity_bytes: Option<usize>,
    woke: Condvar,
    space_available: Condvar,
    #[cfg(test)]
    budget_wait_entered: Condvar,
}

impl DemuxPacketStream {
    fn new(memory: Arc<SharedPacketMemory>, stream_capacity_bytes: Option<usize>) -> Self {
        Self {
            inner: Mutex::new(PacketQueueInner {
                events: VecDeque::new(),
                used_bytes: 0,
                closed: false,
                #[cfg(test)]
                stream_budget_waiters: 0,
            }),
            memory,
            stream_capacity_bytes: stream_capacity_bytes.map(|limit| limit.max(1)),
            woke: Condvar::new(),
            space_available: Condvar::new(),
            #[cfg(test)]
            budget_wait_entered: Condvar::new(),
        }
    }

    fn wait_stream_budget(
        &self,
        bytes: usize,
        cancel: &AtomicBool,
        interrupt: &AtomicBool,
        ignore_stream_limit: bool,
    ) -> bool {
        let Some(limit) = self.stream_capacity_bytes else {
            return true;
        };
        if ignore_stream_limit {
            return true;
        }
        let mut inner = self.inner.lock().expect("packet queue poisoned");
        #[cfg(test)]
        let mut counted_waiter = false;
        let allowed = loop {
            if inner.closed || cancel.load(Ordering::Acquire) || interrupt.load(Ordering::Acquire) {
                break false;
            }
            if inner.used_bytes + bytes <= limit || (inner.used_bytes == 0 && bytes > limit) {
                break true;
            }
            #[cfg(test)]
            if !counted_waiter {
                inner.stream_budget_waiters += 1;
                counted_waiter = true;
                self.budget_wait_entered.notify_all();
            }
            inner = self
                .space_available
                .wait(inner)
                .expect("packet queue poisoned");
        };
        #[cfg(test)]
        if counted_waiter {
            inner.stream_budget_waiters = inner.stream_budget_waiters.saturating_sub(1);
            self.budget_wait_entered.notify_all();
        }
        allowed
    }

    #[cfg(test)]
    fn wait_until_stream_budget_blocked(
        &self,
        expected: usize,
        aborted: &AtomicBool,
        timeout: Duration,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut inner = self.inner.lock().expect("packet queue poisoned");
        while inner.stream_budget_waiters < expected {
            if inner.closed || aborted.load(Ordering::Acquire) {
                return false;
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            let wait_for = remaining.min(Duration::from_millis(50));
            let (next_guard, _) = self
                .budget_wait_entered
                .wait_timeout(inner, wait_for)
                .expect("packet queue poisoned");
            inner = next_guard;
        }
        true
    }

    #[cfg(test)]
    fn notify_budget_wait_observer(&self) {
        let _guard = self.inner.lock().expect("packet queue poisoned");
        self.budget_wait_entered.notify_all();
    }

    fn push_packet(
        &self,
        packet: Packet,
        cancel: &AtomicBool,
        interrupt: &AtomicBool,
        overflow_capacity: Option<usize>,
    ) -> bool {
        let bytes = packet.size().saturating_add(PACKET_ACCOUNTING_OVERHEAD);
        if !self.wait_stream_budget(bytes, cancel, interrupt, overflow_capacity.is_some()) {
            return false;
        }
        let stream_empty = {
            let inner = self.inner.lock().expect("packet queue poisoned");
            inner.used_bytes == 0
        };
        if !self
            .memory
            .acquire(bytes, cancel, interrupt, overflow_capacity, stream_empty)
        {
            return false;
        }
        let mut inner = self.inner.lock().expect("packet queue poisoned");
        if inner.closed {
            drop(inner);
            self.memory.release(bytes);
            return false;
        }
        inner.used_bytes = inner.used_bytes.saturating_add(bytes);
        inner.events.push_back((DemuxEvent::Packet(packet), bytes));
        drop(inner);
        self.woke.notify_one();
        true
    }

    fn push_control(&self, event: DemuxEvent) {
        let mut inner = self.inner.lock().expect("packet queue poisoned");
        if inner.closed {
            return;
        }
        inner.events.push_back((event, 0));
        drop(inner);
        self.woke.notify_one();
    }

    fn clear(&self) {
        let mut released = 0;
        {
            let mut inner = self.inner.lock().expect("packet queue poisoned");
            for (_, bytes) in inner.events.drain(..) {
                released += bytes;
            }
            inner.used_bytes = 0;
            if inner.events.capacity() > 64 {
                inner.events.shrink_to(64);
            }
        }
        self.memory.release(released);
        self.space_available.notify_all();
    }

    fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .expect("packet queue poisoned")
            .events
            .is_empty()
    }

    pub fn pop(&self) -> Option<DemuxEvent> {
        let mut inner = self.inner.lock().expect("packet queue poisoned");
        loop {
            if let Some((event, bytes)) = inner.events.pop_front() {
                inner.used_bytes = inner.used_bytes.saturating_sub(bytes);
                drop(inner);
                self.memory.release(bytes);
                if bytes > 0 {
                    self.space_available.notify_all();
                }
                return Some(event);
            }
            if inner.closed {
                return None;
            }
            inner = self.woke.wait(inner).expect("packet queue poisoned");
        }
    }

    /// デコード失敗ラッチ後に制御イベント（またはクローズ・キャンセル）だけを待機する。
    /// 先頭が `DemuxEvent::Packet` の間は pop せずメモリ予算を保持することで、
    /// 一時停止中などのバックプレッシャ喪失による無制限 HTTP ダウンロードと CPU 空転を防ぐ。
    pub fn pop_control_or_wait(&self, cancel: &AtomicBool) -> Option<DemuxEvent> {
        let mut inner = self.inner.lock().expect("packet queue poisoned");
        loop {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            if let Some((front, _)) = inner.events.front() {
                if !matches!(front, DemuxEvent::Packet(_)) {
                    let (event, bytes) = inner.events.pop_front().expect("front checked");
                    inner.used_bytes = inner.used_bytes.saturating_sub(bytes);
                    drop(inner);
                    self.memory.release(bytes);
                    if bytes > 0 {
                        self.space_available.notify_all();
                    }
                    return Some(event);
                }
            }
            if inner.closed {
                return None;
            }
            inner = self.woke.wait(inner).expect("packet queue poisoned");
        }
    }

    pub(crate) fn close(&self) {
        let released = {
            let mut inner = self.inner.lock().expect("packet queue poisoned");
            inner.closed = true;
            inner.used_bytes = 0;
            let total = inner
                .events
                .drain(..)
                .map(|(_, bytes)| bytes)
                .sum::<usize>();
            inner.events.shrink_to(0);
            total
        };
        self.memory.release(released);
        self.woke.notify_all();
        self.space_available.notify_all();
        #[cfg(test)]
        self.budget_wait_entered.notify_all();
    }

    fn wake(&self) {
        // cancel/interrupt 更新と Condvar 待機突入の間の Lost-Wakeup を防ぐ Mutex バリア。
        let _inner = self.inner.lock().expect("packet queue poisoned");
        drop(_inner);
        self.woke.notify_all();
        self.space_available.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(capacity_bytes: usize) -> Arc<Self> {
        Arc::new(Self::new(
            Arc::new(SharedPacketMemory::new(capacity_bytes)),
            None,
        ))
    }

    #[cfg(test)]
    pub(crate) fn push_packet_for_test(&self, packet: Packet) {
        let cancel = AtomicBool::new(false);
        let interrupt = AtomicBool::new(false);
        assert!(
            self.push_packet(packet, &cancel, &interrupt, None),
            "test packet push must succeed"
        );
    }

    #[cfg(test)]
    pub(crate) fn push_control_for_test(&self, event: DemuxEvent) {
        self.push_control(event);
    }

    #[cfg(test)]
    pub(crate) fn queued_events_len_for_test(&self) -> usize {
        self.inner
            .lock()
            .expect("packet queue poisoned")
            .events
            .len()
    }
}

#[cfg(test)]
pub(crate) fn ffmpeg_executable_for_test() -> PathBuf {
    tests::ffmpeg_executable()
}

const LIVE_JUMP_TIMEOUT: Duration = Duration::from_secs(5);

/// split DASH 等で複数 demuxer のライブ復帰を原子的（2 相コミット）に揃えるための準備済みハンドル。
/// `commit()` を呼ばずに破棄した場合は自動ロールバックされ、既存入力・世代・パケットキューは変更されない。
pub struct PreparedLiveJump {
    aborted: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    memory: Arc<SharedPacketMemory>,
    streams: Vec<Arc<DemuxPacketStream>>,
    commit_tx: Option<mpsc::Sender<bool>>,
    commit_ack_rx: mpsc::Receiver<Result<u64, String>>,
}

impl PreparedLiveJump {
    fn wake_waiters(&self) {
        self.memory.wake();
        for stream in &self.streams {
            stream.wake();
        }
    }

    pub fn commit(mut self) -> Result<u64, YtbError> {
        let Some(tx) = self.commit_tx.take() else {
            return Err(YtbError::InvalidInput(
                "ライブ復帰は既に確定済みです".into(),
            ));
        };
        if tx.send(true).is_err() {
            return Err(YtbError::InvalidInput("demuxer が停止しました".into()));
        }
        match self.commit_ack_rx.recv_timeout(LIVE_JUMP_TIMEOUT) {
            Ok(Ok(generation)) => Ok(generation),
            Ok(Err(error)) => Err(YtbError::InvalidInput(error)),
            Err(_) => {
                self.aborted.store(true, Ordering::Release);
                self.interrupt.store(true, Ordering::Release);
                self.wake_waiters();
                Err(YtbError::InvalidInput(
                    "demuxer ライブ復帰の確定がタイムアウトしました".into(),
                ))
            }
        }
    }

    pub fn rollback(mut self) {
        self.aborted.store(true, Ordering::Release);
        if let Some(tx) = self.commit_tx.take() {
            let _ = tx.send(false);
        }
        self.wake_waiters();
    }
}

impl Drop for PreparedLiveJump {
    fn drop(&mut self) {
        if let Some(tx) = self.commit_tx.take() {
            self.aborted.store(true, Ordering::Release);
            let _ = tx.send(false);
            self.wake_waiters();
        }
    }
}

struct LiveJumpTwoPhase {
    commit_rx: mpsc::Receiver<bool>,
    commit_ack: mpsc::Sender<Result<u64, String>>,
}

enum DemuxControl {
    Seek {
        target_seconds: f64,
        generation: u64,
        cache_leading_frames: bool,
        ack: mpsc::Sender<Result<(), String>>,
    },
    JumpToLive {
        jump_id: u64,
        target_master_seconds: f64,
        aborted: Arc<AtomicBool>,
        ack: mpsc::Sender<Result<u64, String>>,
        two_phase: Option<LiveJumpTwoPhase>,
    },
    Stop,
}

/// 映像・音声それぞれのストリーム単位パケット容量上限（`None` は個別上限なし）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StreamCapacityLimits {
    pub(crate) video: Option<usize>,
    pub(crate) audio: Option<usize>,
}

/// 開いた入力、選択ストリーム、常駐 demuxer をまとめたオープン結果。
pub struct OpenedDemuxer {
    pub demuxer: Arc<SharedPacketDemuxer>,
    pub video: Option<DemuxStreamInfo>,
    pub audio: Option<DemuxStreamInfo>,
    pub duration_seconds: f64,
}

#[cfg(test)]
type AfterReopenForReconnectHook = Arc<dyn Fn(&DemuxThreadState) + Send + Sync>;

struct DemuxThreadState {
    input: MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    pending_controls: Arc<AtomicUsize>,
    generation: Arc<AtomicU64>,
    video_stream: Option<(usize, Arc<DemuxPacketStream>)>,
    audio_stream: Option<(usize, Arc<DemuxPacketStream>)>,
    origin_seconds: f64,
    duration_seconds: f64,
    is_live: bool,
    forward_capacity_bytes: usize,
    video_time_base: Option<ffmpeg::Rational>,
    audio_time_base: Option<ffmpeg::Rational>,
    last_seek_target_seconds: Mutex<f64>,
    stream_positions: Mutex<(Option<f64>, Option<f64>)>,
    #[cfg(test)]
    after_reopen_for_reconnect_hook: Option<AfterReopenForReconnectHook>,
}

/// 単一 Input 接続を維持し、映像・音声 packet queue へ振り分ける常駐 demuxer。
pub struct SharedPacketDemuxer {
    control_tx: mpsc::Sender<DemuxControl>,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    pending_controls: Arc<AtomicUsize>,
    generation: Arc<AtomicU64>,
    origin_seconds: f64,
    live_pts_anchor: Option<Arc<LivePtsAnchor>>,
    memory: Arc<SharedPacketMemory>,
    video_queue: Option<Arc<DemuxPacketStream>>,
    audio_queue: Option<Arc<DemuxPacketStream>>,
    streams: Vec<Arc<DemuxPacketStream>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl SharedPacketDemuxer {
    pub fn open(
        input: MediaInput,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
    ) -> Result<OpenedDemuxer, YtbError> {
        Self::open_with_selection(input, external_cancel, forward_capacity_bytes, true, true)
    }

    /// 必要なストリームだけを購読する入力オープン。片側 decoder だけを使う
    /// 経路で未消費キューへ packet を蓄積しないようにする。
    pub fn open_with_selection(
        input: MediaInput,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
        want_video: bool,
        want_audio: bool,
    ) -> Result<OpenedDemuxer, YtbError> {
        Self::open_with_selection_and_live(
            input,
            external_cancel,
            forward_capacity_bytes,
            want_video,
            want_audio,
            DemuxLiveConfig::default(),
        )
    }

    pub(crate) fn open_with_selection_and_live(
        input: MediaInput,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
        want_video: bool,
        want_audio: bool,
        live: DemuxLiveConfig,
    ) -> Result<OpenedDemuxer, YtbError> {
        let memory = Arc::new(SharedPacketMemory::new(forward_capacity_bytes));
        let audio_limit =
            (!want_video && want_audio).then(|| audio_stream_sub_capacity(forward_capacity_bytes));
        Self::open_with_selection_and_memory(
            input,
            external_cancel,
            forward_capacity_bytes,
            memory,
            want_video,
            want_audio,
            StreamCapacityLimits {
                video: None,
                audio: audio_limit,
            },
            live,
        )
    }

    /// 共有 `SharedPacketMemory` と任意ストリーム単位上限を指定して入力を開く。
    /// DASH の分離映像・音声ストリーム間で単一パケット予算を共有するために使う。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_with_selection_and_memory(
        input: MediaInput,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
        memory: Arc<SharedPacketMemory>,
        want_video: bool,
        want_audio: bool,
        stream_capacities: StreamCapacityLimits,
        live: DemuxLiveConfig,
    ) -> Result<OpenedDemuxer, YtbError> {
        let cancel = external_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let interrupt = Arc::new(AtomicBool::new(false));
        let ictx =
            open_media_input_with_interrupts(&input, Arc::clone(&cancel), Arc::clone(&interrupt))?;
        let video = want_video
            .then(|| {
                ictx.streams()
                    .best(Type::Video)
                    .map(|stream| DemuxStreamInfo::from_stream(&stream))
            })
            .flatten();
        let audio = want_audio
            .then(|| {
                ictx.streams()
                    .best(Type::Audio)
                    .map(|stream| DemuxStreamInfo::from_stream(&stream))
            })
            .flatten();
        let duration_seconds = if live.is_live {
            0.0
        } else if ictx.duration() > 0 {
            ictx.duration() as f64 / AV_TIME_BASE_SECONDS
        } else {
            let video_duration = video
                .as_ref()
                .map(|stream| stream.duration as f64 * f64::from(stream.time_base))
                .unwrap_or(0.0);
            let audio_duration = audio
                .as_ref()
                .map(|stream| stream.duration as f64 * f64::from(stream.time_base))
                .unwrap_or(0.0);
            video_duration.max(audio_duration)
        };
        let origin_seconds = [video.as_ref(), audio.as_ref()]
            .into_iter()
            .flatten()
            .map(DemuxStreamInfo::start_seconds)
            .reduce(if duration_seconds > 0.0 {
                f64::min
            } else {
                f64::max
            })
            .unwrap_or(0.0);
        let video_queue = video.as_ref().map(|stream| {
            (
                stream.index,
                Arc::new(DemuxPacketStream::new(
                    Arc::clone(&memory),
                    stream_capacities.video,
                )),
            )
        });
        let audio_queue = audio.as_ref().map(|stream| {
            (
                stream.index,
                Arc::new(DemuxPacketStream::new(
                    Arc::clone(&memory),
                    stream_capacities.audio,
                )),
            )
        });
        let video_stream = video_queue
            .as_ref()
            .map(|(index, queue)| (*index, Arc::clone(queue)));
        let audio_stream = audio_queue
            .as_ref()
            .map(|(index, queue)| (*index, Arc::clone(queue)));
        let mut streams = Vec::new();
        if let Some((_, queue)) = &video_queue {
            streams.push(Arc::clone(queue));
        }
        if let Some((_, queue)) = &audio_queue {
            streams.push(Arc::clone(queue));
        }
        let (control_tx, control_rx) = mpsc::channel();
        let pending_controls = Arc::new(AtomicUsize::new(0));
        let generation = Arc::new(AtomicU64::new(0));
        let state = DemuxThreadState {
            input,
            cancel: Arc::clone(&cancel),
            interrupt: Arc::clone(&interrupt),
            pending_controls: Arc::clone(&pending_controls),
            generation: Arc::clone(&generation),
            video_stream,
            audio_stream,
            origin_seconds,
            duration_seconds,
            is_live: live.is_live,
            forward_capacity_bytes,
            video_time_base: video.as_ref().map(|stream| stream.time_base),
            audio_time_base: audio.as_ref().map(|stream| stream.time_base),
            last_seek_target_seconds: Mutex::new(0.0),
            stream_positions: Mutex::new((None, None)),
            #[cfg(test)]
            after_reopen_for_reconnect_hook: None,
        };
        let join = thread::spawn(move || run_demux_thread(ictx, state, control_rx));
        let demuxer = Arc::new(Self {
            control_tx,
            cancel,
            interrupt,
            pending_controls,
            generation,
            origin_seconds,
            live_pts_anchor: live.live_pts_anchor,
            memory,
            video_queue: video_queue.map(|(_, queue)| queue),
            audio_queue: audio_queue.map(|(_, queue)| queue),
            streams,
            join: Mutex::new(Some(join)),
        });
        Ok(OpenedDemuxer {
            demuxer,
            video,
            audio,
            duration_seconds,
        })
    }

    pub fn video_stream(&self) -> Option<Arc<DemuxPacketStream>> {
        self.video_queue.as_ref().map(Arc::clone)
    }

    pub fn audio_stream(&self) -> Option<Arc<DemuxPacketStream>> {
        self.audio_queue.as_ref().map(Arc::clone)
    }

    pub fn generation(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    pub fn origin_seconds(&self) -> f64 {
        self.origin_seconds
    }

    pub fn live_pts_anchor(&self) -> Option<Arc<LivePtsAnchor>> {
        self.live_pts_anchor.clone()
    }

    /// 既存接続上で seek し、decoder 側へ ordered flush event を配信する。
    /// 直近と同じ目標への重複要求は 1 回の demux seek に統合する。
    pub fn seek(&self, target_seconds: f64) -> Result<u64, YtbError> {
        self.seek_with_cache_mode(target_seconds, false)
    }

    pub fn seek_with_cache_mode(
        &self,
        target_seconds: f64,
        cache_leading_frames: bool,
    ) -> Result<u64, YtbError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(YtbError::InvalidInput("demuxer は停止済みです".to_string()));
        }
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let (ack_tx, ack_rx) = mpsc::channel();
        // worker が制御を先に処理し終えてから interrupt が立つと、
        // 解除不能なスリープループに残る。pending_controls 加算と interrupt 通知は必ず制御投入より先に行う。
        self.pending_controls.fetch_add(1, Ordering::SeqCst);
        self.interrupt.store(true, Ordering::SeqCst);
        if let Err(error) = self.control_tx.send(DemuxControl::Seek {
            target_seconds,
            generation,
            cache_leading_frames,
            ack: ack_tx,
        }) {
            if self.pending_controls.fetch_sub(1, Ordering::SeqCst) == 1 {
                self.interrupt.store(false, Ordering::Release);
            }
            let _ = error;
            return Err(YtbError::InvalidInput(
                "demuxer 制御チャネルが閉じています".into(),
            ));
        }
        self.memory.wake();
        for stream in &self.streams {
            stream.wake();
        }
        let result = ack_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| YtbError::InvalidInput("demuxer seek がタイムアウトしました".into()))?;
        result.map_err(YtbError::InvalidInput)?;
        Ok(generation)
    }

    /// ライブ配信の既存入力を再オープンして最新位置へ復帰し、
    /// 各ストリームの旧パケットキューを破棄したうえで `DemuxEvent::LiveJump` を配信する。
    pub fn jump_to_live(&self, jump_id: u64, target_master_seconds: f64) -> Result<u64, YtbError> {
        self.jump_to_live_with_timeout(jump_id, target_master_seconds, LIVE_JUMP_TIMEOUT)
    }

    pub(crate) fn jump_to_live_with_timeout(
        &self,
        jump_id: u64,
        target_master_seconds: f64,
        timeout: Duration,
    ) -> Result<u64, YtbError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(YtbError::InvalidInput("demuxer は停止済みです".to_string()));
        }
        let aborted = Arc::new(AtomicBool::new(false));
        let (ack_tx, ack_rx) = mpsc::channel();
        // worker が制御を先に処理し終えてから interrupt が立つと、
        // 解除不能なスリープループに残る。pending_controls 加算と interrupt 通知は必ず制御投入より先に行う。
        self.pending_controls.fetch_add(1, Ordering::SeqCst);
        self.interrupt.store(true, Ordering::SeqCst);
        if let Err(error) = self.control_tx.send(DemuxControl::JumpToLive {
            jump_id,
            target_master_seconds,
            aborted: Arc::clone(&aborted),
            ack: ack_tx,
            two_phase: None,
        }) {
            if self.pending_controls.fetch_sub(1, Ordering::SeqCst) == 1 {
                self.interrupt.store(false, Ordering::Release);
            }
            let _ = error;
            return Err(YtbError::InvalidInput(
                "demuxer 制御チャネルが閉じています".into(),
            ));
        }
        self.memory.wake();
        for stream in &self.streams {
            stream.wake();
        }
        let result = match ack_rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(_) => {
                // タイムアウト時は進行中の reopen_input へ中断を通知し、遅延完了した
                // LiveJump が後追いでコミットされるのを防ぐ。
                aborted.store(true, Ordering::Release);
                self.interrupt.store(true, Ordering::Release);
                self.memory.wake();
                for stream in &self.streams {
                    stream.wake();
                }
                return Err(YtbError::InvalidInput(
                    "demuxer ライブ復帰がタイムアウトしました".into(),
                ));
            }
        };
        result.map_err(YtbError::InvalidInput)
    }

    /// 2 相コミットでライブ復帰の準備（`reopen_input` のみ）を完了させる。
    /// split DASH で映像・音声双方の `reopen_input` 成功を確認してから一括確定するために使う。
    pub fn prepare_live_jump(
        &self,
        jump_id: u64,
        target_master_seconds: f64,
    ) -> Result<PreparedLiveJump, YtbError> {
        self.prepare_live_jump_with_timeout(jump_id, target_master_seconds, LIVE_JUMP_TIMEOUT)
    }

    pub(crate) fn prepare_live_jump_with_timeout(
        &self,
        jump_id: u64,
        target_master_seconds: f64,
        timeout: Duration,
    ) -> Result<PreparedLiveJump, YtbError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(YtbError::InvalidInput("demuxer は停止済みです".to_string()));
        }
        let aborted = Arc::new(AtomicBool::new(false));
        let (ack_tx, ack_rx) = mpsc::channel();
        let (commit_tx, commit_rx) = mpsc::channel();
        let (commit_ack_tx, commit_ack_rx) = mpsc::channel();
        self.pending_controls.fetch_add(1, Ordering::SeqCst);
        self.interrupt.store(true, Ordering::SeqCst);
        if let Err(error) = self.control_tx.send(DemuxControl::JumpToLive {
            jump_id,
            target_master_seconds,
            aborted: Arc::clone(&aborted),
            ack: ack_tx,
            two_phase: Some(LiveJumpTwoPhase {
                commit_rx,
                commit_ack: commit_ack_tx,
            }),
        }) {
            if self.pending_controls.fetch_sub(1, Ordering::SeqCst) == 1 {
                self.interrupt.store(false, Ordering::Release);
            }
            let _ = error;
            return Err(YtbError::InvalidInput(
                "demuxer 制御チャネルが閉じています".into(),
            ));
        }
        self.memory.wake();
        for stream in &self.streams {
            stream.wake();
        }
        match ack_rx.recv_timeout(timeout) {
            Ok(Ok(_)) => Ok(PreparedLiveJump {
                aborted,
                interrupt: Arc::clone(&self.interrupt),
                memory: Arc::clone(&self.memory),
                streams: self.streams.clone(),
                commit_tx: Some(commit_tx),
                commit_ack_rx,
            }),
            Ok(Err(error)) => Err(YtbError::InvalidInput(error)),
            Err(_) => {
                aborted.store(true, Ordering::Release);
                self.interrupt.store(true, Ordering::Release);
                self.memory.wake();
                for stream in &self.streams {
                    stream.wake();
                }
                Err(YtbError::InvalidInput(
                    "demuxer ライブ復帰がタイムアウトしました".into(),
                ))
            }
        }
    }

    /// ブロッキング `join()` を行わずに停止フラグと起床だけを送出する。
    /// 連続切替時の `previous_teardown` オーバーラップで旧接続を即座に中断するために使う。
    pub fn request_stop(&self) {
        self.cancel.store(true, Ordering::Release);
        self.interrupt.store(true, Ordering::Release);
        let _ = self.control_tx.send(DemuxControl::Stop);
        self.memory.wake();
        for stream in &self.streams {
            stream.close();
        }
    }

    pub fn stop(&self) {
        self.request_stop();
        let join = self.join.lock().expect("demux join poisoned").take();
        if let Some(join) = join {
            let _ = join.join();
        }
    }
}

impl Drop for SharedPacketDemuxer {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.interrupt.store(true, Ordering::Release);
        let _ = self.control_tx.send(DemuxControl::Stop);
        self.memory.wake();
        for stream in &self.streams {
            stream.close();
        }
        if let Some(join) = self.join.lock().expect("demux join poisoned").take() {
            let _ = join.join();
        }
    }
}

fn perform_seek(input: &mut Input, origin_seconds: f64, target_seconds: f64) -> Result<(), String> {
    let timestamp = ((target_seconds + origin_seconds).max(0.0) * AV_TIME_BASE_SECONDS) as i64;
    input.seek(timestamp, ..).map_err(|error| {
        let sanitized = redact_manifest_error_text(&error.to_string());
        format!("ictx.seek に失敗: {sanitized}")
    })
}

struct ReopenFailure {
    permanent_http_client_error: bool,
    message: String,
}

fn reopen_input_for_reconnect(state: &DemuxThreadState) -> Result<Input, ReopenFailure> {
    let reopened = open_media_input_with_interrupts_ffmpeg(
        &state.input,
        Arc::clone(&state.cancel),
        Arc::clone(&state.interrupt),
    )
    .map_err(|error| {
        let sanitized = redact_manifest_error_text(&error.to_string());
        let permanent_http_client_error = is_permanent_http_ffmpeg_error(&error)
            || is_permanent_http_client_error_message(&sanitized);
        ReopenFailure {
            permanent_http_client_error,
            message: format!("入力の再オープンに失敗: {sanitized}"),
        }
    })?;
    #[cfg(test)]
    if let Some(hook) = state.after_reopen_for_reconnect_hook.as_ref() {
        hook(state);
    }
    Ok(reopened)
}

fn reopen_input(state: &DemuxThreadState) -> Result<Input, String> {
    open_media_input_with_interrupts(
        &state.input,
        Arc::clone(&state.cancel),
        Arc::clone(&state.interrupt),
    )
    .map_err(|error| {
        let sanitized = redact_manifest_error_text(&error.to_string());
        format!("入力の再オープンに失敗: {sanitized}")
    })
}

fn reopen_input_with_abort(
    state: &DemuxThreadState,
    aborted: Arc<AtomicBool>,
) -> Result<Input, String> {
    open_media_input_with_interrupts_and_abort(
        &state.input,
        Arc::clone(&state.cancel),
        Arc::clone(&state.interrupt),
        aborted,
    )
    .map_err(|error| {
        let sanitized = redact_manifest_error_text(&error.to_string());
        format!("入力の再オープンに失敗: {sanitized}")
    })
}

fn clear_and_broadcast_seek(
    state: &DemuxThreadState,
    target_seconds: f64,
    generation: u64,
    cache_leading_frames: bool,
) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.clear();
        queue.push_control(DemuxEvent::Seek {
            target_seconds,
            generation,
            cache_leading_frames,
        });
    }
}

fn note_packet_position(state: &DemuxThreadState, stream_index: usize, packet: &Packet) {
    let timestamp = packet.pts().or_else(|| packet.dts());
    let Some(timestamp) = timestamp else {
        return;
    };
    let mut positions = state
        .stream_positions
        .lock()
        .expect("stream positions poisoned");
    if state
        .video_stream
        .as_ref()
        .is_some_and(|(index, _)| *index == stream_index)
    {
        if let Some(time_base) = state.video_time_base {
            positions.0 = Some(timestamp as f64 * f64::from(time_base) - state.origin_seconds);
        }
    } else if state
        .audio_stream
        .as_ref()
        .is_some_and(|(index, _)| *index == stream_index)
    {
        if let Some(time_base) = state.audio_time_base {
            positions.1 = Some(timestamp as f64 * f64::from(time_base) - state.origin_seconds);
        }
    }
}

fn current_stream_pts(state: &DemuxThreadState) -> Option<f64> {
    let positions = state
        .stream_positions
        .lock()
        .expect("stream positions poisoned");
    match *positions {
        (Some(video), Some(audio)) => Some(video.min(audio)),
        (Some(video), None) => Some(video),
        (None, Some(audio)) => Some(audio),
        (None, None) => None,
    }
}

fn max_stream_pts(state: &DemuxThreadState) -> Option<f64> {
    let positions = state
        .stream_positions
        .lock()
        .expect("stream positions poisoned");
    match *positions {
        (Some(video), Some(audio)) => Some(video.max(audio)),
        (Some(video), None) => Some(video),
        (None, Some(audio)) => Some(audio),
        (None, None) => None,
    }
}

fn resume_position_after_reopen(state: &DemuxThreadState) -> f64 {
    current_stream_pts(state).unwrap_or_else(|| {
        *state
            .last_seek_target_seconds
            .lock()
            .expect("last seek target poisoned")
    })
}

fn reset_positions_for_seek(state: &DemuxThreadState, target_seconds: f64) {
    *state
        .last_seek_target_seconds
        .lock()
        .expect("last seek target poisoned") = target_seconds;
    *state
        .stream_positions
        .lock()
        .expect("stream positions poisoned") = (None, None);
}

fn broadcast_reconnect(state: &DemuxThreadState, discard_before_seconds: Option<f64>) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.push_control(DemuxEvent::Reconnect {
            discard_before_seconds,
        });
    }
}

/// 未処理の制御要求（`pending_controls > 0`）が無いことを確認した上で `interrupt` を解除する。
/// 解除中に別スレッドが制御要求を投入した場合は `interrupt` を `true` へ戻し `false` を返す。
fn clear_interrupt_if_no_pending(interrupt: &AtomicBool, pending_controls: &AtomicUsize) -> bool {
    if pending_controls.load(Ordering::SeqCst) > 0 {
        return false;
    }
    interrupt.store(false, Ordering::SeqCst);
    if pending_controls.load(Ordering::SeqCst) > 0 {
        interrupt.store(true, Ordering::SeqCst);
        return false;
    }
    true
}

fn process_control(
    ictx: &mut Input,
    state: &DemuxThreadState,
    control: DemuxControl,
    eof: &mut bool,
) -> bool {
    match control {
        DemuxControl::Seek {
            target_seconds,
            generation,
            cache_leading_frames,
            ack,
        } => {
            state.pending_controls.fetch_sub(1, Ordering::SeqCst);
            let _ = clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls);
            // 終端を超えた seek では EOF 直前へ clamp し、最終映像フレームを
            // decoder drain で提示できるようにする。ライブ等 duration 不明の入力は clamp しない。
            let seek_target_seconds = if state.duration_seconds.is_finite()
                && state.duration_seconds > 0.0
                && target_seconds > state.duration_seconds
            {
                (state.duration_seconds - 0.1).max(0.0)
            } else {
                target_seconds
            };
            let mut result = perform_seek(ictx, state.origin_seconds, seek_target_seconds);
            if result.is_err()
                && clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls)
            {
                match reopen_input(state) {
                    Ok(mut reopened) => {
                        if clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls)
                        {
                            result = perform_seek(
                                &mut reopened,
                                state.origin_seconds,
                                seek_target_seconds,
                            )
                            .map(|()| {
                                *ictx = reopened;
                            });
                        }
                    }
                    Err(error) => {
                        result = Err(error);
                    }
                }
            }
            let succeeded = result.is_ok();
            if succeeded {
                *eof = false;
                reset_positions_for_seek(state, target_seconds);
                clear_and_broadcast_seek(state, target_seconds, generation, cache_leading_frames);
            } else if let Err(error) = &result {
                // Seek 失敗時は DemuxEvent::Error を確定送出するため eof=true へ遷移させ、
                // 直前のバックオフ中断で残った needs_reopen による旧位置再接続と二重エラーを防ぐ。
                *eof = true;
                for (_, queue) in [&state.video_stream, &state.audio_stream]
                    .into_iter()
                    .flatten()
                {
                    queue.push_control(DemuxEvent::Error(error.clone()));
                }
            }
            let _ = ack.send(result);
            succeeded
        }
        DemuxControl::JumpToLive {
            jump_id,
            target_master_seconds,
            aborted,
            ack,
            two_phase,
        } => {
            state.pending_controls.fetch_sub(1, Ordering::SeqCst);
            let _ = clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls);
            if aborted.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                let _ = ack.send(Err("ライブ復帰が中断されました".to_string()));
                return false;
            }
            if !state.is_live {
                let _ = ack.send(Err("ライブ配信ではありません".to_string()));
                return false;
            }
            match reopen_input_with_abort(state, Arc::clone(&aborted)) {
                Ok(reopened) => {
                    let _ =
                        clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls);
                    if aborted.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                        let _ = ack.send(Err("ライブ復帰が中断されました".to_string()));
                        return false;
                    }
                    let commit_result_tx = if let Some(LiveJumpTwoPhase {
                        commit_rx,
                        commit_ack,
                    }) = two_phase
                    {
                        if ack.send(Ok(0)).is_err() {
                            return false;
                        }
                        match commit_rx.recv_timeout(LIVE_JUMP_TIMEOUT + Duration::from_secs(1)) {
                            Ok(true)
                                if !aborted.load(Ordering::Acquire)
                                    && !state.cancel.load(Ordering::Acquire) =>
                            {
                                commit_ack
                            }
                            _ => {
                                let _ = commit_ack
                                    .send(Err("ライブ復帰がキャンセルされました".to_string()));
                                return false;
                            }
                        }
                    } else {
                        ack
                    };
                    *ictx = reopened;
                    *eof = false;
                    *state
                        .stream_positions
                        .lock()
                        .expect("stream positions poisoned") = (None, None);
                    let generation = state.generation.fetch_add(1, Ordering::AcqRel) + 1;
                    for (_, queue) in [&state.video_stream, &state.audio_stream]
                        .into_iter()
                        .flatten()
                    {
                        queue.clear();
                        queue.push_control(DemuxEvent::LiveJump {
                            generation,
                            jump_id,
                            target_master_seconds,
                        });
                    }
                    let _ = commit_result_tx.send(Ok(generation));
                    true
                }
                Err(error) => {
                    let _ =
                        clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls);
                    let _ = ack.send(Err(error));
                    false
                }
            }
        }
        DemuxControl::Stop => false,
    }
}

fn broadcast_eof(state: &DemuxThreadState) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.push_control(DemuxEvent::Eof);
    }
}

fn broadcast_error(state: &DemuxThreadState, error: String) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.push_control(DemuxEvent::Error(error.clone()));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackoffWaitResult {
    Completed,
    Cancelled,
    Interrupted,
}

fn wait_reconnect_backoff(
    delay: Duration,
    cancel: &AtomicBool,
    interrupt: &AtomicBool,
) -> BackoffWaitResult {
    if cancel.load(Ordering::Acquire) {
        return BackoffWaitResult::Cancelled;
    }
    if interrupt.load(Ordering::Acquire) {
        return BackoffWaitResult::Interrupted;
    }
    if delay.is_zero() {
        return BackoffWaitResult::Completed;
    }
    let deadline = Instant::now() + delay;
    loop {
        if cancel.load(Ordering::Acquire) {
            return BackoffWaitResult::Cancelled;
        }
        if interrupt.load(Ordering::Acquire) {
            return BackoffWaitResult::Interrupted;
        }
        let now = Instant::now();
        if now >= deadline {
            return BackoffWaitResult::Completed;
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(remaining.min(RECONNECT_BACKOFF_POLL_INTERVAL));
    }
}

#[derive(Debug, Default)]
struct ReconnectTracker {
    episodes: u32,
    high_water_sec: Option<f64>,
    packets_since_reconnect: u64,
    saw_pts_since_reconnect: bool,
    needs_reopen: bool,
    pending_origin_error: Option<String>,
    premature_eof_recheck_pending: bool,
    premature_eof_high_water_sec: Option<f64>,
}

impl ReconnectTracker {
    fn reset_all(&mut self) {
        self.episodes = 0;
        self.high_water_sec = None;
        self.packets_since_reconnect = 0;
        self.saw_pts_since_reconnect = false;
        self.needs_reopen = false;
        self.pending_origin_error = None;
        self.premature_eof_recheck_pending = false;
        self.premature_eof_high_water_sec = None;
    }

    fn clear_recovery_progress(&mut self) {
        self.episodes = 0;
        self.high_water_sec = None;
        self.packets_since_reconnect = 0;
        self.saw_pts_since_reconnect = false;
        self.premature_eof_recheck_pending = false;
        self.premature_eof_high_water_sec = None;
    }

    fn begin_premature_eof_recheck(&mut self, eof_position: f64) {
        self.premature_eof_recheck_pending = true;
        self.premature_eof_high_water_sec = Some(eof_position.max(0.0));
    }

    fn clear_premature_eof_recheck(&mut self) {
        self.premature_eof_recheck_pending = false;
        self.premature_eof_high_water_sec = None;
    }

    fn note_premature_eof_recheck_progress(&mut self, max_observed_pts: Option<f64>) {
        if !self.premature_eof_recheck_pending {
            return;
        }
        if let Some(pts) = max_observed_pts {
            let threshold = self.premature_eof_high_water_sec.or(self.high_water_sec);
            if threshold.is_none_or(|hw| pts > hw + PREMATURE_EOF_RECHECK_ADVANCE_SECONDS) {
                self.clear_premature_eof_recheck();
            }
        }
    }

    /// 新しい再接続エピソードを開始できるか判定し、可能ならエピソード数を進めて高水位を更新し
    /// 復帰目標位置を返す。
    fn begin_episode(&mut self, current_pts: Option<f64>, fallback_position: f64) -> Option<f64> {
        if self.episodes >= MAX_RECONNECT_EPISODES {
            return None;
        }
        let observed = current_pts.map(|pts| pts.max(0.0));
        let candidate = observed.unwrap_or_else(|| {
            self.high_water_sec
                .unwrap_or_else(|| fallback_position.max(0.0))
        });
        let next_high_water = match self.high_water_sec {
            Some(prev) => prev.max(candidate),
            None => candidate,
        };
        self.high_water_sec = Some(next_high_water);
        self.episodes += 1;
        self.packets_since_reconnect = 0;
        self.saw_pts_since_reconnect = false;
        self.clear_premature_eof_recheck();
        Some(observed.unwrap_or(next_high_water))
    }

    /// `needs_reopen` から再接続を再開するときの復帰目標位置を返す。
    fn resume_target_for_pending(&self, current_pts: Option<f64>, fallback_position: f64) -> f64 {
        current_pts
            .map(|pts| pts.max(0.0))
            .or(self.high_water_sec)
            .unwrap_or_else(|| fallback_position.max(0.0))
    }

    /// 再接続後のパケット進行を確認し、高水位から十分に前進したときのみエピソード数をリセットする。
    fn note_packet_progress(&mut self, is_live: bool, observed_pts: Option<f64>) -> bool {
        if self.episodes == 0 || self.premature_eof_recheck_pending {
            return false;
        }
        self.packets_since_reconnect = self.packets_since_reconnect.saturating_add(1);
        if observed_pts.is_some() {
            self.saw_pts_since_reconnect = true;
        }
        let progressed = if is_live {
            match (self.high_water_sec, observed_pts) {
                (Some(high_water), Some(pts)) => {
                    pts >= high_water + RECONNECT_PROGRESS_RESET_SECONDS
                        && self.packets_since_reconnect >= RECONNECT_PROGRESS_RESET_PACKETS
                }
                (None, Some(pts)) => {
                    pts >= RECONNECT_PROGRESS_RESET_SECONDS
                        && self.packets_since_reconnect >= RECONNECT_PROGRESS_RESET_PACKETS
                }
                (_, None) => {
                    !self.saw_pts_since_reconnect
                        && self.packets_since_reconnect >= RECONNECT_PROGRESS_RESET_PACKETS
                }
            }
        } else {
            match (self.high_water_sec, observed_pts) {
                (Some(high_water), Some(pts)) => {
                    pts >= high_water + RECONNECT_PROGRESS_RESET_SECONDS
                }
                (None, Some(pts)) => pts >= RECONNECT_PROGRESS_RESET_SECONDS,
                (_, None) => {
                    !self.saw_pts_since_reconnect
                        && self.packets_since_reconnect >= RECONNECT_PROGRESS_RESET_PACKETS
                }
            }
        };
        if progressed {
            self.clear_recovery_progress();
        }
        progressed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconnectEpisodeOutcome {
    Reconnected,
    Interrupted,
    Cancelled,
    Failed,
}

fn attempt_reconnect_episode(
    ictx: &mut Input,
    state: &DemuxThreadState,
    origin_error: &str,
    resume_target: f64,
    episode: u32,
) -> ReconnectEpisodeOutcome {
    let mut last_attempt_error: Option<String> = None;
    for (attempt_idx, delay) in RECONNECT_ATTEMPT_BACKOFFS.into_iter().enumerate() {
        match wait_reconnect_backoff(delay, &state.cancel, &state.interrupt) {
            BackoffWaitResult::Completed => {}
            BackoffWaitResult::Cancelled => return ReconnectEpisodeOutcome::Cancelled,
            BackoffWaitResult::Interrupted => return ReconnectEpisodeOutcome::Interrupted,
        }
        match reopen_input_for_reconnect(state) {
            Ok(mut reopened) => {
                if state.cancel.load(Ordering::Acquire) {
                    return ReconnectEpisodeOutcome::Cancelled;
                }
                if state.interrupt.load(Ordering::Acquire)
                    || !clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls)
                {
                    return ReconnectEpisodeOutcome::Interrupted;
                }
                if state.is_live {
                    // ライブ配信では過去位置へシークせずライブエッジから再開する。
                    // 共有 LivePtsAnchor の再同期エポック更新は帯域外で行わず、
                    // インバンドの DemuxEvent::Reconnect { None } を受信した映像デコーダ側で
                    // キュー内旧パケット消費後に実行し、旧パケット誤確定と DASH 片側干渉を防ぐ。
                    *state
                        .stream_positions
                        .lock()
                        .expect("stream positions poisoned") = (None, None);
                    broadcast_reconnect(state, None);
                    *ictx = reopened;
                    tracing::warn!(
                        attempt = attempt_idx + 1,
                        episode,
                        "ライブ入力が切断されたためライブエッジから再接続しました"
                    );
                    return ReconnectEpisodeOutcome::Reconnected;
                }
                match perform_seek(&mut reopened, state.origin_seconds, resume_target) {
                    Ok(()) => {
                        // decoder 内の連続した圧縮状態は再接続後の packet と
                        // 整合しないため、通常 seek と同じ flush event を配信する。
                        // 既存 packet queue と decode 済み出力は保持し、
                        // decoder の圧縮状態だけを再接続境界で flush する。
                        *state
                            .stream_positions
                            .lock()
                            .expect("stream positions poisoned") = (None, None);
                        broadcast_reconnect(state, Some(resume_target));
                        *ictx = reopened;
                        tracing::warn!(
                            attempt = attempt_idx + 1,
                            episode,
                            resume_target_sec = resume_target,
                            "入力が切断されたため再接続しました"
                        );
                        return ReconnectEpisodeOutcome::Reconnected;
                    }
                    Err(seek_error) => {
                        // 再オープン直後のシーク失敗時は `reopened` を破棄して次バックオフで再オープンからやり直す。
                        drop(reopened);
                        if state.cancel.load(Ordering::Acquire) {
                            return ReconnectEpisodeOutcome::Cancelled;
                        }
                        if state.interrupt.load(Ordering::Acquire) {
                            return ReconnectEpisodeOutcome::Interrupted;
                        }
                        tracing::warn!(
                            attempt = attempt_idx + 1,
                            episode,
                            error = %seek_error,
                            "再接続後の位置復帰に失敗したため次バックオフへ進みます"
                        );
                        last_attempt_error = Some(seek_error);
                    }
                }
            }
            Err(reopen_failure) => {
                if state.cancel.load(Ordering::Acquire) {
                    return ReconnectEpisodeOutcome::Cancelled;
                }
                if state.interrupt.load(Ordering::Acquire) {
                    return ReconnectEpisodeOutcome::Interrupted;
                }
                if reopen_failure.permanent_http_client_error {
                    tracing::warn!(
                        attempt = attempt_idx + 1,
                        episode,
                        error = %reopen_failure.message,
                        "再オープンで確定 HTTP 4xx を受信したためバックオフ再接続を打ち切ります"
                    );
                    broadcast_error(
                        state,
                        format!(
                            "入力読み取りに失敗: {origin_error}; {}",
                            reopen_failure.message
                        ),
                    );
                    return ReconnectEpisodeOutcome::Failed;
                }
                tracing::warn!(
                    attempt = attempt_idx + 1,
                    episode,
                    error = %reopen_failure.message,
                    "再オープンに失敗したため次バックオフへ進みます"
                );
                last_attempt_error = Some(reopen_failure.message);
            }
        }
    }
    let final_error = last_attempt_error.unwrap_or_else(|| "再接続に失敗".to_string());
    tracing::warn!(
        episode,
        attempts = RECONNECT_ATTEMPT_BACKOFFS.len(),
        origin_error = %origin_error,
        final_error = %final_error,
        "バックオフ再接続の全試行に失敗しました"
    );
    broadcast_error(
        state,
        format!(
            "入力読み取りに失敗: {origin_error}; 再接続失敗 ({} 回試行): {final_error}",
            RECONNECT_ATTEMPT_BACKOFFS.len()
        ),
    );
    ReconnectEpisodeOutcome::Failed
}

fn run_demux_thread(
    mut ictx: Input,
    state: DemuxThreadState,
    control_rx: mpsc::Receiver<DemuxControl>,
) {
    let mut eof = false;
    let mut reconnect = ReconnectTracker::default();
    loop {
        if state.cancel.load(Ordering::Acquire) {
            return;
        }
        if eof {
            match control_rx.recv() {
                Ok(control) => {
                    if process_control(&mut ictx, &state, control, &mut eof) || eof {
                        reconnect.reset_all();
                    }
                }
                Err(_) => return,
            }
            continue;
        }
        let mut received_any_control = false;
        while let Ok(control) = control_rx.try_recv() {
            received_any_control = true;
            if process_control(&mut ictx, &state, control, &mut eof) || eof {
                reconnect.reset_all();
            }
        }
        if state.cancel.load(Ordering::Acquire) {
            return;
        }
        if eof {
            continue;
        }
        if reconnect.needs_reopen && !eof {
            // バックオフ中断直後の送信側 `interrupt.store(true)` と `control_tx.send` の隙間を吸収する。
            if !received_any_control {
                match control_rx.recv_timeout(RECONNECT_BACKOFF_POLL_INTERVAL) {
                    Ok(control) => {
                        if process_control(&mut ictx, &state, control, &mut eof) || eof {
                            reconnect.reset_all();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            if state.cancel.load(Ordering::Acquire) {
                return;
            }
            if !reconnect.needs_reopen || eof {
                continue;
            }
            if !clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls) {
                thread::yield_now();
                continue;
            }
            let origin_error = reconnect
                .pending_origin_error
                .clone()
                .unwrap_or_else(|| "入力読み取りが中断されました".to_string());
            let resume_target = reconnect.resume_target_for_pending(
                current_stream_pts(&state),
                resume_position_after_reopen(&state),
            );
            let episode = reconnect.episodes.max(1);
            match attempt_reconnect_episode(
                &mut ictx,
                &state,
                &origin_error,
                resume_target,
                episode,
            ) {
                ReconnectEpisodeOutcome::Reconnected => {
                    reconnect.needs_reopen = false;
                    reconnect.pending_origin_error = None;
                }
                ReconnectEpisodeOutcome::Interrupted => {
                    reconnect.needs_reopen = true;
                }
                ReconnectEpisodeOutcome::Cancelled => return,
                ReconnectEpisodeOutcome::Failed => {
                    reconnect.needs_reopen = false;
                    reconnect.pending_origin_error = None;
                    reconnect.clear_premature_eof_recheck();
                    eof = true;
                }
            }
            continue;
        }
        // 未処理の制御要求（send 進行中を含む）と競合して interrupt を消すと
        // 直後の push_packet 待機で Lost-Wakeup が起きるため、pending_controls を SeqCst で再確認する。
        if !clear_interrupt_if_no_pending(&state.interrupt, &state.pending_controls) {
            thread::yield_now();
            continue;
        }
        let mut packet = Packet::empty();
        match packet.read(&mut ictx) {
            Ok(()) => {
                let index = packet.stream();
                let target = if state
                    .video_stream
                    .as_ref()
                    .is_some_and(|(stream_index, _)| *stream_index == index)
                {
                    state.video_stream.as_ref().map(|(_, queue)| queue)
                } else if state
                    .audio_stream
                    .as_ref()
                    .is_some_and(|(stream_index, _)| *stream_index == index)
                {
                    state.audio_stream.as_ref().map(|(_, queue)| queue)
                } else {
                    None
                };
                if let Some(queue) = target {
                    note_packet_position(&state, index, &packet);
                    reconnect.note_premature_eof_recheck_progress(max_stream_pts(&state));
                    reconnect.note_packet_progress(state.is_live, current_stream_pts(&state));
                    // 片側キューのバックプレッシャで他方ストリームを読めなくなる
                    // 循環待ちを避ける。相手キューが空の間だけ通常上限の 4 倍まで
                    // 読み進め、音声 clock が進めば映像キュー側の解放へ繋げる。
                    let other_starving = if state.video_stream.as_ref().is_some_and(
                        |(stream_index, target_queue)| {
                            *stream_index == index && Arc::ptr_eq(target_queue, queue)
                        },
                    ) {
                        state
                            .audio_stream
                            .as_ref()
                            .is_some_and(|(_, audio_queue)| audio_queue.is_empty())
                    } else {
                        state
                            .video_stream
                            .as_ref()
                            .is_some_and(|(_, video_queue)| video_queue.is_empty())
                    };
                    let overflow_capacity = other_starving.then(|| {
                        state
                            .forward_capacity_bytes
                            .saturating_add(OVERFLOW_EXTRA_BYTES)
                    });
                    if !queue.push_packet(
                        packet,
                        &state.cancel,
                        &state.interrupt,
                        overflow_capacity,
                    ) && state.cancel.load(Ordering::Acquire)
                    {
                        return;
                    }
                }
            }
            Err(ffmpeg::Error::Eof) => {
                if state.interrupt.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let is_remote = is_remote_http_location(&state.input.location);
                let current_pts = current_stream_pts(&state);
                let latest_position = current_pts
                    .unwrap_or_else(|| resume_position_after_reopen(&state))
                    .max(0.0);
                // 複合コンテナで片側トラック（例: 音声）だけ先に終わっても、他方トラックが
                // コンテナ終端付近まで読めていれば真の EOF のため max_stream_pts で判定する。
                let eof_position = max_stream_pts(&state)
                    .unwrap_or_else(|| resume_position_after_reopen(&state))
                    .max(0.0);
                let premature = is_premature_remote_eof(
                    is_remote,
                    state.is_live,
                    state.duration_seconds,
                    eof_position,
                );
                if !premature || reconnect.premature_eof_recheck_pending {
                    // 正常な終端、または premature EOF 再接続後のシーク再読込で
                    // 前回 EOF 位置より先へ進めず再び EOF になった場合は
                    // 真の短尺トラック終端として正常 EOF を確定する。
                    reconnect.clear_premature_eof_recheck();
                    eof = true;
                    broadcast_eof(&state);
                    continue;
                }
                tracing::warn!(
                    stage = "demux",
                    latest_position = eof_position,
                    duration_seconds = state.duration_seconds,
                    "リモート入力が終端手前で EOF を返したため再接続を試行します"
                );
                let origin_error = format!(
                    "リモート入力が終端手前 ({eof_position:.1}s / {:.1}s) で EOF に達しました",
                    state.duration_seconds
                );
                let Some(resume_target) = reconnect.begin_episode(current_pts, latest_position)
                else {
                    tracing::warn!(
                        stage = "demux",
                        episodes = reconnect.episodes,
                        latest_position = eof_position,
                        duration_seconds = state.duration_seconds,
                        "premature EOF による demux 再接続エピソード上限に達しました"
                    );
                    broadcast_error(
                        &state,
                        format!("入力読み取りに失敗: {origin_error}; 再接続上限に達しました"),
                    );
                    eof = true;
                    continue;
                };
                reconnect.begin_premature_eof_recheck(eof_position);
                match attempt_reconnect_episode(
                    &mut ictx,
                    &state,
                    &origin_error,
                    resume_target,
                    reconnect.episodes,
                ) {
                    ReconnectEpisodeOutcome::Reconnected => {
                        reconnect.needs_reopen = false;
                        reconnect.pending_origin_error = None;
                    }
                    ReconnectEpisodeOutcome::Interrupted => {
                        reconnect.needs_reopen = true;
                        reconnect.pending_origin_error = Some(origin_error);
                    }
                    ReconnectEpisodeOutcome::Cancelled => return,
                    ReconnectEpisodeOutcome::Failed => {
                        reconnect.needs_reopen = false;
                        reconnect.pending_origin_error = None;
                        reconnect.clear_premature_eof_recheck();
                        eof = true;
                    }
                }
            }
            Err(ffmpeg::Error::InvalidData) => {}
            Err(error) => {
                if state.interrupt.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let error_text = redact_manifest_error_text(&error.to_string());
                let current_pts = current_stream_pts(&state);
                let latest_position = current_pts
                    .unwrap_or_else(|| resume_position_after_reopen(&state))
                    .max(0.0);
                let eof_position = max_stream_pts(&state)
                    .unwrap_or_else(|| resume_position_after_reopen(&state))
                    .max(0.0);
                // 評価順: near_eof -> 確定 HTTP 4xx -> 非リモート即エラー -> reconnect_episodes 上限
                let near_eof = !state.is_live
                    && state.duration_seconds.is_finite()
                    && state.duration_seconds > 0.0
                    && eof_position >= (state.duration_seconds - 0.3).max(0.0);
                if near_eof {
                    // HTTP サーバによっては最終バイト直後の close が read error として
                    // surface する。既に終端まで読めているなら再接続せず EOF として扱う。
                    eof = true;
                    broadcast_eof(&state);
                    continue;
                }
                if is_permanent_http_ffmpeg_error(&error)
                    || is_permanent_http_client_error_message(&error_text)
                {
                    tracing::warn!(
                        stage = "demux",
                        error = %error_text,
                        "確定 HTTP 4xx エラーを受信したため同一 URL バックオフ再接続を省略します"
                    );
                    broadcast_error(&state, error_text);
                    eof = true;
                    continue;
                }
                if !is_remote_http_location(&state.input.location) {
                    tracing::warn!(
                        stage = "demux",
                        error = %error_text,
                        "非リモート入力の読み取り失敗のため再接続を省略します"
                    );
                    broadcast_error(&state, format!("入力読み取りに失敗: {error_text}"));
                    eof = true;
                    continue;
                }
                let Some(resume_target) = reconnect.begin_episode(current_pts, latest_position)
                else {
                    tracing::warn!(
                        stage = "demux",
                        episodes = reconnect.episodes,
                        error = %error_text,
                        "demux 再接続エピソード上限に達しました"
                    );
                    broadcast_error(
                        &state,
                        format!("入力読み取りに失敗: {error_text}; 再接続上限に達しました"),
                    );
                    eof = true;
                    continue;
                };
                match attempt_reconnect_episode(
                    &mut ictx,
                    &state,
                    &error_text,
                    resume_target,
                    reconnect.episodes,
                ) {
                    ReconnectEpisodeOutcome::Reconnected => {
                        reconnect.needs_reopen = false;
                        reconnect.pending_origin_error = None;
                    }
                    ReconnectEpisodeOutcome::Interrupted => {
                        reconnect.needs_reopen = true;
                        reconnect.pending_origin_error = Some(error_text);
                    }
                    ReconnectEpisodeOutcome::Cancelled => return,
                    ReconnectEpisodeOutcome::Failed => {
                        reconnect.needs_reopen = false;
                        reconnect.pending_origin_error = None;
                        eof = true;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    static TEST_CLIP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempTestFile {
        path: PathBuf,
    }

    impl TempTestFile {
        fn new(suffix: &str) -> Self {
            let seq = TEST_CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ytb-player-demux-test-{}-{seq}.{suffix}",
                std::process::id()
            ));
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempTestFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    pub(super) fn ffmpeg_executable() -> PathBuf {
        let root = std::env::var("FFMPEG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../.ffmpeg-cache")
                    .join(if cfg!(windows) { "windows" } else { "linux" })
                    .join("ffmpeg")
            });
        let exe = if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        };
        root.join("bin").join(exe)
    }

    fn generate_av_clip(path: &Path) {
        let status = Command::new(ffmpeg_executable())
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64:r=10:d=0.2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=0.2",
                "-c:v",
                "libvpx-vp9",
                "-pix_fmt",
                "yuv420p",
                "-deadline",
                "realtime",
                "-cpu-used",
                "8",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(path)
            .status()
            .expect("ffmpeg を実行できること");
        assert!(status.success(), "テスト用映像・音声クリップ生成に失敗");
    }

    fn drain_until_eof(stream: &DemuxPacketStream) {
        loop {
            match stream.pop() {
                Some(DemuxEvent::Eof) => break,
                Some(DemuxEvent::Error(err)) => panic!("テストクリップの demux に失敗: {err}"),
                Some(_) => {}
                None => panic!("EOF 到達前にストリームが閉じられた"),
            }
        }
    }

    #[test]
    fn v42_zc_009_dash_shared_packet_memory_reserves_audio_budget_when_video_fills_first() {
        let total = 16 * 1024;
        let audio_reserve = audio_stream_sub_capacity(total);
        let video_cap = total.saturating_sub(audio_reserve).max(1);
        let shared = Arc::new(SharedPacketMemory::new(total));
        let video_stream = DemuxPacketStream::new(Arc::clone(&shared), Some(video_cap));
        let audio_stream = DemuxPacketStream::new(Arc::clone(&shared), Some(audio_reserve));
        let cancel = AtomicBool::new(false);
        let interrupt = AtomicBool::new(false);

        // 映像側が自身のサブ上限（total - audio_reserve）まで先に埋め切る
        let mut video_pushed = 0_usize;
        while video_stream.inner.lock().unwrap().used_bytes + 2048 + PACKET_ACCOUNTING_OVERHEAD
            <= video_cap
        {
            assert!(video_stream.push_packet(Packet::new(2048), &cancel, &interrupt, None));
            video_pushed += 1;
        }
        assert!(video_pushed > 0);

        // 音声側は予約枠（および空キュー時の最低 1 パケット保証）で確実に先読みできること
        assert!(audio_stream.push_packet(Packet::new(1024), &cancel, &interrupt, None));
        assert!(audio_stream.inner.lock().unwrap().used_bytes >= 1024);
    }

    #[test]
    fn dash_cap_01_open_with_selection_and_memory_wires_video_and_audio_sub_limits() {
        let clip = TempTestFile::new("mkv");
        generate_av_clip(clip.path());
        let input = MediaInput::local(clip.path());

        let total = 16 * 1024;
        let audio_reserve = audio_stream_sub_capacity(total);
        let video_cap = total.saturating_sub(audio_reserve).max(1);
        let shared = Arc::new(SharedPacketMemory::new(total));

        let video_opened = SharedPacketDemuxer::open_with_selection_and_memory(
            input.clone(),
            None,
            total,
            Arc::clone(&shared),
            true,
            false,
            StreamCapacityLimits {
                video: Some(video_cap),
                audio: None,
            },
            DemuxLiveConfig::default(),
        )
        .expect("DASH 分離映像のオープンに成功すること");
        let audio_opened = SharedPacketDemuxer::open_with_selection_and_memory(
            input.clone(),
            None,
            total,
            Arc::clone(&shared),
            false,
            true,
            StreamCapacityLimits {
                video: None,
                audio: Some(audio_reserve),
            },
            DemuxLiveConfig::default(),
        )
        .expect("DASH 分離音声のオープンに成功すること");

        let video_stream = video_opened
            .demuxer
            .video_stream()
            .expect("映像ストリームが生成されていること");
        assert_eq!(video_stream.stream_capacity_bytes, Some(video_cap));
        assert!(video_opened.demuxer.audio_stream().is_none());

        let audio_stream = audio_opened
            .demuxer
            .audio_stream()
            .expect("音声ストリームが生成されていること");
        assert!(audio_opened.demuxer.video_stream().is_none());
        assert_eq!(audio_stream.stream_capacity_bytes, Some(audio_reserve));

        // 0 指定時は DemuxPacketStream::new 側で max(1) 正規化されること
        let zero_limit_opened = SharedPacketDemuxer::open_with_selection_and_memory(
            input,
            None,
            total,
            Arc::new(SharedPacketMemory::new(total)),
            true,
            false,
            StreamCapacityLimits {
                video: Some(0),
                audio: None,
            },
            DemuxLiveConfig::default(),
        )
        .expect("上限 0 指定の映像オープンに成功すること");
        assert_eq!(
            zero_limit_opened
                .demuxer
                .video_stream()
                .expect("映像ストリームが生成されていること")
                .stream_capacity_bytes,
            Some(1)
        );

        video_opened.demuxer.stop();
        audio_opened.demuxer.stop();
        zero_limit_opened.demuxer.stop();
    }

    #[test]
    fn dash_cap_02_open_with_selection_preserves_muxed_and_single_stream_limits() {
        let clip = TempTestFile::new("mkv");
        generate_av_clip(clip.path());
        let input = MediaInput::local(clip.path());
        let total = 16 * 1024;

        let muxed =
            SharedPacketDemuxer::open_with_selection(input.clone(), None, total, true, true)
                .expect("単一コンテナ多重化のオープンに成功すること");
        assert_eq!(
            muxed
                .demuxer
                .video_stream()
                .expect("映像ストリームが存在すること")
                .stream_capacity_bytes,
            None
        );
        assert_eq!(
            muxed
                .demuxer
                .audio_stream()
                .expect("音声ストリームが存在すること")
                .stream_capacity_bytes,
            None
        );

        let video_only =
            SharedPacketDemuxer::open_with_selection(input.clone(), None, total, true, false)
                .expect("映像単独オープンに成功すること");
        assert_eq!(
            video_only
                .demuxer
                .video_stream()
                .expect("映像ストリームが存在すること")
                .stream_capacity_bytes,
            None
        );
        assert!(video_only.demuxer.audio_stream().is_none());

        let audio_only = SharedPacketDemuxer::open_with_selection(input, None, total, false, true)
            .expect("音声単独オープンに成功すること");
        assert!(audio_only.demuxer.video_stream().is_none());
        assert_eq!(
            audio_only
                .demuxer
                .audio_stream()
                .expect("音声ストリームが存在すること")
                .stream_capacity_bytes,
            Some(audio_stream_sub_capacity(total))
        );

        muxed.demuxer.stop();
        video_only.demuxer.stop();
        audio_only.demuxer.stop();
    }

    #[test]
    fn dash_cap_03_open_with_selection_and_memory_shared_budget_reserves_audio_when_video_full() {
        let clip = TempTestFile::new("mkv");
        generate_av_clip(clip.path());
        let input = MediaInput::local(clip.path());

        let total = 16 * 1024;
        let audio_reserve = audio_stream_sub_capacity(total);
        let video_cap = total.saturating_sub(audio_reserve).max(1);
        let shared = Arc::new(SharedPacketMemory::new(total));

        let video_opened = SharedPacketDemuxer::open_with_selection_and_memory(
            input.clone(),
            None,
            total,
            Arc::clone(&shared),
            true,
            false,
            StreamCapacityLimits {
                video: Some(video_cap),
                audio: None,
            },
            DemuxLiveConfig::default(),
        )
        .expect("DASH 分離映像のオープンに成功すること");
        let audio_opened = SharedPacketDemuxer::open_with_selection_and_memory(
            input,
            None,
            total,
            Arc::clone(&shared),
            false,
            true,
            StreamCapacityLimits {
                video: None,
                audio: Some(audio_reserve),
            },
            DemuxLiveConfig::default(),
        )
        .expect("DASH 分離音声のオープンに成功すること");

        let video_stream = video_opened
            .demuxer
            .video_stream()
            .expect("映像ストリームが存在すること");
        let audio_stream = audio_opened
            .demuxer
            .audio_stream()
            .expect("音声ストリームが存在すること");

        // 初期ファイル読込分を EOF まで吸い出して demux スレッドを静止させる
        drain_until_eof(&video_stream);
        drain_until_eof(&audio_stream);

        let cancel = AtomicBool::new(false);
        let interrupt = AtomicBool::new(false);

        // 映像側を自身のサブ上限（total - audio_reserve）まで満杯にする
        let mut video_pushed = 0_usize;
        while video_stream.inner.lock().unwrap().used_bytes + 2048 + PACKET_ACCOUNTING_OVERHEAD
            <= video_cap
        {
            assert!(video_stream.push_packet(Packet::new(2048), &cancel, &interrupt, None));
            video_pushed += 1;
        }
        assert!(video_pushed > 0);
        let full_video_bytes = video_stream.inner.lock().unwrap().used_bytes;
        assert!(full_video_bytes <= video_cap);

        // 映像サブ上限を超える追加パケットは共有総予算に空きがあっても待機すること
        let (done_tx, done_rx) = mpsc::channel();
        let push_finished = Arc::new(AtomicBool::new(false));
        let video_stream_for_thread = Arc::clone(&video_stream);
        let push_finished_for_thread = Arc::clone(&push_finished);
        let overflow_packet = Packet::new(2048);
        let overflow_pusher = thread::spawn(move || {
            let thread_cancel = AtomicBool::new(false);
            let thread_interrupt = AtomicBool::new(false);
            let ok = video_stream_for_thread.push_packet(
                overflow_packet,
                &thread_cancel,
                &thread_interrupt,
                None,
            );
            push_finished_for_thread.store(true, Ordering::Release);
            video_stream_for_thread.notify_budget_wait_observer();
            let _ = done_tx.send(ok);
        });
        assert!(
            video_stream.wait_until_stream_budget_blocked(
                1,
                &push_finished,
                Duration::from_secs(5),
            ),
            "映像サブ上限超過の追加パケットが wait_stream_budget で待機状態に入ること"
        );

        // 映像先読み満杯のまま、音声側へ予約枠内で複数パケット（非空時の 2 パケット目を含む）を投入できること
        assert!(audio_stream.push_packet(Packet::new(1024), &cancel, &interrupt, None));
        assert!(audio_stream.push_packet(Packet::new(1024), &cancel, &interrupt, None));
        assert!(audio_stream.inner.lock().unwrap().used_bytes >= 2 * 1024);

        // 映像側を消費するまでは映像サブ上限を超過しないこと
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(
            video_stream.inner.lock().unwrap().used_bytes,
            full_video_bytes
        );

        // 映像を 1 パケット消費すると待機していた映像投入が再開して完了すること
        assert!(matches!(video_stream.pop(), Some(DemuxEvent::Packet(_))));
        assert!(done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("映像解放後に待機パケット投入が完了すること"));
        overflow_pusher
            .join()
            .expect("超過投入スレッドが正常終了すること");

        video_opened.demuxer.stop();
        audio_opened.demuxer.stop();
    }

    #[test]
    fn direct_manifest_probe_options_tuned_by_role_height_hls_and_overrides() {
        let make_source =
            |url: &str, protocol: &str, ext: &str, height: Option<u32>| StreamSource {
                url: url.to_string(),
                format_id: String::new(),
                protocol: protocol.to_string(),
                extension: ext.to_string(),
                headers: BTreeMap::new(),
                codec: String::new(),
                width: None,
                height,
                fps: Some(60.0),
            };

        let audio_src = make_source(
            "https://rr1---sn-test.googlevideo.com/videoplayback?itag=251",
            "https",
            "webm",
            None,
        );
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(&mut opts, &audio_src, false, true, false);
        assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
        assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));
        assert_eq!(opts.get("probesize").map(String::as_str), Some("131072"));
        assert_eq!(
            opts.get("analyzeduration").map(String::as_str),
            Some("200000")
        );

        let video_1080 = make_source(
            "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137",
            "https",
            "mp4",
            Some(1080),
        );
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(&mut opts, &video_1080, true, false, false);
        assert_eq!(opts.get("probesize").map(String::as_str), Some("262144"));
        assert_eq!(
            opts.get("analyzeduration").map(String::as_str),
            Some("200000")
        );

        let video_4k = make_source(
            "https://rr1---sn-test.googlevideo.com/videoplayback?itag=313",
            "https",
            "webm",
            Some(2160),
        );
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(&mut opts, &video_4k, true, false, false);
        assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));

        let video_unknown = make_source(
            "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137",
            "https",
            "mp4",
            None,
        );
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(&mut opts, &video_unknown, true, false, false);
        assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));

        // HLS は直接単一ストリームプローブ対象外
        let hls = make_source(
            "https://manifest.googlevideo.com/api/manifest/hls_playlist/index.m3u8",
            "m3u8_native",
            "mp4",
            Some(1080),
        );
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(&mut opts, &hls, true, false, false);
        assert!(opts.is_empty());

        // 明示 lavf_options は上書きされない
        let mut opts = BTreeMap::from([
            ("probesize".to_string(), "524288".to_string()),
            ("tcp_nodelay".to_string(), "0".to_string()),
        ]);
        apply_direct_manifest_probe_options(&mut opts, &video_1080, true, false, false);
        assert_eq!(opts.get("probesize").map(String::as_str), Some("524288"));
        assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("0"));
        assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));
    }

    #[test]
    fn direct_manifest_probe_options_combined_stream_height_live_and_fps_guards() {
        let make_combined = |height: Option<u32>, fps: Option<f64>| StreamSource {
            url: "https://rr1---sn-test.googlevideo.com/videoplayback?itag=22".to_string(),
            format_id: "22".to_string(),
            protocol: "https".to_string(),
            extension: "mp4".to_string(),
            headers: BTreeMap::new(),
            codec: "avc1".to_string(),
            width: None,
            height,
            fps,
        };

        // <=1080p VOD・fps あり
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(
            &mut opts,
            &make_combined(Some(1080), Some(30.0)),
            true,
            true,
            false,
        );
        assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
        assert_eq!(opts.get("probesize").map(String::as_str), Some("524288"));
        assert_eq!(
            opts.get("analyzeduration").map(String::as_str),
            Some("500000")
        );
        assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));

        // <=1080p VOD・fps なし（fpsprobesize=0 は付与しない）
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(
            &mut opts,
            &make_combined(Some(720), None),
            true,
            true,
            false,
        );
        assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
        assert_eq!(opts.get("probesize").map(String::as_str), Some("524288"));
        assert_eq!(
            opts.get("analyzeduration").map(String::as_str),
            Some("500000")
        );
        assert_eq!(opts.get("fpsprobesize"), None);

        // 4K (>1080p) VOD・fps あり（probesize は 1048576 を維持）
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(
            &mut opts,
            &make_combined(Some(2160), Some(60.0)),
            true,
            true,
            false,
        );
        assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
        assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));
        assert_eq!(
            opts.get("analyzeduration").map(String::as_str),
            Some("500000")
        );
        assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));

        // 解像度不明（None / 0）VOD（probesize=1048576, analyzeduration=1000000）
        for height in [None, Some(0)] {
            let mut opts = BTreeMap::new();
            apply_direct_manifest_probe_options(
                &mut opts,
                &make_combined(height, None),
                true,
                true,
                false,
            );
            assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
            assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));
            assert_eq!(
                opts.get("analyzeduration").map(String::as_str),
                Some("1000000")
            );
            assert_eq!(opts.get("fpsprobesize"), None);
        }

        // ライブ配信（1080p でも analyzeduration=1000000）
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(
            &mut opts,
            &make_combined(Some(1080), Some(60.0)),
            true,
            true,
            true,
        );
        assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("1"));
        assert_eq!(opts.get("probesize").map(String::as_str), Some("524288"));
        assert_eq!(
            opts.get("analyzeduration").map(String::as_str),
            Some("1000000")
        );
        assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));

        // ライブ配信 4K（probesize=1048576, analyzeduration=1000000）
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(
            &mut opts,
            &make_combined(Some(2160), None),
            true,
            true,
            true,
        );
        assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));
        assert_eq!(
            opts.get("analyzeduration").map(String::as_str),
            Some("1000000")
        );
        assert_eq!(opts.get("fpsprobesize"), None);
    }

    #[test]
    fn live_pts_anchor_defers_origin_and_resyncs_across_reconnect_epochs() {
        let anchor = LivePtsAnchor::new(0.0);
        // 非有限値はアンカーを汚染せず None を返す
        assert!(anchor.normalize(f64::NAN).is_none());
        assert!(anchor.normalize(f64::INFINITY).is_none());

        // DVR 窓を持つ HLS で初回パケットが 3600.0 秒から届いた場合、0.0 秒基準へ正規化される
        let (ep0, first_video) = anchor.normalize(3600.0).expect("finite pts");
        assert_eq!(ep0, 0);
        assert!((first_video - 0.0).abs() < 1e-6);

        // 共有している音声側も同一アンカーで連続した PTS を得る
        let (ep0_audio, first_audio) = anchor.normalize(3600.25).expect("finite pts");
        assert_eq!(ep0_audio, 0);
        assert!((first_audio - 0.25).abs() < 1e-6);

        // 再生進行に伴い master_seconds が 42.5 秒まで進んだあと再接続が発生
        anchor.update_master_seconds(42.5);
        let ep1 = anchor.begin_resync(None);
        assert_eq!(ep1, 1);

        // 再接続後の新ストリームが全く別タイムライン（raw PTS = 10.0 秒）から始まっても
        // 現在の master_seconds (42.5 秒) へ滑らかに接続される
        let (ep1_obs, resumed) = anchor.normalize(10.0).expect("finite pts");
        assert_eq!(ep1_obs, 1);
        assert!((resumed - 42.5).abs() < 1e-6);
        let (_, next_frame) = anchor.normalize(10.5).expect("finite pts");
        assert!((next_frame - 43.0).abs() < 1e-6);

        // resync_if_epoch は古いエポックでは再同期せず新エポックで正規化する
        let (ep_stale, stale_pts, did_resync) =
            anchor.resync_if_epoch(0, 11.0).expect("finite pts");
        assert_eq!(ep_stale, 1);
        assert!(!did_resync);
        assert!((stale_pts - 43.5).abs() < 1e-6);

        // 現行エポック一致時はエポックを進めて現在の master_seconds へ再アンカーする
        anchor.update_master_seconds(50.0);
        let (ep2, resynced_pts, did_resync) = anchor.resync_if_epoch(1, 900.0).expect("finite pts");
        assert_eq!(ep2, 2);
        assert!(did_resync);
        assert!((resynced_pts - 50.0).abs() < 1e-6);
        assert!(anchor.resync_if_epoch(2, f64::NAN).is_none());
    }

    #[test]
    fn live_demux_open_forces_zero_duration_despite_probed_dvr_window() {
        let clip = TempTestFile::new("mkv");
        generate_av_clip(clip.path());
        let input = MediaInput::local(clip.path());

        let vod =
            SharedPacketDemuxer::open_with_selection(input.clone(), None, 64 * 1024, true, true)
                .expect("VOD オープンに成功すること");
        assert!(vod.duration_seconds > 0.0);
        vod.demuxer.stop();

        let anchor = Arc::new(LivePtsAnchor::new(0.0));
        let live = SharedPacketDemuxer::open_with_selection_and_live(
            input,
            None,
            64 * 1024,
            true,
            true,
            DemuxLiveConfig {
                is_live: true,
                live_pts_anchor: Some(anchor),
            },
        )
        .expect("ライブオープンに成功すること");
        assert_eq!(live.duration_seconds, 0.0);
        live.demuxer.stop();
    }

    #[test]
    fn jtl_01_live_pts_anchor_begin_resync_for_jump_is_idempotent_per_jump_id() {
        let anchor = LivePtsAnchor::new(0.0);
        let (ep0, first) = anchor.normalize(1200.0).expect("finite pts");
        assert_eq!(ep0, 0);
        assert!((first - 0.0).abs() < 1e-6);

        // jump_id == 0 は無視されエポックを進めない
        assert_eq!(anchor.begin_resync_for_jump(0, Some(15.0)), (0, false));

        // 同一 jump_id=1 は最初の呼び出しだけエポックを進め、2 回目は冪等に何もしない
        assert_eq!(anchor.begin_resync_for_jump(1, Some(42.5)), (1, true));
        assert_eq!(anchor.begin_resync_for_jump(1, Some(99.0)), (1, false));
        assert!((anchor.master_seconds() - 42.5).abs() < 1e-6);

        // 再同期後の初回パケットは target_master_seconds (42.5) 基準へ正規化される
        let (ep1, resumed) = anchor.normalize(500.0).expect("finite pts");
        assert_eq!(ep1, 1);
        assert!((resumed - 42.5).abs() < 1e-6);
        let (_, next) = anchor.normalize(501.25).expect("finite pts");
        assert!((next - 43.75).abs() < 1e-6);

        // 新しい jump_id=2 で再びエポックが進み別タイムラインへ追従する
        assert_eq!(anchor.begin_resync_for_jump(2, Some(60.0)), (2, true));
        let (ep2, jumped) = anchor.normalize(10.0).expect("finite pts");
        assert_eq!(ep2, 2);
        assert!((jumped - 60.0).abs() < 1e-6);
    }

    #[test]
    fn jtl_02_shared_packet_demuxer_jump_to_live_discards_old_packets_and_emits_live_jump() {
        let clip = TempTestFile::new("mkv");
        generate_av_clip(clip.path());
        let input = MediaInput::local(clip.path());

        // ライブ設定の demuxer は旧パケットを破棄し DemuxEvent::LiveJump を配信する
        let anchor = Arc::new(LivePtsAnchor::new(0.0));
        let live = SharedPacketDemuxer::open_with_selection_and_live(
            input.clone(),
            None,
            64 * 1024,
            true,
            true,
            DemuxLiveConfig {
                is_live: true,
                live_pts_anchor: Some(anchor),
            },
        )
        .expect("ライブオープンに成功すること");
        let video_stream = live.demuxer.video_stream().expect("video stream");
        let audio_stream = live.demuxer.audio_stream().expect("audio stream");
        assert!(matches!(video_stream.pop(), Some(DemuxEvent::Packet(_))));
        assert!(matches!(audio_stream.pop(), Some(DemuxEvent::Packet(_))));

        let next_gen = live
            .demuxer
            .jump_to_live(7, 33.5)
            .expect("ライブ復帰に成功すること");
        assert_eq!(next_gen, 1);
        assert_eq!(live.demuxer.generation().load(Ordering::Acquire), 1);

        let video_event = video_stream.pop().expect("video live jump event");
        assert!(matches!(
            video_event,
            DemuxEvent::LiveJump {
                generation: 1,
                jump_id: 7,
                target_master_seconds,
            } if (target_master_seconds - 33.5).abs() < 1e-6
        ));
        let audio_event = audio_stream.pop().expect("audio live jump event");
        assert!(matches!(
            audio_event,
            DemuxEvent::LiveJump {
                generation: 1,
                jump_id: 7,
                target_master_seconds,
            } if (target_master_seconds - 33.5).abs() < 1e-6
        ));
        assert!(matches!(video_stream.pop(), Some(DemuxEvent::Packet(_))));
        live.demuxer.stop();

        // VOD 設定の demuxer ではエラーとなり世代もストリームも破壊しない
        let vod = SharedPacketDemuxer::open_with_selection(input, None, 64 * 1024, true, true)
            .expect("VOD オープンに成功すること");
        let vod_video = vod.demuxer.video_stream().expect("vod video stream");
        assert!(matches!(vod_video.pop(), Some(DemuxEvent::Packet(_))));
        assert!(vod.demuxer.jump_to_live(1, 10.0).is_err());
        assert_eq!(vod.demuxer.generation().load(Ordering::Acquire), 0);
        // エラー後に DemuxEvent::Error でストリームが汚染されていないこと
        assert!(!matches!(vod_video.pop(), Some(DemuxEvent::Error(_))));
        vod.demuxer.stop();
    }

    #[test]
    fn jtl_10_jump_to_live_timeout_aborts_reopen_and_does_not_commit_late_live_jump() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let clip = TempTestFile::new("mkv");
        generate_av_clip(clip.path());
        let payload = std::fs::read(clip.path()).expect("read clip");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let stall_reopen = Arc::new(AtomicBool::new(false));
        let stop_server = Arc::new(AtomicBool::new(false));
        let (reopen_seen_tx, reopen_seen_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let stall_clone = Arc::clone(&stall_reopen);
        let stop_clone = Arc::clone(&stop_server);
        let server_join = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_clone.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                if stall_clone.load(Ordering::Acquire) {
                    let _ = reopen_seen_tx.send(());
                    // タイムアウト発生後に解放された時点で 200 OK を返しても
                    // aborted により遅延 LiveJump がコミットされないことを検証する
                    let _ = release_rx.recv_timeout(Duration::from_secs(3));
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
            }
        });

        let input = MediaInput::remote(
            format!("http://{addr}/live.mkv"),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        let anchor = Arc::new(LivePtsAnchor::new(0.0));
        let live = SharedPacketDemuxer::open_with_selection_and_live(
            input,
            None,
            64 * 1024,
            true,
            true,
            DemuxLiveConfig {
                is_live: true,
                live_pts_anchor: Some(anchor),
            },
        )
        .expect("初期ライブオープンに成功すること");
        let video_stream = live.demuxer.video_stream().expect("video stream");
        assert!(matches!(video_stream.pop(), Some(DemuxEvent::Packet(_))));

        // 次回の reopen_input を停滞させた状態で短いタイムアウト付き jump_to_live を実行する
        stall_reopen.store(true, Ordering::Release);
        let err = live
            .demuxer
            .jump_to_live_with_timeout(1, 30.0, Duration::from_millis(120));
        assert!(err.is_err(), "停滞した reopen_input がタイムアウトすること");
        let _ = reopen_seen_rx.recv_timeout(Duration::from_secs(2));
        // サーバ応答を解放しても、中断済み要求が世代更新や LiveJump をコミットしないこと
        let _ = release_tx.send(());

        // 念のため次回の即時失敗（または停止）まで制御チャネル処理が一巡したことを確認する
        live.demuxer.stop();
        assert_eq!(
            live.demuxer.generation().load(Ordering::Acquire),
            0,
            "タイムアウト後に遅延 LiveJump が世代を進めてはならない"
        );
        while let Some(ev) = video_stream.pop() {
            assert!(
                !matches!(ev, DemuxEvent::LiveJump { .. }),
                "タイムアウト済み要求から DemuxEvent::LiveJump が送出されてはならない"
            );
        }

        stop_server.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server_join.join();
    }

    #[test]
    fn i474_p2_03_ffmpeg_input_options_sets_bounded_reconnect_for_non_hls_remote_only() {
        let non_hls = MediaInput::remote(
            "HTTPS://rr1.googlevideo.com/videoplayback?id=1".to_string(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        let opts = ffmpeg_input_options(&non_hls);
        assert_eq!(opts.get("reconnect"), Some("1"));
        assert_eq!(opts.get("reconnect_on_network_error"), Some("1"));
        assert_eq!(opts.get("reconnect_delay_max"), Some("2"));
        assert_eq!(opts.get("reconnect_max_retries"), Some("2"));
        assert_eq!(opts.get("reconnect_streamed"), None);
        assert_eq!(opts.get("reconnect_at_eof"), None);

        // 明示指定された lavf_options は既定値で上書きしない
        let mut custom_lavf = BTreeMap::new();
        custom_lavf.insert("reconnect_max_retries".to_string(), "0".to_string());
        let overridden = MediaInput::remote(
            "http://127.0.0.1:8080/video.webm".to_string(),
            BTreeMap::new(),
            custom_lavf,
        );
        let overridden_opts = ffmpeg_input_options(&overridden);
        assert_eq!(overridden_opts.get("reconnect_max_retries"), Some("0"));
        assert_eq!(overridden_opts.get("reconnect"), Some("1"));

        // HLS（大文字拡張子・クエリ付きを含む）には自動補完しない
        let hls = MediaInput::remote(
            "https://example.com/live/INDEX.M3U8?token=abc".to_string(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        let hls_opts = ffmpeg_input_options(&hls);
        assert_eq!(hls_opts.get("reconnect"), None);
        assert_eq!(hls_opts.get("reconnect_max_retries"), None);

        // ローカル入力には自動補完しない
        let local = MediaInput::local(Path::new("clip.mkv"));
        let local_opts = ffmpeg_input_options(&local);
        assert_eq!(local_opts.get("reconnect"), None);
    }

    #[test]
    fn i474_p2_04_reconnect_tracker_high_water_progress_reset_and_cap() {
        // VOD: 高水位 + 2.0s 未満の進行ではリセットされず MAX_RECONNECT_EPISODES で止まる
        let mut vod = ReconnectTracker::default();
        assert_eq!(vod.begin_episode(Some(10.0), 0.0), Some(10.0));
        assert_eq!(vod.episodes, 1);
        // 終端付近のような小幅前進（+0.4s）ではリセットしない
        assert!(!vod.note_packet_progress(false, Some(10.4)));
        assert_eq!(vod.episodes, 1);
        // 再接続直後に PTS 未取得（None）で即再切断しても古い fallback(0.0) へ巻き戻らない
        assert_eq!(vod.begin_episode(None, 0.0), Some(10.0));
        assert_eq!(vod.episodes, 2);
        // 上限到達時は開始不可
        assert_eq!(vod.begin_episode(Some(10.8), 0.0), None);
        // 高水位 + 2.0s 以上前進するとリセットされる
        assert!(vod.note_packet_progress(false, Some(12.0)));
        assert_eq!(vod.episodes, 0);
        assert_eq!(vod.high_water_sec, None);

        // Live: 64 パケット読んでも高水位 + 2.0s 未満ならリセットしない（同一破損セグメント再取得対策）
        let mut live = ReconnectTracker::default();
        assert_eq!(live.begin_episode(Some(50.0), 0.0), Some(50.0));
        for _ in 0..RECONNECT_PROGRESS_RESET_PACKETS {
            assert!(!live.note_packet_progress(true, Some(51.5)));
        }
        assert_eq!(live.episodes, 1);
        // 2.0s 超かつ 64 パケット以上ならリセットされる
        assert!(live.note_packet_progress(true, Some(52.0)));
        assert_eq!(live.episodes, 0);

        // PTS 欠損ストリームのみ 64 パケットで代替リセット
        let mut no_pts = ReconnectTracker::default();
        assert_eq!(no_pts.begin_episode(None, 0.0), Some(0.0));
        for _ in 0..(RECONNECT_PROGRESS_RESET_PACKETS - 1) {
            assert!(!no_pts.note_packet_progress(false, None));
        }
        assert!(no_pts.note_packet_progress(false, None));
        assert_eq!(no_pts.episodes, 0);
    }

    #[test]
    fn i474_p2_05_wait_reconnect_backoff_interrupts_within_200ms() {
        let cancel = Arc::new(AtomicBool::new(false));
        let interrupt = Arc::new(AtomicBool::new(false));

        let cancel_trigger = Arc::clone(&cancel);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            cancel_trigger.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let outcome = wait_reconnect_backoff(Duration::from_millis(750), &cancel, &interrupt);
        let elapsed = started.elapsed();
        let _ = trigger.join();
        assert_eq!(outcome, BackoffWaitResult::Cancelled);
        assert!(
            elapsed < Duration::from_millis(200),
            "cancel response exceeded 200ms: {:?}",
            elapsed
        );

        cancel.store(false, Ordering::Release);
        let interrupt_trigger = Arc::clone(&interrupt);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            interrupt_trigger.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let outcome = wait_reconnect_backoff(Duration::from_millis(750), &cancel, &interrupt);
        let elapsed = started.elapsed();
        let _ = trigger.join();
        assert_eq!(outcome, BackoffWaitResult::Interrupted);
        assert!(
            elapsed < Duration::from_millis(200),
            "interrupt response exceeded 200ms: {:?}",
            elapsed
        );
    }

    fn generate_long_av_clip(path: &Path, duration_seconds: f64) {
        let dur = format!("{duration_seconds:.2}");
        let status = Command::new(ffmpeg_executable())
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("color=c=blue:s=64x64:r=10:d={dur}"),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:sample_rate=44100:duration={dur}"),
                "-c:v",
                "libvpx-vp9",
                "-pix_fmt",
                "yuv420p",
                "-deadline",
                "realtime",
                "-cpu-used",
                "8",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(path)
            .status()
            .expect("ffmpeg を実行できること");
        assert!(status.success(), "テスト用映像・音声クリップ生成に失敗");
    }

    #[test]
    fn i474_p2_06_demux_reconnects_after_transient_503_and_aborts_immediately_on_403_and_410() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let clip = TempTestFile::new("mkv");
        generate_long_av_clip(clip.path(), 1.5);
        let payload = std::fs::read(clip.path()).expect("read clip");
        let cut_at = (payload.len() / 3).max(4096).min(payload.len() - 1);

        // (a) 初回途中切断 -> 503 -> 200 OK でバックオフ再接続し EOF まで完走する
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let addr = listener.local_addr().expect("local addr");
            let hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let hits_srv = Arc::clone(&hits);
            let stop_srv = Arc::clone(&stop);
            let payload_srv = payload.clone();
            let server = thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop_srv.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(mut stream) = stream else {
                        break;
                    };
                    let mut buf = [0u8; 2048];
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let _ = stream.read(&mut buf);
                    let req = String::from_utf8_lossy(&buf);
                    let hit = hits_srv.fetch_add(1, Ordering::AcqRel);
                    if hit == 0 {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload_srv.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&payload_srv[..cut_at]);
                        let _ = stream.flush();
                    } else if hit == 1 {
                        let _ = stream.write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        let _ = stream.flush();
                    } else {
                        // Range リクエストがあれば対応し、なければ全量返す
                        let start = req
                            .lines()
                            .find_map(|line| {
                                let lower = line.to_ascii_lowercase();
                                let rest = lower.strip_prefix("range: bytes=")?;
                                rest.split('-').next()?.parse::<usize>().ok()
                            })
                            .unwrap_or(0)
                            .min(payload_srv.len());
                        let slice = &payload_srv[start..];
                        let header = if start > 0 {
                            format!(
                                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                start,
                                payload_srv.len().saturating_sub(1),
                                payload_srv.len(),
                                slice.len()
                            )
                        } else {
                            format!(
                                "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                slice.len()
                            )
                        };
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(slice);
                        let _ = stream.flush();
                    }
                }
            });

            // demux.rs 第 2 段バックオフを直接検証するため FFmpeg 内部 reconnect は無効化する
            let mut lavf = BTreeMap::new();
            lavf.insert("reconnect".to_string(), "0".to_string());
            let input =
                MediaInput::remote(format!("http://{addr}/stream.mkv"), BTreeMap::new(), lavf);
            let opened =
                SharedPacketDemuxer::open_with_selection(input, None, 256 * 1024, true, true)
                    .expect("open remote stream");
            let video = opened.demuxer.video_stream().expect("video stream");
            let audio = opened.demuxer.audio_stream().expect("audio stream");
            let audio_join = thread::spawn(move || {
                while let Some(ev) = audio.pop() {
                    if matches!(ev, DemuxEvent::Eof | DemuxEvent::Error(_)) {
                        break;
                    }
                }
            });
            let mut saw_reconnect = false;
            let mut saw_eof = false;
            loop {
                match video.pop() {
                    Some(DemuxEvent::Reconnect { .. }) => saw_reconnect = true,
                    Some(DemuxEvent::Eof) => {
                        saw_eof = true;
                        break;
                    }
                    Some(DemuxEvent::Error(err)) => {
                        panic!("503 後の再接続で回復せずエラー終了した: {err}");
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            opened.demuxer.stop();
            let _ = audio_join.join();
            stop.store(true, Ordering::Release);
            let _ = std::net::TcpStream::connect(addr);
            let _ = server.join();
            assert!(
                saw_reconnect,
                "503 後のバックオフ再接続で Reconnect が発行されること"
            );
            assert!(saw_eof, "再接続後に EOF まで完走すること");
            assert!(
                hits.load(Ordering::Acquire) >= 3,
                "初回切断 + 503 + 200 の 3 回以上の接続が発生すること"
            );
        }

        // (b) 410 Gone と (c) 403 Forbidden はバックオフ再試行せず 1 回の再オープンで即打ち切る
        for (status_line, label) in [
            ("HTTP/1.1 410 Gone", "410"),
            ("HTTP/1.1 403 Forbidden", "403"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let addr = listener.local_addr().expect("local addr");
            let hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let hits_srv = Arc::clone(&hits);
            let stop_srv = Arc::clone(&stop);
            let payload_srv = payload.clone();
            let status_owned = status_line.to_string();
            let server = thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop_srv.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(mut stream) = stream else {
                        break;
                    };
                    let mut buf = [0u8; 2048];
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let _ = stream.read(&mut buf);
                    let hit = hits_srv.fetch_add(1, Ordering::AcqRel);
                    if hit == 0 {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload_srv.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&payload_srv[..cut_at]);
                        let _ = stream.flush();
                    } else {
                        let response = format!(
                            "{status_owned}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                }
            });

            let fake_sig = ["SECRET", "123"].concat();
            let mut lavf = BTreeMap::new();
            lavf.insert("reconnect".to_string(), "0".to_string());
            let input = MediaInput::remote(
                format!("http://{addr}/stream.mkv?sig={fake_sig}"),
                BTreeMap::new(),
                lavf,
            );
            let opened =
                SharedPacketDemuxer::open_with_selection(input, None, 256 * 1024, true, true)
                    .expect("open remote stream");
            let video = opened.demuxer.video_stream().expect("video stream");
            let audio = opened.demuxer.audio_stream().expect("audio stream");
            let audio_join = thread::spawn(move || {
                while let Some(ev) = audio.pop() {
                    if matches!(ev, DemuxEvent::Eof | DemuxEvent::Error(_)) {
                        break;
                    }
                }
            });
            let mut error_message = None;
            loop {
                match video.pop() {
                    Some(DemuxEvent::Error(err)) => {
                        error_message = Some(err);
                        break;
                    }
                    Some(DemuxEvent::Eof) | None => break,
                    Some(_) => {}
                }
            }
            opened.demuxer.stop();
            let _ = audio_join.join();
            stop.store(true, Ordering::Release);
            let _ = std::net::TcpStream::connect(addr);
            let _ = server.join();
            let error_message = error_message
                .unwrap_or_else(|| panic!("HTTP {label} で DemuxEvent::Error が送出されること"));
            assert!(
                !error_message.contains(&fake_sig),
                "エラー文言に秘密情報が漏洩していないこと: {error_message}"
            );
            assert!(
                !error_message.contains("回試行"),
                "HTTP {label} は 3 回バックオフ完走せず即打ち切りされること: {error_message}"
            );
            assert_eq!(
                hits.load(Ordering::Acquire),
                2,
                "HTTP {label} は初回接続 + 1 回目の再オープンのみで打ち切られること"
            );
        }
    }

    #[test]
    fn i474_p2_07_demux_stop_during_reconnect_backoff_completes_within_200ms() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let clip = TempTestFile::new("mkv");
        generate_long_av_clip(clip.path(), 1.5);
        let payload = std::fs::read(clip.path()).expect("read clip");
        let cut_at = (payload.len() / 3).max(4096).min(payload.len() - 1);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (retry_hit_tx, retry_hit_rx) = mpsc::channel::<usize>();
        let hits_srv = Arc::clone(&hits);
        let stop_srv = Arc::clone(&stop);
        let payload_srv = payload.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_srv.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = stream.read(&mut buf);
                let hit = hits_srv.fetch_add(1, Ordering::AcqRel);
                if hit == 0 {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: none\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_srv.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&payload_srv[..cut_at]);
                    let _ = stream.flush();
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = stream.flush();
                    let _ = retry_hit_tx.send(hit);
                }
            }
        });

        let mut lavf = BTreeMap::new();
        lavf.insert("reconnect".to_string(), "0".to_string());
        lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
        let input = MediaInput::remote(format!("http://{addr}/stream.mkv"), BTreeMap::new(), lavf);
        let opened = SharedPacketDemuxer::open_with_selection(input, None, 256 * 1024, true, true)
            .expect("open remote stream");
        let video = opened.demuxer.video_stream().expect("video stream");
        let audio = opened.demuxer.audio_stream().expect("audio stream");
        let drain_video = thread::spawn(move || while video.pop().is_some() {});
        let drain_audio = thread::spawn(move || while audio.pop().is_some() {});

        // 2 回目の 503（250ms バックオフ後 -> 次は 750ms バックオフ待機へ入る）を確実に待つ
        assert_eq!(
            retry_hit_rx.recv_timeout(Duration::from_secs(3)),
            Ok(1),
            "1 回目の再接続試行 (0ms) が到達すること"
        );
        assert_eq!(
            retry_hit_rx.recv_timeout(Duration::from_secs(3)),
            Ok(2),
            "2 回目の再接続試行 (250ms) が到達すること"
        );
        let started = Instant::now();
        opened.demuxer.stop();
        let elapsed = started.elapsed();

        let _ = drain_video.join();
        let _ = drain_audio.join();
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();

        assert!(
            elapsed < Duration::from_millis(200),
            "750ms バックオフ待機中の stop() が 200ms 以内に完了すること: {:?}",
            elapsed
        );
    }

    #[test]
    fn i474_r1_01_pop_control_or_wait_retains_packet_budget_and_wakes_on_seek_or_close() {
        let shared = Arc::new(SharedPacketMemory::new(16 * 1024));
        let stream = Arc::new(DemuxPacketStream::new(Arc::clone(&shared), None));
        let cancel = Arc::new(AtomicBool::new(false));
        let interrupt = AtomicBool::new(false);

        assert!(stream.push_packet(Packet::new(1024), &cancel, &interrupt, None));
        assert!(stream.push_packet(Packet::new(1024), &cancel, &interrupt, None));
        let used_before = stream.inner.lock().unwrap().used_bytes;
        assert!(used_before >= 2048);

        // 先頭が Packet の間は消費せず、clear + Seek 投入で即座に Seek を受け取る
        let stream_waiter = Arc::clone(&stream);
        let cancel_waiter = Arc::clone(&cancel);
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let ev = stream_waiter.pop_control_or_wait(&cancel_waiter);
            let _ = done_tx.send(ev);
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "先頭が Packet の間は pop_control_or_wait がパケットを消費してはならない"
        );
        assert_eq!(
            stream.inner.lock().unwrap().used_bytes,
            used_before,
            "待機中にパケットメモリ予算が解放されてはならない"
        );

        stream.clear();
        stream.push_control(DemuxEvent::Seek {
            target_seconds: 15.0,
            generation: 2,
            cache_leading_frames: false,
        });
        let received = done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("Seek 制御イベントで起床すること");
        assert!(matches!(
            received,
            Some(DemuxEvent::Seek {
                target_seconds,
                generation: 2,
                ..
            }) if (target_seconds - 15.0).abs() < 1e-6
        ));
        let _ = waiter.join();

        // close() で即 None を返す
        assert!(stream.push_packet(Packet::new(512), &cancel, &interrupt, None));
        let stream_close = Arc::clone(&stream);
        let cancel_close = Arc::clone(&cancel);
        let closer = thread::spawn(move || stream_close.pop_control_or_wait(&cancel_close));
        stream.close();
        assert!(closer.join().unwrap().is_none());
    }

    #[test]
    fn i474_r1_02_failed_seek_after_backoff_interrupt_clears_needs_reopen_without_duplicate_error()
    {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let clip = TempTestFile::new("flv");
        let status = Command::new(ffmpeg_executable())
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64:r=10:d=3.0",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=3.0",
                "-c:v",
                "flv1",
                "-c:a",
                "aac",
            ])
            .arg(clip.path())
            .status()
            .expect("ffmpeg を実行できること");
        assert!(status.success(), "テスト用 flv クリップ生成に失敗");
        let payload = std::fs::read(clip.path()).expect("read clip");
        let cut_at = (payload.len() / 3).max(4096).min(payload.len() - 1);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (retry_hit_tx, retry_hit_rx) = mpsc::channel::<usize>();
        let hits_srv = Arc::clone(&hits);
        let stop_srv = Arc::clone(&stop);
        let payload_srv = payload.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_srv.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = stream.read(&mut buf);
                let hit = hits_srv.fetch_add(1, Ordering::AcqRel);
                if hit == 0 {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: none\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_srv.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&payload_srv[..cut_at]);
                    let _ = stream.flush();
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = stream.flush();
                    let _ = retry_hit_tx.send(hit);
                }
            }
        });

        let mut lavf = BTreeMap::new();
        lavf.insert("reconnect".to_string(), "0".to_string());
        lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
        lavf.insert("seekable".to_string(), "0".to_string());
        let input = MediaInput::remote(format!("http://{addr}/stream.flv"), BTreeMap::new(), lavf);
        let opened = SharedPacketDemuxer::open_with_selection(input, None, 256 * 1024, true, true)
            .expect("open remote stream");
        let video = opened.demuxer.video_stream().expect("video stream");
        let audio = opened.demuxer.audio_stream().expect("audio stream");
        let audio_errors = Arc::new(AtomicUsize::new(0));
        let audio_errors_bg = Arc::clone(&audio_errors);
        let drain_video = thread::spawn(move || while video.pop().is_some() {});
        let drain_audio = thread::spawn(move || {
            while let Some(ev) = audio.pop() {
                if matches!(ev, DemuxEvent::Error(_)) {
                    audio_errors_bg.fetch_add(1, Ordering::AcqRel);
                }
            }
        });

        // 2 回目の 503（250ms 後の試行）到達を待ち、750ms バックオフ中に seek() を発行する
        assert_eq!(retry_hit_rx.recv_timeout(Duration::from_secs(3)), Ok(1));
        assert_eq!(retry_hit_rx.recv_timeout(Duration::from_secs(3)), Ok(2));

        // seekable=0 の FLV では perform_seek が失敗し、続く reopen_input も 503 で失敗して Seek 失敗分岐へ到達する。
        let seek_err = opened.demuxer.seek(2.5);
        assert!(seek_err.is_err(), "503 継続中の seek() はエラーになること");
        let hits_after_seek = hits.load(Ordering::Acquire);

        // VOD に対する jump_to_live を同期バリアとして使い、demux スレッドの次周回完了を確定させる
        assert!(opened.demuxer.jump_to_live(1, 0.0).is_err());
        assert_eq!(
            hits.load(Ordering::Acquire),
            hits_after_seek,
            "Seek 失敗後に needs_reopen が残留して旧位置へ追加 HTTP 再接続してはならない"
        );

        // `stop()` はキュー内の未読イベントを drain して破棄するため、
        // 先に drain_audio スレッドが Seek 失敗の DemuxEvent::Error を受領完了するのを待つ。
        let error_deadline = Instant::now() + Duration::from_secs(2);
        while audio_errors.load(Ordering::Acquire) == 0 && Instant::now() < error_deadline {
            thread::yield_now();
        }
        opened.demuxer.stop();
        let _ = drain_video.join();
        let _ = drain_audio.join();
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();

        assert_eq!(
            audio_errors.load(Ordering::Acquire),
            1,
            "Seek 失敗時の DemuxEvent::Error が二重送出されてはならない"
        );
    }

    #[test]
    fn i482_dmx_01_is_premature_remote_eof_boundaries() {
        // ローカル入力・ライブ・短尺・非有限値は対象外
        assert!(!is_premature_remote_eof(false, false, 60.0, 10.0));
        assert!(!is_premature_remote_eof(true, true, 60.0, 10.0));
        assert!(!is_premature_remote_eof(true, false, 5.0, 1.0));
        assert!(!is_premature_remote_eof(true, false, 4.9, 0.0));
        assert!(!is_premature_remote_eof(true, false, f64::NAN, 1.0));
        assert!(!is_premature_remote_eof(true, false, f64::INFINITY, 1.0));
        assert!(!is_premature_remote_eof(true, false, 60.0, f64::NAN));
        // duration - 3.0s 境界の前後
        assert!(is_premature_remote_eof(true, false, 10.0, 6.99));
        assert!(!is_premature_remote_eof(true, false, 10.0, 7.0));
        assert!(!is_premature_remote_eof(true, false, 10.0, 9.5));
        assert!(is_premature_remote_eof(true, false, 5.1, 2.0));
        assert!(!is_premature_remote_eof(true, false, 5.1, 2.1));
    }

    fn generate_short_audio_in_long_container_clip(
        path: &Path,
        video_duration: f64,
        audio_duration: f64,
    ) {
        let v_dur = format!("{video_duration:.2}");
        let a_dur = format!("{audio_duration:.2}");
        let status = Command::new(ffmpeg_executable())
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("color=c=blue:s=64x64:r=10:d={v_dur}"),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:sample_rate=44100:duration={a_dur}"),
                "-c:v",
                "libvpx-vp9",
                "-pix_fmt",
                "yuv420p",
                "-deadline",
                "realtime",
                "-cpu-used",
                "8",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
            ])
            .arg(path)
            .status()
            .expect("ffmpeg を実行できること");
        assert!(
            status.success(),
            "短尺音声入りテストクリップ生成に失敗しました"
        );
    }

    fn read_http_request_for_test(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;

        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut request = Vec::new();
        let mut chunk = [0u8; 1024];
        while request.len() < 16_384 {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    request.extend_from_slice(&chunk[..count]);
                    if request.windows(4).any(|part| part == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    fn finish_http_stream_for_test(stream: &mut std::net::TcpStream) {
        use std::io::{Read, Write};
        use std::net::Shutdown;

        let _ = stream.flush();
        let _ = stream.shutdown(Shutdown::Write);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
        let mut chunk = [0u8; 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    fn write_mkv_range_response_for_test(
        stream: &mut std::net::TcpStream,
        req: &str,
        payload: &[u8],
    ) {
        use std::io::Write;

        let start = req
            .lines()
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                let rest = lower.strip_prefix("range: bytes=")?;
                rest.split('-').next()?.parse::<usize>().ok()
            })
            .unwrap_or(0)
            .min(payload.len());
        let slice = &payload[start..];
        let header = if start > 0 {
            format!(
                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                start,
                payload.len().saturating_sub(1),
                payload.len(),
                slice.len()
            )
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                slice.len()
            )
        };
        if stream.write_all(header.as_bytes()).is_ok() {
            let _ = stream.write_all(slice);
        }
        finish_http_stream_for_test(stream);
    }

    fn spawn_loopback_http_server_for_test<F>(
        handler: F,
    ) -> (
        std::net::SocketAddr,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<AtomicBool>,
        JoinHandle<()>,
    )
    where
        F: Fn(usize, &str, &mut std::net::TcpStream) + Send + Sync + 'static,
    {
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_srv = Arc::clone(&hits);
        let stop_srv = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let server = thread::spawn(move || {
            let mut workers = Vec::new();
            for stream in listener.incoming() {
                if stop_srv.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                let hit = hits_srv.fetch_add(1, Ordering::AcqRel);
                let handler = Arc::clone(&handler);
                workers.push(thread::spawn(move || {
                    let req = read_http_request_for_test(&mut stream);
                    handler(hit, &req, &mut stream);
                }));
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
        (addr, hits, stop, server)
    }

    #[test]
    fn i482_dmx_02_remote_premature_eof_reconnects_and_completes_stream() {
        use std::io::Write;

        let clip = TempTestFile::new("mkv");
        generate_long_av_clip(clip.path(), 8.0);
        let payload = Arc::new(std::fs::read(clip.path()).expect("read clip"));
        let cut_at = (payload.len() / 3).max(8192).min(payload.len() - 1);

        let payload_srv = Arc::clone(&payload);
        let (addr, hits, stop, server) = spawn_loopback_http_server_for_test(
            move |hit, req, stream| {
                if hit == 0 {
                    // Content-Length を省いて途中バイトで正常 TCP FIN を返し、
                    // FFmpeg に premature EOF (AVERROR_EOF) を返させる。
                    let header =
                        "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nConnection: close\r\n\r\n";
                    if stream.write_all(header.as_bytes()).is_ok() {
                        let _ = stream.write_all(&payload_srv[..cut_at]);
                    }
                    finish_http_stream_for_test(stream);
                } else {
                    write_mkv_range_response_for_test(stream, req, &payload_srv);
                }
            },
        );

        let mut lavf = BTreeMap::new();
        lavf.insert("reconnect".to_string(), "0".to_string());
        lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
        let input = MediaInput::remote(format!("http://{addr}/stream.mkv"), BTreeMap::new(), lavf);
        let opened = SharedPacketDemuxer::open_with_selection(input, None, 512 * 1024, true, true)
            .expect("open remote stream");
        assert!(
            opened.duration_seconds > PREMATURE_EOF_MIN_DURATION_SECONDS,
            "テストクリップ尺が 5 秒超であること: {}",
            opened.duration_seconds
        );
        let video = opened.demuxer.video_stream().expect("video stream");
        let audio = opened.demuxer.audio_stream().expect("audio stream");
        let audio_join = thread::spawn(move || {
            let mut audio_errors = Vec::new();
            while let Some(ev) = audio.pop() {
                match ev {
                    DemuxEvent::Eof => break,
                    DemuxEvent::Error(err) => {
                        audio_errors.push(err);
                        break;
                    }
                    _ => {}
                }
            }
            audio_errors
        });

        let mut saw_reconnect = false;
        let mut saw_eof = false;
        let mut packets_after_reconnect = 0usize;
        let mut max_pts_seconds = 0.0_f64;
        let v_tb = opened.video.expect("video info").time_base;
        loop {
            match video.pop() {
                Some(DemuxEvent::Packet(pkt)) => {
                    if let Some(pts) = pkt.pts() {
                        max_pts_seconds = max_pts_seconds.max(pts as f64 * f64::from(v_tb));
                    }
                    if saw_reconnect {
                        packets_after_reconnect += 1;
                    }
                }
                Some(DemuxEvent::Reconnect { .. }) => saw_reconnect = true,
                Some(DemuxEvent::Eof) => {
                    saw_eof = true;
                    break;
                }
                Some(DemuxEvent::Error(err)) => {
                    panic!("premature EOF 後の再接続でエラー終了した: {err}");
                }
                Some(_) => {}
                None => break,
            }
        }
        opened.demuxer.stop();
        let audio_errors = audio_join.join().expect("audio drain join");
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();

        assert!(
            audio_errors.is_empty(),
            "音声側エラーなし: {audio_errors:?}"
        );
        assert!(saw_reconnect, "premature EOF で Reconnect が発行されること");
        assert!(saw_eof, "再接続後に真の EOF まで完走すること");
        assert!(
            packets_after_reconnect > 0,
            "再接続後に後半パケットを読み切ること"
        );
        assert!(
            max_pts_seconds >= opened.duration_seconds - PREMATURE_EOF_MARGIN_SECONDS,
            "終端付近まで読み切ること: max_pts={max_pts_seconds}, duration={}",
            opened.duration_seconds
        );
        assert!(hits.load(Ordering::Acquire) >= 2);
    }

    #[test]
    fn i482_dmx_03_short_track_recheck_confirms_true_eof_without_error() {
        // コンテナ尺 8.0s に対し音声トラック実データが 2.5s で終わる短尺トラックを模す
        let clip = TempTestFile::new("mkv");
        generate_short_audio_in_long_container_clip(clip.path(), 8.0, 2.5);
        let payload = Arc::new(std::fs::read(clip.path()).expect("read short-audio clip"));

        let payload_srv = Arc::clone(&payload);
        let (addr, hits, stop, server) =
            spawn_loopback_http_server_for_test(move |_hit, req, stream| {
                write_mkv_range_response_for_test(stream, req, &payload_srv);
            });

        let mut lavf = BTreeMap::new();
        lavf.insert("reconnect".to_string(), "0".to_string());
        lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
        let input = MediaInput::remote(format!("http://{addr}/short.mkv"), BTreeMap::new(), lavf);
        // 音声ストリームのみ選択して開く（コンテナ尺 8s に対し音声は 2.5s で終わる）
        let opened = SharedPacketDemuxer::open_with_selection(input, None, 512 * 1024, false, true)
            .expect("open short audio stream");
        assert!(opened.duration_seconds > PREMATURE_EOF_MIN_DURATION_SECONDS);
        let audio = opened.demuxer.audio_stream().expect("audio stream");
        let mut saw_reconnect = false;
        let mut saw_eof = false;
        loop {
            match audio.pop() {
                Some(DemuxEvent::Reconnect { .. }) => saw_reconnect = true,
                Some(DemuxEvent::Eof) => {
                    saw_eof = true;
                    break;
                }
                Some(DemuxEvent::Error(err)) => {
                    panic!("真の短尺トラックがエラー終了してはならない: {err}");
                }
                Some(_) => {}
                None => break,
            }
        }
        opened.demuxer.stop();
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();

        assert!(
            saw_reconnect,
            "1 回目の途中 EOF で再確認再接続が行われること"
        );
        assert!(
            saw_eof,
            "再確認後に真の短尺終端として正常 EOF が確定すること"
        );
        // 再確認 1 回で終了し、エピソード上限まで無駄な再接続を繰り返さないこと
        assert!(
            hits.load(Ordering::Acquire) <= 4,
            "過剰な再接続ループが起きていないこと: hits={}",
            hits.load(Ordering::Acquire)
        );
    }

    #[test]
    fn i482_dmx_04_premature_eof_reopen_403_promotes_immediately_to_error() {
        use std::io::Write;

        let clip = TempTestFile::new("mkv");
        generate_long_av_clip(clip.path(), 8.0);
        let payload = Arc::new(std::fs::read(clip.path()).expect("read clip"));
        let cut_at = (payload.len() / 3).max(8192).min(payload.len() - 1);

        let payload_srv = Arc::clone(&payload);
        let (addr, hits, stop, server) = spawn_loopback_http_server_for_test(
            move |hit, _req, stream| {
                if hit == 0 {
                    let header =
                        "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nConnection: close\r\n\r\n";
                    if stream.write_all(header.as_bytes()).is_ok() {
                        let _ = stream.write_all(&payload_srv[..cut_at]);
                    }
                    finish_http_stream_for_test(stream);
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    finish_http_stream_for_test(stream);
                }
            },
        );

        let mut lavf = BTreeMap::new();
        lavf.insert("reconnect".to_string(), "0".to_string());
        lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
        let input = MediaInput::remote(format!("http://{addr}/stream.mkv"), BTreeMap::new(), lavf);
        let opened = SharedPacketDemuxer::open_with_selection(input, None, 512 * 1024, true, true)
            .expect("open remote stream");
        let video = opened.demuxer.video_stream().expect("video stream");
        let audio = opened.demuxer.audio_stream().expect("audio stream");
        let audio_join = thread::spawn(move || {
            while let Some(ev) = audio.pop() {
                if matches!(ev, DemuxEvent::Eof | DemuxEvent::Error(_)) {
                    break;
                }
            }
        });

        let mut observed_error = None;
        loop {
            match video.pop() {
                Some(DemuxEvent::Error(err)) => {
                    observed_error = Some(err);
                    break;
                }
                Some(DemuxEvent::Eof) => {
                    panic!("403 再オープン失敗が正常 EOF として握りつぶされてはならない");
                }
                Some(_) => {}
                None => break,
            }
        }
        opened.demuxer.stop();
        let _ = audio_join.join();
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();

        let err = observed_error.expect("403 が DemuxEvent::Error へ昇格すること");
        assert!(
            err.to_ascii_lowercase().contains("403")
                || err.to_ascii_lowercase().contains("forbidden"),
            "403 診断が含まれること: {err}"
        );
        assert_eq!(
            hits.load(Ordering::Acquire),
            2,
            "初回 + 403 の 2 回で即打ち切りすること"
        );
    }

    #[test]
    fn i482_dmx_05_muxed_short_audio_track_confirms_eof_without_spurious_reconnect() {
        // 複合コンテナ（映像 8.0s + 音声 2.5s）を映像・音声の両方で開いたとき、
        // 映像がコンテナ終端まで読めていれば音声短尺で premature EOF を誤検出し
        // 不要な HTTP 再接続を起こさないこと。
        let clip = TempTestFile::new("mkv");
        generate_short_audio_in_long_container_clip(clip.path(), 8.0, 2.5);
        let payload = Arc::new(std::fs::read(clip.path()).expect("read muxed short-audio clip"));

        let payload_srv = Arc::clone(&payload);
        let (addr, hits, stop, server) =
            spawn_loopback_http_server_for_test(move |_hit, req, stream| {
                write_mkv_range_response_for_test(stream, req, &payload_srv);
            });

        let mut lavf = BTreeMap::new();
        lavf.insert("reconnect".to_string(), "0".to_string());
        lavf.insert("reconnect_on_network_error".to_string(), "0".to_string());
        let input = MediaInput::remote(
            format!("http://{addr}/muxed_short_audio.mkv"),
            BTreeMap::new(),
            lavf,
        );
        let opened = SharedPacketDemuxer::open_with_selection(input, None, 512 * 1024, true, true)
            .expect("open muxed stream");
        assert!(opened.duration_seconds > PREMATURE_EOF_MIN_DURATION_SECONDS);
        let video = opened.demuxer.video_stream().expect("video stream");
        let audio = opened.demuxer.audio_stream().expect("audio stream");
        let audio_join = thread::spawn(move || {
            let mut reconnects = 0usize;
            let mut saw_eof = false;
            let mut errors = Vec::new();
            while let Some(ev) = audio.pop() {
                match ev {
                    DemuxEvent::Reconnect { .. } => reconnects += 1,
                    DemuxEvent::Eof => {
                        saw_eof = true;
                        break;
                    }
                    DemuxEvent::Error(err) => {
                        errors.push(err);
                        break;
                    }
                    _ => {}
                }
            }
            (reconnects, saw_eof, errors)
        });

        let mut video_reconnects = 0usize;
        let mut video_eof = false;
        while let Some(ev) = video.pop() {
            match ev {
                DemuxEvent::Reconnect { .. } => video_reconnects += 1,
                DemuxEvent::Eof => {
                    video_eof = true;
                    break;
                }
                DemuxEvent::Error(err) => {
                    panic!("複合コンテナの正常終端でエラー終了してはならない: {err}");
                }
                _ => {}
            }
        }
        let (audio_reconnects, audio_eof, audio_errors) = audio_join.join().expect("audio join");
        opened.demuxer.stop();
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();

        assert!(video_eof, "映像側が正常 EOF に到達すること");
        assert!(audio_eof, "音声側が正常 EOF に到達すること");
        assert!(
            audio_errors.is_empty(),
            "音声側エラーなし: {audio_errors:?}"
        );
        assert_eq!(
            video_reconnects, 0,
            "映像が終端まで読めている複合コンテナで不要な Reconnect が起きないこと"
        );
        assert_eq!(
            audio_reconnects, 0,
            "音声側にも不要な Reconnect が起きないこと"
        );
        assert_eq!(
            hits.load(Ordering::Acquire),
            1,
            "不要な HTTP 再オープンが走らず 1 リクエストで完走すること"
        );
    }

    #[test]
    fn i482_dmx_06_premature_eof_recheck_blocks_progress_reset_for_pts_less_and_asymmetric_mux() {
        // (a) PTS なし入力で再接続後に 64 パケット超を読んでも premature_eof_recheck_pending と
        //     episodes が消去されず無限再接続にならないこと。
        let mut tracker = ReconnectTracker::default();
        assert!(tracker.begin_episode(None, 0.0).is_some());
        tracker.begin_premature_eof_recheck(0.0);
        for _ in 0..(RECONNECT_PROGRESS_RESET_PACKETS + 20) {
            tracker.note_premature_eof_recheck_progress(None);
            assert!(
                !tracker.note_packet_progress(false, None),
                "premature_eof_recheck_pending 中は PTS なし 64 パケット超で回復リセットしてはならない"
            );
        }
        assert!(tracker.premature_eof_recheck_pending);
        assert_eq!(tracker.episodes, 1);

        // (b) 複合コンテナで音声 0.2s・映像 3.0s の非対称短尺終端後、再接続シークで
        //     映像のみ 2.5s (>= 0.2 + 2.0 だが 3.0 + 0.05 未満) が届いても
        //     premature_eof_recheck_pending が消去されないこと。
        let mut mux = ReconnectTracker::default();
        assert_eq!(mux.begin_episode(Some(0.2), 0.2), Some(0.2));
        mux.begin_premature_eof_recheck(3.0);
        mux.note_premature_eof_recheck_progress(Some(2.5));
        assert!(
            !mux.note_packet_progress(false, Some(2.5)),
            "前回 max PTS (3.0s) を超える前に episodes や recheck フラグを消してはならない"
        );
        assert!(mux.premature_eof_recheck_pending);
        assert_eq!(mux.episodes, 1);

        // 真に前回 EOF 位置 (3.0 + 0.05s) を超えた後は recheck が解除され、通常どおり回復リセット可能
        mux.note_premature_eof_recheck_progress(Some(3.2));
        assert!(!mux.premature_eof_recheck_pending);
        assert!(mux.note_packet_progress(false, Some(3.2)));
        assert_eq!(mux.episodes, 0);
    }

    #[test]
    fn player_opt_01_seek_stop_pause_resume_close_1000_stress_no_hang() {
        let dir = tempfile::tempdir().expect("tempdir 作成");
        let clip_path = dir.path().join("stress_seek_stop.mp4");
        generate_av_clip(&clip_path);
        let input = MediaInput::local(&clip_path);

        // 1) 実 SharedPacketDemuxer 上で 1,000 回の seek / pause / resume / stop 連打を検証する。
        //    小さな共有メモリ上限 (4 KiB) を与えて acquire / wait_stream_budget / pop / EOF 待機を網羅する。
        let (done_tx, done_rx) = mpsc::channel();
        let stress_input = input.clone();
        let stress_thread = thread::spawn(move || {
            let mut total_ops = 0_usize;
            for cycle in 0..10_usize {
                let opened = SharedPacketDemuxer::open_with_selection(
                    stress_input.clone(),
                    None,
                    4 * 1024,
                    true,
                    true,
                )
                .expect("demuxer open に成功すること");
                let demuxer = opened.demuxer;
                let video_stream = demuxer.video_stream().expect("video stream");
                let audio_stream = demuxer.audio_stream().expect("audio stream");
                let paused = Arc::new(AtomicBool::new(false));
                let stop_consumers = Arc::new(AtomicBool::new(false));

                let spawn_consumer =
                    |stream: Arc<DemuxPacketStream>,
                     paused_flag: Arc<AtomicBool>,
                     stop_flag: Arc<AtomicBool>| {
                        thread::spawn(move || {
                            while !stop_flag.load(Ordering::Acquire) {
                                if paused_flag.load(Ordering::Acquire) {
                                    thread::yield_now();
                                    continue;
                                }
                                if stream.pop().is_none() {
                                    break;
                                }
                            }
                        })
                    };
                let v_consumer = spawn_consumer(
                    Arc::clone(&video_stream),
                    Arc::clone(&paused),
                    Arc::clone(&stop_consumers),
                );
                let a_consumer = spawn_consumer(
                    Arc::clone(&audio_stream),
                    Arc::clone(&paused),
                    Arc::clone(&stop_consumers),
                );

                for step in 0..100_usize {
                    // pause / resume を交互に切り替え、満杯ブロック状態と消費状態の両方から seek する。
                    paused.store(step % 3 == 0, Ordering::Release);
                    let target = ((step % 5) as f64) * 0.1;
                    demuxer
                        .seek(target)
                        .unwrap_or_else(|e| panic!("cycle={cycle} step={step} seek 失敗: {e}"));
                    total_ops += 1;
                }
                // 偶数サイクルは一時停止（満杯待機）のまま、奇数サイクルは消費再開後に stop() する。
                paused.store(cycle % 2 == 0, Ordering::Release);
                stop_consumers.store(true, Ordering::Release);
                demuxer.stop();
                v_consumer.join().expect("video consumer join");
                a_consumer.join().expect("audio consumer join");
            }
            let _ = done_tx.send(total_ops);
        });

        let completed_seeks = done_rx
            .recv_timeout(Duration::from_secs(45))
            .expect("1,000 回 seek/pause/resume/stop ストレスでハングが発生してはならない");
        stress_thread.join().expect("stress thread panicked");
        assert_eq!(completed_seeks, 1_000);

        // 2) DemuxPacketStream::pop / pop_control_or_wait / wait_stream_budget / SharedPacketMemory::acquire の
        //    1,000 回並行 close / wake / seek 連打で Lost-Wakeup ハング 0 件を確認する。
        for round in 0..1_000_usize {
            let mem = Arc::new(SharedPacketMemory::new(2048));
            let stream = Arc::new(DemuxPacketStream::new(Arc::clone(&mem), Some(2048)));
            let cancel = Arc::new(AtomicBool::new(false));
            let interrupt = Arc::new(AtomicBool::new(false));
            assert!(stream.push_packet(Packet::new(1500), &cancel, &interrupt, None));

            let p_stream = Arc::clone(&stream);
            let p_cancel = Arc::clone(&cancel);
            let p_interrupt = Arc::clone(&interrupt);
            let (prod_tx, prod_rx) = mpsc::channel();
            let producer = thread::spawn(move || {
                let _ = p_stream.push_packet(Packet::new(1500), &p_cancel, &p_interrupt, None);
                let _ = prod_tx.send(());
            });

            let c_stream = Arc::clone(&stream);
            let c_cancel = Arc::clone(&cancel);
            let (cons_tx, cons_rx) = mpsc::channel();
            let consumer = thread::spawn(move || {
                if round % 2 == 0 {
                    let _ = c_stream.pop_control_or_wait(&c_cancel);
                } else {
                    // Packet を消費しつつ空待機に入り、Seek または close での起床を検証する
                    while let Some(ev) = c_stream.pop() {
                        if matches!(ev, DemuxEvent::Seek { .. }) {
                            break;
                        }
                    }
                }
                let _ = cons_tx.send(());
            });

            if round % 3 == 0 {
                // 本番 `run_demux_thread` は単一スレッドで `push_packet` 中断後に
                // `clear()` → `push_control(Seek)` を直列実行するため、先に producer を中断・完了させる。
                interrupt.store(true, Ordering::SeqCst);
                mem.wake();
                stream.wake();
                if prod_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                    cancel.store(true, Ordering::Release);
                    mem.wake();
                    stream.close();
                    let _ = producer.join();
                    let _ = consumer.join();
                    panic!("round={round} producer がハング");
                }
                stream.clear();
                stream.push_control(DemuxEvent::Seek {
                    target_seconds: 1.0,
                    generation: round as u64 + 1,
                    cache_leading_frames: false,
                });
            } else {
                cancel.store(true, Ordering::Release);
                mem.wake();
                stream.close();
                if prod_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                    mem.wake();
                    stream.close();
                    let _ = producer.join();
                    let _ = consumer.join();
                    panic!("round={round} producer がハング");
                }
            }

            if cons_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                cancel.store(true, Ordering::Release);
                mem.wake();
                stream.close();
                let _ = producer.join();
                let _ = consumer.join();
                panic!("round={round} consumer がハング");
            }
            producer.join().unwrap();
            consumer.join().unwrap();
        }
    }

    #[test]
    fn player_opt_01_clear_interrupt_if_no_pending_preserves_interrupt_when_control_pending() {
        let interrupt = AtomicBool::new(true);
        let pending_controls = AtomicUsize::new(1);

        // pending_controls > 0 の間は interrupt を消さず false を返す（再接続・連続シーク割り込み保護）
        assert!(!clear_interrupt_if_no_pending(
            &interrupt,
            &pending_controls
        ));
        assert!(interrupt.load(Ordering::Acquire));

        // pending_controls == 0 になれば安全に interrupt を解除して true を返す
        pending_controls.store(0, Ordering::SeqCst);
        assert!(clear_interrupt_if_no_pending(&interrupt, &pending_controls));
        assert!(!interrupt.load(Ordering::Acquire));
    }

    fn build_i512_reconnect_test_state(
        input: MediaInput,
    ) -> (DemuxThreadState, Arc<DemuxPacketStream>) {
        let memory = Arc::new(SharedPacketMemory::new(64 * 1024));
        let video_stream = Arc::new(DemuxPacketStream::new(memory, None));
        let state = DemuxThreadState {
            input,
            cancel: Arc::new(AtomicBool::new(false)),
            interrupt: Arc::new(AtomicBool::new(false)),
            pending_controls: Arc::new(AtomicUsize::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
            video_stream: Some((0, Arc::clone(&video_stream))),
            audio_stream: None,
            origin_seconds: 0.0,
            duration_seconds: 0.2,
            is_live: false,
            forward_capacity_bytes: 64 * 1024,
            video_time_base: None,
            audio_time_base: None,
            last_seek_target_seconds: Mutex::new(0.0),
            stream_positions: Mutex::new((None, None)),
            after_reopen_for_reconnect_hook: None,
        };
        (state, video_stream)
    }

    #[test]
    fn i512_attempt_reconnect_episode_preserves_interrupt_and_returns_interrupted_on_pending_controls(
    ) {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let clip = TempTestFile::new("mkv");
        generate_av_clip(clip.path());
        let local_input = MediaInput::local(clip.path());

        // ケース 1: cancel=false, interrupt=false, pending_controls=1 のとき
        // reopen 成功後の 2 段ガードで clear_interrupt_if_no_pending が false を返し、
        // Reconnect を配信せず Interrupted を返すこと。
        let (state, video_stream) = build_i512_reconnect_test_state(local_input.clone());
        state.pending_controls.store(1, Ordering::SeqCst);
        let mut ictx = open_media_input_with_interrupts(
            &local_input,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("初期ローカルオープンに成功すること");
        let outcome = attempt_reconnect_episode(&mut ictx, &state, "simulated eof", 0.0, 1);
        assert_eq!(outcome, ReconnectEpisodeOutcome::Interrupted);
        assert!(
            video_stream
                .inner
                .lock()
                .expect("queue lock")
                .events
                .is_empty(),
            "pending_controls > 0 のとき DemuxEvent::Reconnect を配信してはならない"
        );

        // ケース 2: reopen_input_for_reconnect が Ok(reopened) を返す直前に
        // pending_controls.fetch_add(1, SeqCst) と interrupt.store(true, SeqCst) が競合注入された場合、
        // Ok(mut reopened) 分岐の 2 段ガードへ確定到達して Interrupted を返し、
        // interrupt == true を保持したまま Reconnect を配信しないこと。
        let (mut post_reopen_state, post_reopen_video_stream) =
            build_i512_reconnect_test_state(local_input.clone());
        let post_reopen_hook_fired = Arc::new(AtomicBool::new(false));
        let post_reopen_hook_fired_clone = Arc::clone(&post_reopen_hook_fired);
        post_reopen_state.after_reopen_for_reconnect_hook = Some(Arc::new(move |st| {
            st.pending_controls.fetch_add(1, Ordering::SeqCst);
            st.interrupt.store(true, Ordering::SeqCst);
            post_reopen_hook_fired_clone.store(true, Ordering::Release);
        }));
        let mut post_reopen_ictx = open_media_input_with_interrupts(
            &local_input,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("初期ローカルオープンに成功すること");
        let post_reopen_outcome = attempt_reconnect_episode(
            &mut post_reopen_ictx,
            &post_reopen_state,
            "simulated eof",
            0.0,
            1,
        );
        assert!(
            post_reopen_hook_fired.load(Ordering::Acquire),
            "Ok(reopened) 直前フックが発火していること"
        );
        assert_eq!(post_reopen_outcome, ReconnectEpisodeOutcome::Interrupted);
        assert!(
            post_reopen_state.interrupt.load(Ordering::Acquire),
            "Ok(mut reopened) 競合割り込み後に interrupt == true が保持されること"
        );
        assert!(
            post_reopen_video_stream
                .inner
                .lock()
                .expect("queue lock")
                .events
                .is_empty(),
            "Ok(mut reopened) 競合割り込み時に DemuxEvent::Reconnect を配信してはならない"
        );

        // ケース 3: reopen_input_for_reconnect 実行中（HTTP 200 応答送出前）の AVIOInterruptCB 中断検証。
        // 別スレッドから pending_controls.fetch_add(1, SeqCst) と interrupt.store(true, SeqCst) を投入したとき、
        // Err(reopen_failure) 分岐経由でも Interrupted を返し interrupt == true を保持したまま
        // Reconnect を配信しないこと。
        let payload = std::fs::read(clip.path()).expect("read clip");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let stop_server = Arc::new(AtomicBool::new(false));
        let (req_seen_tx, req_seen_rx) = mpsc::channel::<()>();
        let (injected_tx, injected_rx) = mpsc::channel::<()>();

        let remote_input = MediaInput::remote(
            format!("http://{addr}/clip.mkv"),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        let (http_state, http_video_stream) = build_i512_reconnect_test_state(remote_input);
        let injector_pending = Arc::clone(&http_state.pending_controls);
        let injector_interrupt = Arc::clone(&http_state.interrupt);
        let injector_join = thread::spawn(move || {
            if req_seen_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                injector_pending.fetch_add(1, Ordering::SeqCst);
                injector_interrupt.store(true, Ordering::SeqCst);
                let _ = injected_tx.send(());
                return true;
            }
            false
        });

        let stop_clone = Arc::clone(&stop_server);
        let server_join = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                if stop_clone.load(Ordering::Acquire) {
                    return;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                let _ = req_seen_tx.send(());
                let _ = injected_rx.recv_timeout(Duration::from_secs(5));
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
            }
        });

        let mut http_ictx = open_media_input_with_interrupts(
            &local_input,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("初期オープンに成功すること");
        let http_outcome =
            attempt_reconnect_episode(&mut http_ictx, &http_state, "simulated http eof", 0.0, 1);

        stop_server.store(true, Ordering::Release);
        let _ = TcpStream::connect(addr);
        server_join.join().expect("server thread join");
        assert!(
            injector_join.join().expect("injector thread join"),
            "HTTP サーバ受信後に pending_controls/interrupt 競合注入が発火していること"
        );

        assert_eq!(http_outcome, ReconnectEpisodeOutcome::Interrupted);
        assert!(
            http_state.interrupt.load(Ordering::Acquire),
            "競合割り込み後に interrupt == true が保持されること"
        );
        assert!(
            http_video_stream
                .inner
                .lock()
                .expect("queue lock")
                .events
                .is_empty(),
            "競合割り込み時に DemuxEvent::Reconnect を配信してはならない"
        );
    }

    #[test]
    fn i512_attempt_reconnect_episode_respects_standalone_interrupt_and_succeeds_when_clear() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let clip = TempTestFile::new("mkv");
        generate_av_clip(clip.path());
        let local_input = MediaInput::local(clip.path());

        // ケース 1: pending_controls=0, interrupt=true, cancel=false（事前設定時）
        // wait_reconnect_backoff で単独 interrupt を検知し、true のまま Interrupted を返すこと。
        let (state_interrupted, video_interrupted) =
            build_i512_reconnect_test_state(local_input.clone());
        state_interrupted.interrupt.store(true, Ordering::SeqCst);
        let mut ictx_interrupted = open_media_input_with_interrupts(
            &local_input,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("初期オープンに成功すること");
        let outcome_interrupted = attempt_reconnect_episode(
            &mut ictx_interrupted,
            &state_interrupted,
            "simulated eof",
            0.0,
            1,
        );
        assert_eq!(outcome_interrupted, ReconnectEpisodeOutcome::Interrupted);
        assert!(
            state_interrupted.interrupt.load(Ordering::Acquire),
            "単独 interrupt は解除されず true のまま維持されること"
        );
        assert!(
            video_interrupted
                .inner
                .lock()
                .expect("queue lock")
                .events
                .is_empty(),
            "単独 interrupt 時に DemuxEvent::Reconnect を配信してはならない"
        );

        // ケース 2: reopen_input_for_reconnect が Ok(reopened) を返す直前に
        // pending_controls=0 のまま単独 interrupt=true が投入された場合、
        // Ok(mut reopened) 分岐の 2 段ガード前段（state.interrupt.load(Ordering::Acquire)）へ確定到達し、
        // Interrupted を返して interrupt == true を維持すること（単純置換退行防止）。
        let (mut post_reopen_state, post_reopen_video) =
            build_i512_reconnect_test_state(local_input.clone());
        let post_reopen_hook_fired = Arc::new(AtomicBool::new(false));
        let post_reopen_hook_fired_clone = Arc::clone(&post_reopen_hook_fired);
        post_reopen_state.after_reopen_for_reconnect_hook = Some(Arc::new(move |st| {
            st.interrupt.store(true, Ordering::SeqCst);
            post_reopen_hook_fired_clone.store(true, Ordering::Release);
        }));
        let mut post_reopen_ictx = open_media_input_with_interrupts(
            &local_input,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("初期オープンに成功すること");
        let post_reopen_outcome = attempt_reconnect_episode(
            &mut post_reopen_ictx,
            &post_reopen_state,
            "simulated eof",
            0.0,
            1,
        );
        assert!(
            post_reopen_hook_fired.load(Ordering::Acquire),
            "Ok(reopened) 直前フックが発火していること"
        );
        assert_eq!(post_reopen_outcome, ReconnectEpisodeOutcome::Interrupted);
        assert!(
            post_reopen_state.interrupt.load(Ordering::Acquire),
            "Ok(mut reopened) 分岐の単独 interrupt が解除されず true のまま維持されること"
        );
        assert!(
            post_reopen_video
                .inner
                .lock()
                .expect("queue lock")
                .events
                .is_empty(),
            "Ok(mut reopened) 分岐の単独 interrupt 時に DemuxEvent::Reconnect を配信してはならない"
        );

        // ケース 3: reopen_input_for_reconnect 実行中（HTTP 200 応答送出前）の AVIOInterruptCB 中断検証。
        // pending_controls=0 のまま単独 interrupt=true が投入された場合、
        // Err(reopen_failure) 分岐経由でも Interrupted を返し interrupt == true を維持すること。
        let payload = std::fs::read(clip.path()).expect("read clip");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let stop_server = Arc::new(AtomicBool::new(false));
        let (req_seen_tx, req_seen_rx) = mpsc::channel::<()>();
        let (injected_tx, injected_rx) = mpsc::channel::<()>();

        let remote_input = MediaInput::remote(
            format!("http://{addr}/standalone-interrupt.mkv"),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        let (http_state, http_video_stream) = build_i512_reconnect_test_state(remote_input);
        let injector_interrupt = Arc::clone(&http_state.interrupt);
        let injector_join = thread::spawn(move || {
            if req_seen_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                injector_interrupt.store(true, Ordering::SeqCst);
                let _ = injected_tx.send(());
                return true;
            }
            false
        });

        let stop_clone = Arc::clone(&stop_server);
        let server_join = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                if stop_clone.load(Ordering::Acquire) {
                    return;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                let _ = req_seen_tx.send(());
                let _ = injected_rx.recv_timeout(Duration::from_secs(5));
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
            }
        });

        let mut http_ictx = open_media_input_with_interrupts(
            &local_input,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("初期オープンに成功すること");
        let http_outcome =
            attempt_reconnect_episode(&mut http_ictx, &http_state, "simulated http eof", 0.0, 1);

        stop_server.store(true, Ordering::Release);
        let _ = TcpStream::connect(addr);
        server_join.join().expect("server thread join");
        assert!(
            injector_join.join().expect("injector thread join"),
            "HTTP サーバ受信後に単独 interrupt 注入が発火していること"
        );

        assert_eq!(http_outcome, ReconnectEpisodeOutcome::Interrupted);
        assert!(
            http_state.interrupt.load(Ordering::Acquire),
            "reopen 中の単独 interrupt も解除されず true のまま維持されること"
        );
        assert!(
            http_video_stream
                .inner
                .lock()
                .expect("queue lock")
                .events
                .is_empty(),
            "reopen 中の単独 interrupt 時に DemuxEvent::Reconnect を配信してはならない"
        );

        // ケース 4: pending_controls=0, interrupt=false, cancel=false の正常再接続
        let (state_clear, video_clear) = build_i512_reconnect_test_state(local_input.clone());
        let mut ictx_clear = open_media_input_with_interrupts(
            &local_input,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("初期オープンに成功すること");
        let outcome_clear =
            attempt_reconnect_episode(&mut ictx_clear, &state_clear, "simulated eof", 0.0, 1);
        assert_eq!(outcome_clear, ReconnectEpisodeOutcome::Reconnected);
        assert!(
            !state_clear.interrupt.load(Ordering::Acquire),
            "正常再接続後は interrupt が false であること"
        );
        assert!(
            matches!(
                video_clear.pop(),
                Some(DemuxEvent::Reconnect {
                    discard_before_seconds: Some(_)
                })
            ),
            "正常再接続時に DemuxEvent::Reconnect が配信されること"
        );
        assert!(
            video_clear
                .inner
                .lock()
                .expect("queue lock")
                .events
                .is_empty(),
            "正常再接続時の配信イベントは DemuxEvent::Reconnect 1 件のみであること"
        );
    }
}
