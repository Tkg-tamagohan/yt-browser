use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::clock::AudioClock;
use crate::model::{AudioTrack, PlaybackControl, StreamFailure, StreamingPcmBuffer};

pub(super) type StreamWakeNotify = Arc<dyn Fn() + Send + Sync>;

/// 無音出力完了確認に必要な連続完全無音コールバック回数（3〜5 回）。
pub(super) const CPAL_SILENCE_DRAIN_CALLBACKS: u32 = 4;
/// 倍速リサンプル用 scratch の事前確保フレーム数。
pub(super) const SPEED_SCRATCH_PREALLOC_FRAMES: usize = 4096;

/// 再生制御状態のロックレス共有コンテナ（6 フィールド Atomic 群）。
/// 音声 RT コールバックからの読み取りと IPC 制御からの更新を Mutex なしで行う。
pub(super) struct AtomicPlaybackControl {
    paused: AtomicBool,
    volume_bits: AtomicU64,
    muted: AtomicBool,
    stop: AtomicBool,
    speed_bits: AtomicU64,
    output_epoch: AtomicU64,
}

impl AtomicPlaybackControl {
    pub(super) fn new(control: PlaybackControl) -> Self {
        Self {
            paused: AtomicBool::new(control.paused),
            volume_bits: AtomicU64::new(control.volume.to_bits()),
            muted: AtomicBool::new(control.muted),
            stop: AtomicBool::new(control.stop),
            speed_bits: AtomicU64::new(control.speed.to_bits()),
            output_epoch: AtomicU64::new(control.output_epoch),
        }
    }

    #[inline]
    pub(super) fn snapshot(&self) -> PlaybackControl {
        PlaybackControl {
            paused: self.paused.load(Ordering::Acquire),
            volume: f64::from_bits(self.volume_bits.load(Ordering::Acquire)),
            muted: self.muted.load(Ordering::Acquire),
            stop: self.stop.load(Ordering::Acquire),
            speed: f64::from_bits(self.speed_bits.load(Ordering::Acquire)),
            output_epoch: self.output_epoch.load(Ordering::Acquire),
        }
    }

    #[inline]
    pub(super) fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    #[inline]
    pub(super) fn set_volume(&self, volume: f64) {
        self.volume_bits.store(volume.to_bits(), Ordering::Release);
    }

    #[inline]
    pub(super) fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    #[inline]
    pub(super) fn set_speed(&self, speed: f64) {
        self.speed_bits.store(speed.to_bits(), Ordering::Release);
    }

    #[inline]
    pub(super) fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    #[inline]
    pub(super) fn bump_output_epoch(&self) -> u64 {
        self.output_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    #[inline]
    pub(super) fn output_epoch(&self) -> u64 {
        self.output_epoch.load(Ordering::Acquire)
    }
}

/// 連続メモリ（事前確保 `Vec<f32>`）と読み取りカーソル `read_pos` で管理する
/// 倍速リサンプル用スクラッチバッファ。
/// 消費ごとの前方シフトを避け、末尾空き容量が不足したときだけ未消費領域を先頭圧縮する。
pub struct ContiguousScratch {
    buf: Vec<f32>,
    read_pos: usize,
}

impl ContiguousScratch {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
            read_pos: 0,
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len().saturating_sub(self.read_pos)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.read_pos >= self.buf.len()
    }

    #[inline]
    pub fn as_slice(&self) -> &[f32] {
        &self.buf[self.read_pos..]
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn read_pos(&self) -> usize {
        self.read_pos
    }

    #[inline]
    pub fn clear(&mut self) {
        self.buf.clear();
        self.read_pos = 0;
    }

    /// 先頭から最大 `count` サンプルを消費し、全消費時は O(1) で先頭へ戻す。
    #[inline]
    pub fn consume(&mut self, count: usize) {
        let advance = count.min(self.len());
        self.read_pos += advance;
        if self.read_pos >= self.buf.len() {
            self.buf.clear();
            self.read_pos = 0;
        }
    }

    /// 末尾空き容量が `additional` サンプル未満のときのみ、未消費領域を先頭へ寄せる。
    #[inline]
    pub fn compact_for(&mut self, additional: usize) {
        if self.read_pos == 0 {
            return;
        }
        let free_tail = self.buf.capacity().saturating_sub(self.buf.len());
        if free_tail < additional {
            let remaining = self.len();
            if remaining == 0 {
                self.buf.clear();
            } else {
                self.buf.copy_within(self.read_pos.., 0);
                self.buf.truncate(remaining);
            }
            self.read_pos = 0;
        }
    }

    #[inline]
    pub(super) fn extend_from_stream(
        &mut self,
        stream: &StreamingPcmBuffer,
        max_frames: usize,
        channels: usize,
    ) -> usize {
        self.compact_for(max_frames.saturating_mul(channels));
        stream.pop_frames_into(max_frames, &mut self.buf)
    }
}

/// 音声トラック、消費クロック、制御状態をまとめた再生単位。
pub struct PlaybackShared {
    pub track: AudioTrack,
    pub(super) stream: Option<Arc<StreamingPcmBuffer>>,
    pub clock: AudioClock,
    control: AtomicPlaybackControl,
    ready: AtomicBool,
    pub(super) eof_notified: AtomicBool,
    seek_epoch: AtomicU64,
    seek_in_progress: AtomicBool,
    pub(super) speed_state: Mutex<SpeedResampleState>,
    /// `speed_state.scratch` に未消費フレームが残っているかをロックレス参照する同期フラグ。
    pub(super) scratch_non_empty: AtomicBool,
    state_notify: Mutex<Option<StreamWakeNotify>>,
}

/// 倍速再生のための線形補間リサンプル状態。
/// 入力フレーム位置を小数で保持し、出力ごとに speed 倍だけ進める。
pub struct SpeedResampleState {
    /// 入力フレーム位置の小数部。整数部は clock.consumed_frames。
    pub fraction: f64,
    /// streaming 入力で interpolation に使う未消費フレームの連続 scratch（インターリーブ）。
    pub scratch: ContiguousScratch,
}

impl SpeedResampleState {
    pub(super) fn new(channels: usize) -> Self {
        Self {
            fraction: 0.0,
            scratch: ContiguousScratch::with_capacity(
                SPEED_SCRATCH_PREALLOC_FRAMES * channels.max(1),
            ),
        }
    }

    fn reset(&mut self) {
        self.fraction = 0.0;
        self.scratch.clear();
    }
}

impl PlaybackShared {
    pub fn new(track: AudioTrack, control: PlaybackControl, start_seconds: f64) -> Arc<Self> {
        Self::with_stream(track, control, start_seconds, None)
    }

    pub fn new_streaming(
        track: AudioTrack,
        control: PlaybackControl,
        start_seconds: f64,
        stream: Arc<StreamingPcmBuffer>,
    ) -> Arc<Self> {
        Self::with_stream(track, control, start_seconds, Some(stream))
    }

    fn with_stream(
        track: AudioTrack,
        control: PlaybackControl,
        start_seconds: f64,
        stream: Option<Arc<StreamingPcmBuffer>>,
    ) -> Arc<Self> {
        let spec = track.spec;
        Arc::new(Self {
            track,
            stream,
            clock: AudioClock::new(spec, start_seconds),
            control: AtomicPlaybackControl::new(control),
            ready: AtomicBool::new(false),
            eof_notified: AtomicBool::new(false),
            seek_epoch: AtomicU64::new(0),
            seek_in_progress: AtomicBool::new(false),
            speed_state: Mutex::new(SpeedResampleState::new(usize::from(spec.channels))),
            scratch_non_empty: AtomicBool::new(false),
            state_notify: Mutex::new(None),
        })
    }

    pub(super) fn set_state_notify(&self, notify: Option<StreamWakeNotify>) {
        *crate::sync::lock_or_recover(&self.state_notify) = notify;
    }

    fn notify_state_changed(&self) {
        let notify = crate::sync::lock_or_recover(&self.state_notify).clone();
        if let Some(callback) = notify {
            callback();
        }
    }

    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
        self.notify_state_changed();
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn control(&self) -> PlaybackControl {
        self.control.snapshot()
    }

    pub fn set_paused(&self, paused: bool) {
        self.control.set_paused(paused);
        self.clock.reset_interpolation();
        self.notify_state_changed();
    }

    pub fn set_volume(&self, volume: f64) {
        self.control.set_volume(volume);
    }

    pub fn set_muted(&self, muted: bool) {
        self.control.set_muted(muted);
    }

    pub fn set_speed(&self, speed: f64) {
        self.control.set_speed(speed);
        self.clock.reset_interpolation();
    }

    pub fn request_stop(&self) {
        self.control.request_stop();
        self.notify_state_changed();
    }

    /// 出力ストリームだけを再構築させる。再生位置は AudioClock をそのまま引き継ぐ。
    pub fn request_output_rebuild(&self) -> u64 {
        let epoch = self.control.bump_output_epoch();
        self.notify_state_changed();
        epoch
    }

    pub fn output_epoch(&self) -> u64 {
        self.control.output_epoch()
    }

    pub fn position_seconds(&self) -> f64 {
        self.clock.position_seconds(self.track.duration)
    }

    /// 映像フレームペーシング向けに、直近の音声コールバックからの経過時間を
    /// 上限付きで内挿した再生位置を返す。
    pub fn pacing_position_seconds(&self) -> f64 {
        let control = self.control();
        self.clock.interpolated_position_seconds(
            self.track.duration,
            control.paused || control.stop,
            self.is_seeking(),
            self.is_eof(),
            control.speed,
        )
    }

    pub fn total_frames(&self) -> u64 {
        if self.stream.is_some() {
            if self.track.duration.is_finite() && self.track.duration > 0.0 {
                (self.track.duration * f64::from(self.track.spec.sample_rate)).round() as u64
            } else {
                u64::MAX
            }
        } else {
            self.track.frame_count()
        }
    }

    pub fn streaming_buffer(&self) -> Option<Arc<StreamingPcmBuffer>> {
        self.stream.as_ref().map(Arc::clone)
    }

    pub fn stream_error(&self) -> Option<String> {
        self.stream.as_ref().and_then(|stream| stream.error())
    }

    pub fn stream_failure(&self) -> Option<StreamFailure> {
        self.stream.as_ref().and_then(|stream| stream.failure())
    }

    pub fn is_eof(&self) -> bool {
        if let Some(stream) = &self.stream {
            return stream.is_eof()
                && stream.buffered_frames() == 0
                && !self.scratch_non_empty.load(Ordering::Acquire);
        }
        self.clock.consumed_frames() >= self.track.frame_count()
    }

    pub fn begin_seek(&self) {
        self.seek_in_progress.store(true, Ordering::Release);
        self.seek_epoch.fetch_add(1, Ordering::AcqRel);
        self.clock.reset_interpolation();
        self.notify_state_changed();
    }

    pub fn finish_seek(&self, seconds: f64) {
        self.clock.seek_to(seconds, self.total_frames());
        {
            let mut state = crate::sync::lock_or_recover(&self.speed_state);
            state.reset();
            self.scratch_non_empty.store(false, Ordering::Release);
        }
        self.eof_notified.store(false, Ordering::Release);
        self.seek_in_progress.store(false, Ordering::Release);
        self.notify_state_changed();
    }

    pub fn seek_epoch(&self) -> u64 {
        self.seek_epoch.load(Ordering::Acquire)
    }

    pub fn is_seeking(&self) -> bool {
        self.seek_in_progress.load(Ordering::Acquire)
    }

    pub fn claim_eof_notification(&self) -> Option<u64> {
        if self.seek_in_progress.load(Ordering::Acquire) {
            return None;
        }
        let epoch = self.seek_epoch();
        self.eof_notified
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| epoch)
    }
}

pub(super) type SharedEofCallback = Arc<Mutex<Box<dyn Fn(u64) + Send>>>;

/// 温存中の CPAL 出力ストリームへ差し替え可能に接続される再生バインディング。
pub(super) struct ActiveAudioBinding {
    pub(super) binding_id: u64,
    pub(super) playback: Arc<PlaybackShared>,
    pub(super) output_epoch: u64,
    pub(super) on_eof: SharedEofCallback,
}

pub(super) fn notify_cpal_wake(wake: &(Mutex<bool>, Condvar)) {
    let mut signaled = crate::sync::lock_or_recover(&wake.0);
    *signaled = true;
    drop(signaled);
    wake.1.notify_all();
}

pub(super) fn make_wake_notifier(wake: &Arc<(Mutex<bool>, Condvar)>) -> StreamWakeNotify {
    let wake = Arc::clone(wake);
    Arc::new(move || notify_cpal_wake(&wake))
}

/// RT コールバックから `run_cpal_sink` 制御スレッドへ EOF 通知を受け渡すスロット。
/// RT 側ではヒープ確保・追加ロック取得を行わず、`binding.try_lock()` 保持下で Atomic 更新と
/// wake 通知のみで完結させる。`post` / `clear` / `take` はすべて `binding` ロック保持下で
/// 排他し、`(eof_binding_id, eof_epoch)` の torn read を構造的に防止する。
pub(super) struct PendingEofSlot {
    eof_pending: AtomicBool,
    eof_epoch: AtomicU64,
    eof_binding_id: AtomicU64,
}

impl PendingEofSlot {
    pub(super) fn new() -> Self {
        Self {
            eof_pending: AtomicBool::new(false),
            eof_epoch: AtomicU64::new(0),
            eof_binding_id: AtomicU64::new(0),
        }
    }

    pub(super) fn post(&self, binding_id: u64, epoch: u64) {
        self.eof_binding_id.store(binding_id, Ordering::Relaxed);
        self.eof_epoch.store(epoch, Ordering::Release);
        self.eof_pending.store(true, Ordering::Release);
    }

    pub(super) fn clear(&self) {
        self.eof_pending.store(false, Ordering::Release);
    }

    pub(super) fn is_pending(&self) -> bool {
        self.eof_pending.load(Ordering::Acquire)
    }

    pub(super) fn take(&self) -> Option<(u64, u64)> {
        if !self.eof_pending.swap(false, Ordering::AcqRel) {
            return None;
        }
        let epoch = self.eof_epoch.load(Ordering::Acquire);
        let binding_id = self.eof_binding_id.load(Ordering::Acquire);
        Some((binding_id, epoch))
    }
}
