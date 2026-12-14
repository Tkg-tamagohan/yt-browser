use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ffmpeg::format::context::Input;
use ffmpeg::media::Type;
use ffmpeg::Packet;
use ffmpeg_next as ffmpeg;

use crate::error::{is_http_forbidden_message, YtbError};
use crate::model::{normalized_sample_aspect_ratio, MediaInput, StreamSource};

pub const DEFAULT_DEMUXER_MAX_BYTES: usize = 48 * 1024 * 1024;
pub const AUDIO_SUB_CAPACITY_MAX_BYTES: usize = 2 * 1024 * 1024;
const PACKET_ACCOUNTING_OVERHEAD: usize = 256;
const OVERFLOW_EXTRA_BYTES: usize = 4 * 1024 * 1024;
const AV_TIME_BASE_SECONDS: f64 = 1_000_000.0;

/// 分離音声ストリームの既定メモリ上限を算出する。
pub(crate) fn audio_stream_sub_capacity(forward_capacity_bytes: usize) -> usize {
    AUDIO_SUB_CAPACITY_MAX_BYTES
        .min((forward_capacity_bytes / 8).max(64 * 1024))
        .min((forward_capacity_bytes / 2).max(1))
        .max(1)
}

/// `load-manifest` の直接ストリームが HLS かどうかを判定する。
fn is_hls_stream_source(source: &StreamSource) -> bool {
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

/// `load-manifest` 由来の直接 HTTP/HTTPS ストリーム向けに低遅延プローブ設定を補完する。
/// 利用者や起動引数から `lavf_options` で明示指定済みのキーは上書きしない。
pub(crate) fn apply_direct_manifest_probe_options(
    lavf_options: &mut BTreeMap<String, String>,
    source: &StreamSource,
    want_video: bool,
    want_audio: bool,
) {
    let is_remote = source.url.starts_with("https://") || source.url.starts_with("http://");
    if !is_remote || is_hls_stream_source(source) {
        return;
    }
    lavf_options
        .entry("tcp_nodelay".to_string())
        .or_insert_with(|| "1".to_string());
    lavf_options
        .entry("fpsprobesize".to_string())
        .or_insert_with(|| "0".to_string());
    match (want_video, want_audio) {
        (false, true) => {
            lavf_options
                .entry("probesize".to_string())
                .or_insert_with(|| "131072".to_string());
            lavf_options
                .entry("analyzeduration".to_string())
                .or_insert_with(|| "200000".to_string());
        }
        (true, false) => {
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
        _ => {}
    }
}

/// FFmpeg の入力オプションを構築する。
/// HTTP ヘッダは signed URL と cookie を保護するためログへ出さず、AVOption へだけ渡す。
pub fn ffmpeg_input_options(input: &MediaInput) -> ffmpeg::Dictionary<'_> {
    let mut options = ffmpeg::Dictionary::new();
    let is_remote = input.location.starts_with("http://") || input.location.starts_with("https://");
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

fn open_media_input_with_interrupts(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_interrupt_and_dictionary(
        &path,
        move || cancel.load(Ordering::Acquire) || interrupt.load(Ordering::Acquire),
        options,
    )?)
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
                let stream_sar = unsafe { (*stream.as_ptr()).sample_aspect_ratio };
                let stream_sar = normalized_sample_aspect_ratio(
                    u32::try_from(stream_sar.num).unwrap_or(0),
                    u32::try_from(stream_sar.den).unwrap_or(0),
                );
                if stream_sar != (1, 1) {
                    stream_sar
                } else {
                    let parameters = stream.parameters();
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
            let timeout = Duration::from_millis(50);
            let (next_guard, _) = self
                .available
                .wait_timeout(guard, timeout)
                .expect("packet memory poisoned");
            guard = next_guard;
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
            let (next_guard, _) = self
                .space_available
                .wait_timeout(inner, Duration::from_millis(50))
                .expect("packet queue poisoned");
            inner = next_guard;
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
            let timeout = Duration::from_millis(100);
            let (next_guard, _) = self
                .woke
                .wait_timeout(inner, timeout)
                .expect("packet queue poisoned");
            inner = next_guard;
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
        self.woke.notify_all();
        self.space_available.notify_all();
    }
}

const LIVE_JUMP_TIMEOUT: Duration = Duration::from_secs(5);

/// split DASH 等で複数 demuxer のライブ復帰を原子的（2 相コミット）に揃えるための準備済みハンドル。
/// `commit()` を呼ばずに破棄した場合は自動ロールバックされ、既存入力・世代・パケットキューは変更されない。
pub struct PreparedLiveJump {
    aborted: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    commit_tx: Option<mpsc::Sender<bool>>,
    commit_ack_rx: mpsc::Receiver<Result<u64, String>>,
}

impl PreparedLiveJump {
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
    }
}

impl Drop for PreparedLiveJump {
    fn drop(&mut self) {
        if let Some(tx) = self.commit_tx.take() {
            self.aborted.store(true, Ordering::Release);
            let _ = tx.send(false);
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

struct DemuxThreadState {
    input: MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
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
}

/// 単一 Input 接続を維持し、映像・音声 packet queue へ振り分ける常駐 demuxer。
pub struct SharedPacketDemuxer {
    control_tx: mpsc::Sender<DemuxControl>,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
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
        let generation = Arc::new(AtomicU64::new(0));
        let state = DemuxThreadState {
            input,
            cancel: Arc::clone(&cancel),
            interrupt: Arc::clone(&interrupt),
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
        };
        let join = thread::spawn(move || run_demux_thread(ictx, state, control_rx));
        let demuxer = Arc::new(Self {
            control_tx,
            cancel,
            interrupt,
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
        // 解除不能なスリープループに残る。通知は必ず制御投入より先に行う。
        self.interrupt.store(true, Ordering::Release);
        if let Err(error) = self.control_tx.send(DemuxControl::Seek {
            target_seconds,
            generation,
            cache_leading_frames,
            ack: ack_tx,
        }) {
            self.interrupt.store(false, Ordering::Release);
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
        // 解除不能なスリープループに残る。通知は必ず制御投入より先に行う。
        self.interrupt.store(true, Ordering::Release);
        if let Err(error) = self.control_tx.send(DemuxControl::JumpToLive {
            jump_id,
            target_master_seconds,
            aborted: Arc::clone(&aborted),
            ack: ack_tx,
            two_phase: None,
        }) {
            self.interrupt.store(false, Ordering::Release);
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
        self.interrupt.store(true, Ordering::Release);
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
            self.interrupt.store(false, Ordering::Release);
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
    input
        .seek(timestamp, ..)
        .map_err(|error| format!("ictx.seek に失敗: {error}"))
}

fn reopen_input(state: &DemuxThreadState) -> Result<Input, String> {
    open_media_input_with_interrupts(
        &state.input,
        Arc::clone(&state.cancel),
        Arc::clone(&state.interrupt),
    )
    .map_err(|error| format!("入力の再オープンに失敗: {error}"))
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
    .map_err(|error| format!("入力の再オープンに失敗: {error}"))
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

fn resume_position_after_reopen(state: &DemuxThreadState) -> f64 {
    let positions = state
        .stream_positions
        .lock()
        .expect("stream positions poisoned");
    match *positions {
        (Some(video), Some(audio)) => video.min(audio),
        (Some(video), None) => video,
        (None, Some(audio)) => audio,
        (None, None) => *state
            .last_seek_target_seconds
            .lock()
            .expect("last seek target poisoned"),
    }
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

fn process_control(
    ictx: &mut Input,
    state: &DemuxThreadState,
    control: DemuxControl,
    eof: &mut bool,
) {
    match control {
        DemuxControl::Seek {
            target_seconds,
            generation,
            cache_leading_frames,
            ack,
        } => {
            state.interrupt.store(false, Ordering::Release);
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
            if result.is_err() {
                state.interrupt.store(false, Ordering::Release);
                match reopen_input(state) {
                    Ok(mut reopened) => {
                        state.interrupt.store(false, Ordering::Release);
                        result =
                            perform_seek(&mut reopened, state.origin_seconds, seek_target_seconds)
                                .map(|()| {
                                    *ictx = reopened;
                                });
                    }
                    Err(error) => {
                        result = Err(error);
                    }
                }
            }
            if result.is_ok() {
                *eof = false;
                reset_positions_for_seek(state, target_seconds);
                clear_and_broadcast_seek(state, target_seconds, generation, cache_leading_frames);
            } else if let Err(error) = &result {
                for (_, queue) in [&state.video_stream, &state.audio_stream]
                    .into_iter()
                    .flatten()
                {
                    queue.push_control(DemuxEvent::Error(error.clone()));
                }
            }
            let _ = ack.send(result);
        }
        DemuxControl::JumpToLive {
            jump_id,
            target_master_seconds,
            aborted,
            ack,
            two_phase,
        } => {
            state.interrupt.store(false, Ordering::Release);
            if aborted.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                let _ = ack.send(Err("ライブ復帰が中断されました".to_string()));
                return;
            }
            if !state.is_live {
                let _ = ack.send(Err("ライブ配信ではありません".to_string()));
                return;
            }
            match reopen_input_with_abort(state, Arc::clone(&aborted)) {
                Ok(reopened) => {
                    state.interrupt.store(false, Ordering::Release);
                    if aborted.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                        let _ = ack.send(Err("ライブ復帰が中断されました".to_string()));
                        return;
                    }
                    let commit_result_tx = if let Some(LiveJumpTwoPhase {
                        commit_rx,
                        commit_ack,
                    }) = two_phase
                    {
                        if ack.send(Ok(0)).is_err() {
                            return;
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
                                return;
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
                }
                Err(error) => {
                    state.interrupt.store(false, Ordering::Release);
                    let _ = ack.send(Err(error));
                }
            }
        }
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

fn run_demux_thread(
    mut ictx: Input,
    state: DemuxThreadState,
    control_rx: mpsc::Receiver<DemuxControl>,
) {
    let mut eof = false;
    let mut reconnect_attempts = 0_u32;
    loop {
        if state.cancel.load(Ordering::Acquire) {
            return;
        }
        if eof {
            match control_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(control) => process_control(&mut ictx, &state, control, &mut eof),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            continue;
        }
        while let Ok(control) = control_rx.try_recv() {
            process_control(&mut ictx, &state, control, &mut eof);
        }
        if state.cancel.load(Ordering::Acquire) {
            return;
        }
        // 制御処理と競合して残った interrupt はここで必ず解除する。
        state.interrupt.store(false, Ordering::Release);
        if state.interrupt.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        let mut packet = Packet::empty();
        match packet.read(&mut ictx) {
            Ok(()) => {
                reconnect_attempts = 0;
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
                eof = true;
                broadcast_eof(&state);
            }
            Err(ffmpeg::Error::InvalidData) => {}
            Err(error) => {
                if state.interrupt.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let error_text = error.to_string();
                if is_http_forbidden_message(&error_text) {
                    // 403 は自動再解決の判定材料なので、固定文言へ上書きせず停止する。
                    broadcast_error(&state, error_text);
                    eof = true;
                    continue;
                }
                let latest_position = resume_position_after_reopen(&state).max(0.0);
                let near_eof = !state.is_live
                    && state.duration_seconds.is_finite()
                    && state.duration_seconds > 0.0
                    && latest_position >= (state.duration_seconds - 0.3).max(0.0);
                if near_eof {
                    // HTTP サーバによっては最終バイト直後の close が read error として
                    //  surface する。既に終端まで読めているなら再接続せず EOF として扱う。
                    eof = true;
                    broadcast_eof(&state);
                    continue;
                }
                if reconnect_attempts >= 2 {
                    broadcast_error(
                        &state,
                        format!("入力読み取りに失敗: {error_text}; 再接続上限に達しました"),
                    );
                    eof = true;
                    continue;
                }
                reconnect_attempts += 1;
                match reopen_input(&state) {
                    Ok(mut reopened) => {
                        state.interrupt.store(false, Ordering::Release);
                        if state.is_live {
                            // ライブ配信では過去位置へシークせずライブエッジから再開する。
                            // 共有 LivePtsAnchor の再同期エポック更新は帯域外で行わず、
                            // インバンドの DemuxEvent::Reconnect { None } を受信した映像デコーダ側で
                            // キュー内旧パケット消費後に実行し、旧パケット誤確定と DASH 片側干渉を防ぐ。
                            *state
                                .stream_positions
                                .lock()
                                .expect("stream positions poisoned") = (None, None);
                            broadcast_reconnect(&state, None);
                            ictx = reopened;
                            eprintln!("ライブ入力が切断されたためライブエッジから再接続しました");
                        } else {
                            let resume_target = latest_position;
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
                                    broadcast_reconnect(&state, Some(resume_target));
                                    ictx = reopened;
                                    eprintln!(
                                        "入力が切断されたため {resume_target:.3} 秒から再接続しました"
                                    );
                                }
                                Err(seek_error) => {
                                    broadcast_error(
                                        &state,
                                        format!(
                                            "入力読み取りに失敗: {error_text}; 再接続後の位置復帰に失敗: {seek_error}"
                                        ),
                                    );
                                    eof = true;
                                }
                            }
                        }
                    }
                    Err(reopen_error) => {
                        broadcast_error(
                            &state,
                            format!("入力読み取りに失敗: {error_text}; {reopen_error}"),
                        );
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

    fn ffmpeg_executable() -> PathBuf {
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
        apply_direct_manifest_probe_options(&mut opts, &audio_src, false, true);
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
        apply_direct_manifest_probe_options(&mut opts, &video_1080, true, false);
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
        apply_direct_manifest_probe_options(&mut opts, &video_4k, true, false);
        assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));

        let video_unknown = make_source(
            "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137",
            "https",
            "mp4",
            None,
        );
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(&mut opts, &video_unknown, true, false);
        assert_eq!(opts.get("probesize").map(String::as_str), Some("1048576"));

        // HLS は直接単一ストリームプローブ対象外
        let hls = make_source(
            "https://manifest.googlevideo.com/api/manifest/hls_playlist/index.m3u8",
            "m3u8_native",
            "mp4",
            Some(1080),
        );
        let mut opts = BTreeMap::new();
        apply_direct_manifest_probe_options(&mut opts, &hls, true, false);
        assert!(opts.is_empty());

        // 明示 lavf_options は上書きされない
        let mut opts = BTreeMap::from([
            ("probesize".to_string(), "524288".to_string()),
            ("tcp_nodelay".to_string(), "0".to_string()),
        ]);
        apply_direct_manifest_probe_options(&mut opts, &video_1080, true, false);
        assert_eq!(opts.get("probesize").map(String::as_str), Some("524288"));
        assert_eq!(opts.get("tcp_nodelay").map(String::as_str), Some("0"));
        assert_eq!(opts.get("fpsprobesize").map(String::as_str), Some("0"));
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
}
